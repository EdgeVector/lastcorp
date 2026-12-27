//! GitHub, done natively for agents. An agent's shell has no GitHub credential: it commits in
//! its desk and asks for a clone, a push, a pull request or a merge here. The token comes
//! from the declared LastSecrets dependency and never reaches the agent.
//!
//! Merging requires an immutable expected head and an exact-head approval stored by GitHub.
//! The read-only plan and the mutating operation share the same fail-closed evaluator.
use crate::company::error;
use crate::lastdb::LastDbError;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_OUTPUT: usize = 2 * 1024 * 1024;
/// The LastSecrets key that holds the GitHub token, unless `LASTCORP_GITHUB_SECRET` names another.
const DEFAULT_SECRET: &str = "github-token";

fn text(args: &Value, key: &str, max: usize) -> Result<String, LastDbError> {
    let value = args[key].as_str().unwrap_or("").trim();
    if value.is_empty() || value.len() > max {
        return Err(error(
            400,
            "invalid_arguments",
            format!("`{key}` needs 1-{max} bytes"),
        ));
    }
    Ok(value.to_string())
}

pub fn repository(args: &Value) -> Result<String, LastDbError> {
    let repo = text(args, "repo", 200)?;
    let repo = repo
        .trim_start_matches("https://github.com/")
        .trim_end_matches(".git")
        .to_string();
    let valid = repo.split('/').count() == 2
        && repo.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        });
    if !valid {
        return Err(error(400, "repo_invalid", "`repo` must be owner/name"));
    }
    Ok(repo)
}

fn number(args: &Value) -> Result<u64, LastDbError> {
    args["number"].as_u64().filter(|n| *n > 0).ok_or_else(|| {
        error(
            400,
            "number_invalid",
            "`number` must be a pull request number",
        )
    })
}

fn binary(name: &str) -> Result<PathBuf, LastDbError> {
    for root in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let path = Path::new(root).join(name);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(error(
        503,
        "program_missing",
        format!("{name} is not installed"),
    ))
}

fn empty_gh_config() -> PathBuf {
    let dir = std::env::temp_dir().join("lastcorp-empty-gh-config");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) async fn run(
    program: &Path,
    args: &[String],
    input: Option<Vec<u8>>,
    token: Option<&str>,
    dir: &Path,
    timeout: u64,
) -> Result<Output, LastDbError> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env(
            "PATH",
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        )
        .env("HOME", crate::config_env::home_dir())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GH_HOST", "github.com")
        .env("GH_CONFIG_DIR", empty_gh_config())
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(token) = token {
        command.env("GH_TOKEN", token);
    }
    let mut child = command.spawn().map_err(|e| {
        error(
            503,
            "command_start",
            format!("{} could not start: {e}", program.display()),
        )
    })?;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let feed = async move {
        if let (Some(stdin), Some(bytes)) = (stdin.as_mut(), input) {
            let _ = stdin.write_all(&bytes).await;
        }
        drop(stdin);
    };
    let read_out = async move {
        let mut buf = Vec::new();
        let _ = (&mut stdout)
            .take(MAX_OUTPUT as u64)
            .read_to_end(&mut buf)
            .await;
        buf
    };
    let read_err = async move {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf).await;
        buf
    };
    let all = async {
        let (_, out, err, status) = tokio::join!(feed, read_out, read_err, child.wait());
        (out, err, status)
    };
    let (out, err, status) = tokio::time::timeout(Duration::from_secs(timeout), all)
        .await
        .map_err(|_| {
            error(
                504,
                "command_timeout",
                format!("{} took longer than {timeout}s", program.display()),
            )
        })?;
    let ok = status.map(|s| s.success()).unwrap_or(false);
    let redact = |bytes: Vec<u8>| {
        let mut s = String::from_utf8_lossy(&bytes).to_string();
        if let Some(token) = token {
            s = s.replace(token, "<token>");
        }
        s
    };
    Ok(Output {
        ok,
        stdout: redact(out),
        stderr: redact(err),
    })
}

async fn token() -> Result<String, LastDbError> {
    // Development and CI: a token in serve's own environment. The provider host starts model
    // turns with its own environment, so agents never see this value.
    if let Ok(token) = std::env::var("LASTCORP_GITHUB_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() && !token.contains('\n') {
            return Ok(token);
        }
    }
    let key = std::env::var("LASTCORP_GITHUB_SECRET").unwrap_or_else(|_| DEFAULT_SECRET.into());
    let dep = crate::deps::installed_dependencies()?
        .into_iter()
        .find(|d| d.app_id == "lastsecrets")
        .ok_or_else(|| {
            error(
                503,
                "github_credential",
                "The LastSecrets app is not installed",
            )
        })?;
    let bytes = crate::deps::dependency_output(&dep, &["get".into(), key.clone()], None, 16 * 1024)
        .await
        .map_err(|_| {
            error(
                503,
                "github_credential",
                format!("LastSecrets has no `{key}`; store a GitHub token there"),
            )
        })?;
    let token = String::from_utf8(bytes)
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() || token.contains('\n') {
        return Err(error(
            503,
            "github_credential",
            format!("LastSecrets `{key}` is empty"),
        ));
    }
    Ok(token)
}

async fn gh(token: &str, args: &[&str], input: Option<Value>) -> Result<Output, LastDbError> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(
        &binary("gh")?,
        &args,
        input.map(|v| serde_json::to_vec(&v).expect("json")),
        Some(token),
        &std::env::temp_dir(),
        120,
    )
    .await
}

async fn gh_json(token: &str, args: &[&str], input: Option<Value>) -> Result<Value, LastDbError> {
    let out = gh(token, args, input).await?;
    if !out.ok {
        return Err(error(
            502,
            "github_refused",
            out.stderr.trim().chars().take(2000).collect::<String>(),
        ));
    }
    if out.stdout.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&out.stdout)
        .map_err(|_| error(502, "github_reply", "GitHub returned invalid JSON"))
}

async fn git(dir: &Path, args: &[String], token: Option<&str>) -> Result<Output, LastDbError> {
    let mut safe: Vec<String> = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "protocol.file.allow=always",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if token.is_some() {
        safe.push("-c".into());
        safe.push(format!(
            "credential.https://github.com.helper=!{} auth git-credential",
            binary("gh")?.display()
        ));
    }
    safe.extend_from_slice(args);
    run(&binary("git")?, &safe, None, token, dir, 600).await
}

fn refused(what: &str, out: &Output) -> LastDbError {
    let detail: String = out.stderr.trim().chars().take(2000).collect();
    error(502, "github_refused", format!("{what} failed: {detail}"))
}

/// A path the agent named must be inside its desk.
fn inside(desk: &Path, raw: &str) -> Result<PathBuf, LastDbError> {
    let path = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        desk.join(raw)
    };
    let path = path
        .canonicalize()
        .map_err(|_| error(400, "path_invalid", format!("{raw} does not exist")))?;
    let desk = desk.canonicalize().unwrap_or_else(|_| desk.to_path_buf());
    if !path.starts_with(&desk) {
        return Err(error(
            403,
            "outside_desk",
            "The path must be inside your desk",
        ));
    }
    Ok(path)
}

fn branch_name(args: &Value) -> Result<String, LastDbError> {
    let branch = text(args, "branch", 200)?;
    let ok = !branch.starts_with('-')
        && !branch.contains("..")
        && !branch.contains('@')
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/.".contains(&b));
    if !ok {
        return Err(error(400, "branch_invalid", "Use a plain branch name"));
    }
    Ok(branch)
}

async fn default_branch(token: &str, repo: &str) -> Result<String, LastDbError> {
    let info = gh_json(token, &["api", &format!("repos/{repo}")], None).await?;
    Ok(info["default_branch"]
        .as_str()
        .unwrap_or("main")
        .to_string())
}

/// `github_clone {repo}`: a fresh clone in the agent's desk, ready to commit.
pub async fn clone(desk: &Path, agent: &str, args: &Value) -> Result<Value, LastDbError> {
    let repo = repository(args)?;
    let token = token().await?;
    let name = repo.split('/').nth(1).unwrap_or("repo").to_string();
    let target = desk.join(&name);
    if target.exists() {
        let out = git(
            &target,
            &["fetch".into(), "--prune".into(), "origin".into()],
            Some(&token),
        )
        .await?;
        if !out.ok {
            return Err(refused("git fetch", &out));
        }
        return Ok(json!({"path": target, "repo": repo, "already_cloned": true, "fetched": true}));
    }
    std::fs::create_dir_all(desk).map_err(|e| error(500, "desk", e.to_string()))?;
    let url = format!("https://github.com/{repo}.git");
    let out = git(
        desk,
        &["clone".into(), "--quiet".into(), url, name.clone()],
        Some(&token),
    )
    .await?;
    if !out.ok {
        return Err(refused("git clone", &out));
    }
    for (k, v) in [
        ("user.name", format!("LastCorp {agent}")),
        ("user.email", format!("{agent}@lastcorp.local")),
    ] {
        let _ = git(&target, &["config".into(), k.into(), v], None).await?;
    }
    Ok(json!({"path": target, "repo": repo, "cloned": true,
        "next": "Before you change files here, check `work` with their paths and `claim` them. Work and commit in this directory, then call github_push with this path and a new branch."}))
}

/// `github_push {path, branch}`: push the committed branch from a clone in the desk. The push
/// runs from a fresh bare copy, so nothing in the desk's Git configuration sees the token.
pub async fn push(desk: &Path, args: &Value) -> Result<Value, LastDbError> {
    let path = inside(desk, &text(args, "path", 4096)?)?;
    let branch = branch_name(args)?;
    let token = token().await?;
    let remote = git(
        &path,
        &["remote".into(), "get-url".into(), "origin".into()],
        None,
    )
    .await?;
    let url = remote.stdout.trim().to_string();
    let repo = repository(&json!({"repo": url}))?;
    let base = default_branch(&token, &repo).await?;
    if branch == base {
        return Err(error(
            403,
            "default_branch",
            format!("Never push to {base}; push a branch and open a pull request"),
        ));
    }
    let head = git(
        &path,
        &["rev-parse".into(), format!("refs/heads/{branch}")],
        None,
    )
    .await?;
    if !head.ok {
        return Err(error(
            400,
            "branch_missing",
            format!("No local branch {branch} in {}", path.display()),
        ));
    }
    let head = head.stdout.trim().to_string();
    let scratch =
        std::env::temp_dir().join(format!("lastcorp-push-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&scratch).map_err(|e| error(500, "scratch", e.to_string()))?;
    let result = async {
        let init = git(
            &scratch,
            &["init".into(), "--quiet".into(), "--bare".into(), ".".into()],
            None,
        )
        .await?;
        if !init.ok {
            return Err(refused("git init", &init));
        }
        let fetch = git(
            &scratch,
            &[
                "fetch".into(),
                "--quiet".into(),
                "--no-tags".into(),
                path.display().to_string(),
                format!("refs/heads/{branch}:refs/heads/{branch}"),
            ],
            None,
        )
        .await?;
        if !fetch.ok {
            return Err(refused("git fetch from the desk", &fetch));
        }
        let force = args["force"].as_bool() == Some(true);
        let mut cmd = vec!["push".into(), "--porcelain".into()];
        if force {
            cmd.push("--force-with-lease".into());
        }
        cmd.push(format!("https://github.com/{repo}.git"));
        cmd.push(format!("refs/heads/{branch}:refs/heads/{branch}"));
        let pushed = git(&scratch, &cmd, Some(&token)).await?;
        if !pushed.ok {
            return Err(refused("git push", &pushed));
        }
        Ok(json!({"repo": repo, "branch": branch, "head": head, "pushed": true}))
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// `github_open_pr {repo, branch, title, body, base?, draft?}`.
pub async fn open_pr(args: &Value) -> Result<Value, LastDbError> {
    let repo = repository(args)?;
    let branch = branch_name(args)?;
    let title = text(args, "title", 300)?;
    let body = args["body"].as_str().unwrap_or("").to_string();
    let token = token().await?;
    let base = match args["base"].as_str() {
        Some(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ => default_branch(&token, &repo).await?,
    };
    // A pull request for this branch may already exist (a turn that opened it was
    // interrupted before it wrote its note): return that one instead of a second.
    let owner = repo.split('/').next().unwrap_or("");
    let existing = gh_json(
        &token,
        &[
            "api",
            &format!("repos/{repo}/pulls?state=open&head={owner}:{branch}"),
        ],
        None,
    )
    .await?;
    if let Some(pr) = existing.as_array().and_then(|list| list.first()) {
        return Ok(
            json!({"repo": repo, "number": pr["number"], "url": pr["html_url"],
            "base": pr["base"]["ref"], "branch": branch, "already_open": true}),
        );
    }
    let created = gh_json(
        &token,
        &[
            "api",
            "-X",
            "POST",
            &format!("repos/{repo}/pulls"),
            "--input",
            "-",
        ],
        Some(
            json!({"title": title, "head": branch, "base": base, "body": body,
            "draft": args["draft"].as_bool().unwrap_or(false)}),
        ),
    )
    .await?;
    Ok(
        json!({"repo": repo, "number": created["number"], "url": created["html_url"], "base": base, "branch": branch}),
    )
}

const PR_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number url title state isDraft mergeable mergeStateStatus headRefName baseRefName headRefOid reviewDecision merged mergeCommit{oid} commits(last:1){nodes{commit{statusCheckRollup{state contexts(first:100){totalCount pageInfo{hasNextPage} nodes{__typename ... on CheckRun{name status conclusion isRequired(pullRequestNumber:$number) detailsUrl} ... on StatusContext{context state isRequired(pullRequestNumber:$number) targetUrl}}}}}}} comments(last:10){nodes{author{login} body createdAt}} reviews(first:100){totalCount pageInfo{hasNextPage} nodes{id author{login} authorAssociation state body submittedAt commit{oid}}} reviewThreads(first:100){totalCount pageInfo{hasNextPage} nodes{isResolved comments(first:1){nodes{pullRequestReview{id}}}}}}}}";

async fn pr_state(token: &str, repo: &str, number: u64) -> Result<Value, LastDbError> {
    let (owner, name) = repo.split_once('/').expect("owner/name");
    let data = gh_json(
        token,
        &["api", "graphql", "--input", "-"],
        Some(json!({"query": PR_QUERY, "variables": {"owner": owner, "name": name, "number": number}})),
    )
    .await?;
    let pr = data["data"]["repository"]["pullRequest"].clone();
    if pr.is_null() {
        return Err(error(
            404,
            "pr_not_found",
            format!("{repo}#{number} does not exist"),
        ));
    }
    Ok(pr)
}

/// Summarize the complete check rollup. Uncertain inventories are not green.
fn checks(pr: &Value) -> Value {
    let rollup = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    let contexts = &rollup["contexts"];
    let nodes = contexts["nodes"].as_array().cloned();
    let total = contexts["totalCount"].as_u64();
    let complete = nodes.as_ref().is_some_and(|nodes| {
        !contexts["pageInfo"]["hasNextPage"]
            .as_bool()
            .unwrap_or(true)
            && total == Some(nodes.len() as u64)
    });
    let mut required = Vec::new();
    let mut other = Vec::new();
    let mut valid = complete && rollup.is_object();
    let mut seen = std::collections::HashSet::new();
    for node in nodes.unwrap_or_default() {
        let (kind, name, state) = match node["__typename"].as_str() {
            Some("CheckRun") => (
                "check",
                node["name"].as_str().unwrap_or(""),
                if node["status"] == "COMPLETED" {
                    node["conclusion"].as_str().unwrap_or("")
                } else {
                    "pending"
                },
            ),
            Some("StatusContext") => (
                "status",
                node["context"].as_str().unwrap_or(""),
                node["state"].as_str().unwrap_or(""),
            ),
            _ => ("", "", ""),
        };
        let state = state.to_ascii_lowercase();
        valid &= !kind.is_empty()
            && !name.is_empty()
            && node["isRequired"].is_boolean()
            && seen.insert(format!("{kind}:{name}"));
        let entry = json!({"kind": kind, "name": name, "state": state});
        if node["isRequired"] == true {
            required.push(entry);
        } else {
            other.push(entry);
        }
    }
    let all: Vec<&Value> = required.iter().chain(other.iter()).collect();
    let all_green = valid
        && !required.is_empty()
        && !all.is_empty()
        && all.iter().all(|c| c["state"].as_str() == Some("success"));
    json!({"required": required, "other": other, "complete": valid,
        "all_green": all_green, "required_count": required.len(), "total_count": all.len()})
}

/// The most open pull requests that `open_pulls` returns.
pub const PULLS_PAGE: usize = 50;

/// Every file a pull request changes, also when they are many (GitHub lists up to 3000).
pub async fn pull_files(repo: &str, number: u64) -> Result<Vec<String>, LastDbError> {
    let token = token().await?;
    let path = format!("repos/{repo}/pulls/{number}/files?per_page=100");
    let args = ["api", "--paginate", &path, "--jq", ".[].filename"];
    let out = gh(&token, &args, None).await?;
    if !out.ok {
        return Err(refused("reading the files of a pull request", &out));
    }
    Ok(out.stdout.lines().map(str::to_string).collect())
}

/// The open pull requests of a repository with the files they change, last changed first.
pub async fn open_pulls(repo: &str) -> Result<Vec<Value>, LastDbError> {
    let token = token().await?;
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    let query = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){pullRequests(states:OPEN,first:PULLS_PAGE,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{number title isDraft headRefName updatedAt author{login} files(first:100){totalCount nodes{path}}}}}}";
    let reply = gh_json(
        &token,
        &[
            "api",
            "graphql",
            "-f",
            &format!(
                "query={}",
                query.replace("PULLS_PAGE", &PULLS_PAGE.to_string())
            ),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("name={name}"),
        ],
        None,
    )
    .await?;
    reply["data"]["repository"]["pullRequests"]["nodes"]
        .as_array()
        .cloned()
        .ok_or_else(|| error(502, "github_reply", "GitHub sent no list of pull requests"))
}

/// `github_pr {repo, number}`: state, mergeability, checks, latest reviews and comments.
pub async fn pr(args: &Value) -> Result<Value, LastDbError> {
    let repo = repository(args)?;
    let number = number(args)?;
    let token = token().await?;
    let pr = pr_state(&token, &repo, number).await?;
    Ok(
        json!({"repo": repo, "number": number, "url": pr["url"], "title": pr["title"],
        "state": pr["state"], "merged": pr["merged"], "draft": pr["isDraft"],
        "mergeable": pr["mergeable"], "merge_state": pr["mergeStateStatus"],
        "head": pr["headRefOid"], "branch": pr["headRefName"], "base": pr["baseRefName"],
        "review_decision": pr["reviewDecision"], "checks": checks(&pr),
        "comments": pr["comments"]["nodes"], "reviews": pr["reviews"]["nodes"]}),
    )
}

fn full_oid(args: &Value) -> Result<String, LastDbError> {
    let oid = text(args, "expected_head", 40)?.to_ascii_lowercase();
    if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(
            400,
            "expected_head_invalid",
            "`expected_head` must be a full 40-character commit OID",
        ));
    }
    Ok(oid)
}

fn refusal(repo: &str, number: u64, expected_head: &str, code: &str, reason: &str) -> Value {
    json!({"eligible": false, "merged": false, "repo": repo, "number": number,
        "expected_head": expected_head, "code": code, "reason": reason})
}

/// One fail-closed evaluator for both planning and merging.
async fn merge_evaluation(token: &str, args: &Value) -> Result<Value, LastDbError> {
    let repo = repository(args)?;
    let number = number(args)?;
    let expected_head = full_oid(args)?;
    let acceptance_id = text(args, "acceptance_id", 300)?;
    let pr = pr_state(token, &repo, number).await?;
    if pr["merged"] == true {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "PR_NOT_OPEN",
            "The pull request is already merged",
        ));
    }
    if pr["state"] != "OPEN" {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "PR_NOT_OPEN",
            "The pull request is not open",
        ));
    }
    if pr["isDraft"] == true {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "PR_DRAFT",
            "The pull request is a draft",
        ));
    }
    if pr["headRefOid"].as_str() != Some(expected_head.as_str()) {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "HEAD_MISMATCH",
            "The pull request head does not match `expected_head`",
        ));
    }
    let reviews = &pr["reviews"];
    let review_nodes = reviews["nodes"].as_array();
    let reviews_complete = review_nodes.is_some_and(|nodes| {
        !reviews["pageInfo"]["hasNextPage"].as_bool().unwrap_or(true)
            && reviews["totalCount"].as_u64() == Some(nodes.len() as u64)
    });
    if !reviews_complete {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "REVIEW_STATE_UNKNOWN",
            "The complete review inventory is unavailable",
        ));
    }
    let exact_reviews: Vec<&Value> = review_nodes
        .into_iter()
        .flatten()
        .filter(|review| review["commit"]["oid"].as_str() == Some(expected_head.as_str()))
        .collect();
    let acceptance = exact_reviews
        .iter()
        .copied()
        .find(|review| review["id"].as_str() == Some(acceptance_id.as_str()));
    let Some(acceptance) = acceptance else {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "HEAD_NOT_ACCEPTED",
            "No server-side acceptance with that id exists for the exact head",
        ));
    };
    let trusted_association = matches!(
        acceptance["authorAssociation"].as_str(),
        Some("OWNER" | "MEMBER" | "COLLABORATOR")
    );
    if acceptance["state"] != "APPROVED"
        || acceptance["author"]["login"]
            .as_str()
            .unwrap_or("")
            .is_empty()
        || acceptance["submittedAt"].as_str().unwrap_or("").is_empty()
        || !trusted_association
    {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "HEAD_NOT_ACCEPTED",
            "The exact-head acceptance is absent, stale, stopped, or untrusted",
        ));
    }
    let reviewer = acceptance["author"]["login"].as_str().unwrap_or("");
    let accepted_at = acceptance["submittedAt"].as_str().unwrap_or("");
    if exact_reviews.iter().any(|review| {
        review["state"] == "CHANGES_REQUESTED"
            || (review["author"]["login"].as_str() == Some(reviewer)
                && review["submittedAt"].as_str().unwrap_or("") > accepted_at)
    }) {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "REVIEW_REJECTED",
            "The exact head has a rejection or a later owner disposition",
        ));
    }
    let threads = &pr["reviewThreads"];
    let thread_nodes = threads["nodes"].as_array();
    let threads_complete = thread_nodes.is_some_and(|nodes| {
        !threads["pageInfo"]["hasNextPage"].as_bool().unwrap_or(true)
            && threads["totalCount"].as_u64() == Some(nodes.len() as u64)
    });
    if !threads_complete {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "REVIEW_STATE_UNKNOWN",
            "The complete review-thread inventory is unavailable",
        ));
    }
    let exact_review_ids: std::collections::HashSet<&str> = exact_reviews
        .iter()
        .filter_map(|review| review["id"].as_str())
        .collect();
    if thread_nodes.into_iter().flatten().any(|thread| {
        thread["isResolved"] != true
            && thread["comments"]["nodes"][0]["pullRequestReview"]["id"]
                .as_str()
                .is_none_or(|id| exact_review_ids.contains(id))
    }) {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "REVIEW_UNRESOLVED",
            "The exact head has an unresolved review thread",
        ));
    }
    let checks = checks(&pr);
    if checks["complete"] != true {
        let mut answer = refusal(
            &repo,
            number,
            &expected_head,
            "CHECK_STATE_UNKNOWN",
            "The complete check inventory is unavailable or ambiguous",
        );
        answer["checks"] = checks;
        return Ok(answer);
    }
    if checks["all_green"] != true {
        let mut answer = refusal(
            &repo,
            number,
            &expected_head,
            "CHECKS_NOT_GREEN",
            "Every required and applicable check must be present, terminal, and successful",
        );
        answer["checks"] = checks;
        return Ok(answer);
    }
    if pr["mergeable"] != "MERGEABLE" || pr["mergeStateStatus"] != "CLEAN" {
        return Ok(refusal(
            &repo,
            number,
            &expected_head,
            "NOT_MERGEABLE",
            "GitHub does not report the exact head clean and mergeable",
        ));
    }
    Ok(
        json!({"eligible": true, "merged": false, "repo": repo, "number": number,
        "expected_head": expected_head, "acceptance_id": acceptance_id,
        "accepted_by": reviewer, "checks": checks}),
    )
}

/// `github_merge_plan`: evaluate without constructing or calling a GitHub write endpoint.
pub async fn merge_plan(args: &Value) -> Result<Value, LastDbError> {
    let token = token().await?;
    merge_evaluation(&token, args).await
}

/// `github_merge`: evaluate twice, then merge the immutable expected head. It never updates a branch.
pub async fn merge(args: &Value) -> Result<Value, LastDbError> {
    let token = token().await?;
    let first = merge_evaluation(&token, args).await?;
    if first["eligible"] != true {
        return Ok(first);
    }
    let final_evaluation = merge_evaluation(&token, args).await?;
    if final_evaluation["eligible"] != true {
        return Ok(final_evaluation);
    }
    let repo = repository(args)?;
    let number = number(args)?;
    let expected_head = full_oid(args)?;
    let merged = gh_json(
        &token,
        &[
            "api",
            "-X",
            "PUT",
            &format!("repos/{repo}/pulls/{number}/merge"),
            "--input",
            "-",
        ],
        Some(json!({"merge_method": args["method"].as_str().unwrap_or("squash"), "sha": expected_head})),
    )
    .await;
    match merged {
        Ok(reply) if reply["merged"] == true => {
            let pr = pr_state(&token, &repo, number).await?;
            let branch = pr["headRefName"].as_str().unwrap_or("");
            if !branch.is_empty() {
                let _ = gh(
                    &token,
                    &[
                        "api",
                        "-X",
                        "DELETE",
                        &format!("repos/{repo}/git/refs/heads/{branch}"),
                    ],
                    None,
                )
                .await;
            }
            Ok(json!({"merged": true, "commit": reply["sha"], "repo": repo, "number": number}))
        }
        Ok(reply) => Ok(json!({"merged": false, "reason": reply["message"]})),
        Err(e) => Ok(json!({"merged": false, "reason": e.message})),
    }
}

/// `github_comment {repo, number, body}`.
pub async fn comment(args: &Value) -> Result<Value, LastDbError> {
    let repo = repository(args)?;
    let number = number(args)?;
    let body = text(args, "body", 60_000)?;
    let token = token().await?;
    let reply = gh_json(
        &token,
        &[
            "api",
            "-X",
            "POST",
            &format!("repos/{repo}/issues/{number}/comments"),
            "--input",
            "-",
        ],
        Some(json!({"body": body})),
    )
    .await?;
    Ok(json!({"url": reply["html_url"]}))
}

/// `github_read {path}`: one GitHub REST GET, for example `repos/o/r/issues?state=open` or
/// `repos/o/r/actions/runs/123/logs` is not JSON and is refused; use the jobs API.
pub async fn read(args: &Value) -> Result<Value, LastDbError> {
    let path = text(args, "path", 1000)?;
    let path = path.trim_start_matches('/').to_string();
    if path.starts_with("http") || path.contains("..") {
        return Err(error(
            400,
            "path_invalid",
            "Use an API path such as repos/owner/name/issues",
        ));
    }
    let token = token().await?;
    gh_json(&token, &["api", &path], None).await
}

/// `github_search {text}`: files in the company's repositories that mention all the words.
pub async fn search(args: &Value) -> Result<Value, LastDbError> {
    let hits = search_code(&text(args, "text", 200)?).await?;
    Ok(json!({"found": hits}))
}

pub async fn search_code(words: &str) -> Result<Vec<Value>, LastDbError> {
    let org = std::env::var("LASTCORP_GITHUB_ORG").unwrap_or_default();
    let org = org.trim();
    if org.is_empty() || !org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(error(
            409,
            "github_org",
            "This company has no GitHub organization set (LASTCORP_GITHUB_ORG), so there is no code to search. That blocks nothing: go on without it",
        ));
    }
    // Words only: a qualifier such as `org:` in the text could leave the company.
    let words: String = words
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let token = token().await?;
    let reply = gh_json(
        &token,
        &[
            "api",
            "-X",
            "GET",
            "search/code",
            "-H",
            "Accept: application/vnd.github.text-match+json",
            "-f",
            &format!("q={} org:{org}", words.trim()),
            "-f",
            "per_page=8",
        ],
        None,
    )
    .await
    .map_err(|e| {
        if e.message.contains("rate limit") {
            error(
                429,
                "github_search_busy",
                "GitHub allows only a few code searches a minute for the whole company. Try again in a minute, or clone the likely repository and search there",
            )
        } else {
            e
        }
    })?;
    Ok(reply["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let excerpt = item["text_matches"][0]["fragment"].as_str().unwrap_or("");
                    let excerpt = excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
                    json!({
                        "repo": item["repository"]["full_name"],
                        "path": item["path"],
                        "excerpt": excerpt.chars().take(300).collect::<String>(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}
