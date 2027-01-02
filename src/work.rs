//! Who else works on a repository. The owner and their other agents change the same
//! repositories, and an agent's shell sees none of that. LastCorp looks for it: the current
//! situation (a declared dependency), the claims and unfinished worktrees on this machine
//! (the program named in `LASTCORP_WORK_COMMAND`) and the open pull requests.
use crate::company::{self, error};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::time_util::{now_epoch_secs, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;

const SITUATIONS: &str = "situations";
/// An open pull request that nobody touched for this long does not hold its files.
const QUIET_SECS: u64 = 48 * 3600;
/// Programs that open pull requests to update dependencies. Nobody works on such a pull
/// request, and it renews itself after every change to the main branch.
const DEPENDENCY_BOTS: [&str; 3] = ["dependabot", "renovate", "mend-bolt-for-github"];
/// The most worktrees whose merged pull request `work` looks up in one call.
const MAX_MERGED_LOOKUPS: usize = 8;
/// The most open pull requests whose first description `work` reads in one call to see whose they are.
const MAX_OPENER_LOOKUPS: usize = 8;
/// Git writes a worktree's files this close to the time it gives the commit.
const SAME_COMMIT_SECS: f64 = 3.0;
const MAX_PATHS: usize = 40;
const MAX_FILES: usize = 25;

fn paths(args: &Value) -> Result<Vec<String>, LastDbError> {
    let list: Vec<String> = args["paths"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|p| p.trim().trim_end_matches('/').to_string())
                .collect()
        })
        .unwrap_or_default();
    let fits = |p: &String| {
        !p.is_empty()
            && p.len() <= 400
            && !p.starts_with(['/', '-'])
            && !p.contains(['*', '\0'])
            && p.split('/').all(|part| part != ".." && part != ".")
    };
    if list.len() > MAX_PATHS || !list.iter().all(fits) {
        return Err(error(
            400,
            "invalid_arguments",
            format!("`paths` lists at most {MAX_PATHS} files or directories inside the repository, for example [\"src/sync\", \"README.md\"]"),
        ));
    }
    Ok(list)
}

/// True when one is the other, or a directory that holds it.
fn overlap(a: &str, b: &str) -> bool {
    within(a, b) || within(b, a)
}

/// True when `file` is `dir` or lies in it.
fn within(file: &str, dir: &str) -> bool {
    file.to_lowercase()
        .strip_prefix(&dir.to_lowercase())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The files that matter to the caller: those that overlap, or all when no paths are given.
fn relevant(files: &[String], wanted: &[String]) -> Vec<String> {
    files
        .iter()
        .filter(|f| wanted.is_empty() || wanted.iter().any(|w| overlap(f, w)))
        .cloned()
        .collect()
}

const SESSION_PREFIX: &str = "lastcorp-";

fn session(agent: &str) -> String {
    format!("{SESSION_PREFIX}{agent}")
}

/// The sessions of everyone above an agent, its own boss first. Their claims cover the agent.
async fn bosses(db: &LastDbClient, agent: &str) -> Result<Vec<String>, LastDbError> {
    let mut current = agent.to_string();
    let mut seen = HashSet::from([current.clone()]);
    let mut out = Vec::new();
    while let Some((record, _)) = company::read_agent(db, &current).await? {
        let Some(boss) = record.parent else {
            break;
        };
        if !seen.insert(boss.clone()) {
            break;
        }
        out.push(session(&boss));
        current = boss;
    }
    Ok(out)
}

fn above(agents: &[company::Agent], agent: &str) -> Vec<String> {
    let mut above: Vec<String> = Vec::new();
    let mut id = agent.to_string();
    while let Some(boss) = agents
        .iter()
        .find(|a| a.id == id)
        .and_then(|a| a.parent.clone())
    {
        if above.contains(&boss) {
            break;
        }
        above.push(boss.clone());
        id = boss;
    }
    above.iter().map(|id| session(id)).collect()
}

/// The agent that answers for an open pull request, or none when nobody here opened it or
/// GitHub does not say. The last line of the first description names the agent that opened it; when
/// that one has left, its pull requests belong to the nearest agent above it that is still here.
async fn answers_for(agents: &[company::Agent], repo: &str, number: u64) -> Option<String> {
    let mark = crate::github::opener_mark(repo, number).await.ok()??;
    let (_, holder) = crate::pulls::holder(agents, &mark)?;
    Some(holder.id.clone())
}

fn work_program() -> Option<PathBuf> {
    let value = std::env::var("LASTCORP_WORK_COMMAND").ok()?;
    let path = PathBuf::from(value.trim());
    path.is_absolute().then_some(path)
}

async fn host(args: &[String]) -> Result<Option<crate::github::Output>, LastDbError> {
    let Some(program) = work_program() else {
        return Ok(None);
    };
    crate::github::run(&program, args, None, None, &std::env::temp_dir(), 40)
        .await
        .map(Some)
}

async fn on_this_machine(db: &LastDbClient, repo: &str) -> Result<Option<Value>, LastDbError> {
    let Some(out) = host(&["work".into(), repo.into()]).await? else {
        return Ok(None);
    };
    if !out.ok {
        return Err(error(502, "work_command", tail(&out.stderr)));
    }
    let mut reply: Value = serde_json::from_str(&out.stdout)
        .map_err(|_| error(502, "work_command", "It printed no JSON"))?;
    if !reply["claims"].is_array() || !reply["worktrees"].is_array() {
        return Err(error(502, "work_command", "It printed an unknown form"));
    }
    if let Some(claims) = reply["claims"].as_array_mut() {
        end_left_behind(db, claims).await;
    }
    Ok(Some(reply))
}

/// End the claims whose agent left the company, and take them off the list. Such an agent
/// changes nothing any more, and nobody else can end its claim. Its unfinished work still
/// shows as a worktree or a pull request.
async fn end_left_behind(db: &LastDbClient, claims: &mut Vec<Value>) {
    let left: HashSet<String> = {
        let claim_owner_ids: HashSet<&str> = claims
            .iter()
            .filter_map(|c| c["owner"].as_str()?.strip_prefix(SESSION_PREFIX))
            .filter(|id| !id.is_empty())
            .collect();
        if claim_owner_ids.is_empty() {
            return;
        }
        // Read after the claims, so that an agent that came back in between keeps its own.
        let Ok(agents) = company::changed_agents(db, &claim_owner_ids).await else {
            return;
        };
        agents
            .into_iter()
            .filter(|a| a.state == company::LEFT)
            .map(|a| session(&a.id))
            .collect()
    };
    let mut kept = Vec::new();
    for claim in claims.drain(..) {
        let owner = claim["owner"].as_str().unwrap_or_default();
        if !left.contains(owner) || !end_claim(&claim).await {
            kept.push(claim);
        }
    }
    *claims = kept;
}

/// True when the program ended this claim.
async fn end_claim(claim: &Value) -> bool {
    let (Some(owner), Some(repo), Some(topic)) = (
        claim["owner"].as_str(),
        claim["repo"].as_str(),
        claim["topic"].as_str(),
    ) else {
        return false;
    };
    let argv = ["release", owner, repo, topic].map(str::to_string);
    matches!(host(&argv).await, Ok(Some(out)) if out.ok)
}

/// End every claim of agents that just left, in the background: the owner's other agents on
/// this machine are free to go on at once. An agent that came back meanwhile keeps its claims.
/// What this misses, `on_this_machine` ends later.
pub fn agents_left(db: &LastDbClient, ids: &[String]) {
    let gone: Vec<String> = ids.iter().map(|id| session(id)).collect();
    if gone.is_empty() || work_program().is_none() {
        return;
    }
    let db = db.clone();
    tokio::spawn(async move {
        let Ok(Some(out)) = host(&["status".into(), "--json".into()]).await else {
            return;
        };
        let mut reply: Value = serde_json::from_str(&out.stdout).unwrap_or_default();
        if let Some(claims) = reply["claims"].as_array_mut() {
            claims.retain(|c| gone.iter().any(|g| c["owner"].as_str() == Some(g.as_str())));
            end_left_behind(&db, claims).await;
        }
    });
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(600);
    text.chars().skip(skip).collect()
}

async fn situation(repo: &str) -> Result<Value, LastDbError> {
    let Some(app) = crate::deps::installed_dependencies()?
        .into_iter()
        .find(|d| d.app_id == SITUATIONS)
    else {
        return Err(error(404, "app_missing", "The app is not installed"));
    };
    let args = ["brief", "--repo", repo, "--json"].map(str::to_string);
    let out = crate::deps::dependency_output(&app, &args, None, 512 * 1024).await?;
    let reply: Value = serde_json::from_slice(&out)
        .map_err(|_| error(502, "situations_reply", "It sent no readable list"))?;
    let (Some(headline), Some(area)) =
        (reply["headline"].as_array(), reply["area_items"].as_array())
    else {
        return Err(error(502, "situations_reply", "It sent an unknown form"));
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut items = Vec::new();
    // The repository's own items carry their detail; the rest of the headline only its title.
    for (item, full) in area
        .iter()
        .map(|i| (i, true))
        .chain(headline.iter().map(|i| (i, false)))
    {
        let slug = item["slug"].as_str().unwrap_or("");
        if seen.contains(&slug) {
            continue;
        }
        seen.push(slug);
        let mut row = json!({"slug": slug, "level": item["level"], "title": item["title"],
            "areas": item["areas"], "review_by": item["review_by"]});
        if full {
            let detail = item["detail"].as_str().unwrap_or("");
            row["detail"] = json!(detail.chars().take(700).collect::<String>());
        }
        items.push(row);
    }
    Ok(json!(items))
}

/// A part that could not be read says so, and says that it stops nothing by itself.
fn unread(what: &str, e: LastDbError) -> Value {
    json!({"not_read": format!("{what}: {} ({})", e.message, e.code)})
}

fn dependency_bot(pull: &Value) -> bool {
    let author = &pull["author"];
    author["__typename"].as_str() == Some("Bot")
        && author["login"]
            .as_str()
            .is_some_and(|login| DEPENDENCY_BOTS.contains(&login))
}

/// The worktrees that hold wanted files but whose work is on the main branch, by name, each
/// with its merged pull request. After a squash merge Git still calls such a branch unmerged,
/// and the program that lists worktrees asks no GitHub. It must be certain that nothing newer
/// is there: the last thing Git did in the worktree was to make a commit of that pull request,
/// and every file it still lists is in it. Otherwise the worktree keeps its files.
async fn merged_worktrees(repo: &str, machine: &Value, wanted: &[String]) -> Vec<(String, u64)> {
    let trees: Vec<&Value> = machine["worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tree| tree["branch"].is_string() && tree["name"].is_string())
        .filter(|tree| tree["more_files"].as_u64().unwrap_or(0) == 0)
        .filter(|tree| !relevant(&strings(&tree["files"]), wanted).is_empty())
        .take(MAX_MERGED_LOOKUPS)
        .collect();
    if wanted.is_empty() || trees.is_empty() {
        return Vec::new();
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let branches: Vec<String> = trees.iter().map(|tree| text(&tree["branch"])).collect();
    let pulls = crate::github::merged_from(repo, &branches)
        .await
        .unwrap_or_default();
    trees
        .into_iter()
        .filter_map(|tree| {
            let touched = tree["touched"].as_f64()?;
            let files = strings(&tree["files"]);
            let pull = pulls.iter().find(|pull| {
                tree["branch"].as_str() == Some(pull.branch.as_str())
                    && pull
                        .committed
                        .iter()
                        .any(|at| (touched - *at as f64).abs() <= SAME_COMMIT_SECS)
                    && files.iter().all(|file| pull.files.contains(file))
            })?;
            Some((text(&tree["name"]), pull.number))
        })
        .collect()
}

/// `work {repo, paths?}`.
pub async fn look(db: &LastDbClient, agent: &str, args: &Value) -> Result<Value, LastDbError> {
    crate::github::repository(args)?;
    paths(args)?;
    let agents = company::list_agents(db).await?;
    look_with_agents(db, &agents, agent, args).await
}

pub async fn look_with_agents(
    db: &LastDbClient,
    agents: &[company::Agent],
    agent: &str,
    args: &Value,
) -> Result<Value, LastDbError> {
    let repo = crate::github::repository(args)?;
    let wanted = paths(args)?;
    let above = above(agents, agent);
    let (situation, machine, pulls) = tokio::join!(
        situation(&repo),
        on_this_machine(db, &repo),
        crate::github::open_pulls(&repo)
    );
    let now = now_epoch_secs();
    let mine = session(agent);
    let mut in_the_way: Vec<String> = Vec::new();
    let mut not_read: Vec<String> = Vec::new();
    // Open pull requests that change these files, but belong to the agent or one above it.
    let mut own_pulls: Vec<String> = Vec::new();
    let mut opener_lookups = 0;

    let situation = situation.unwrap_or_else(|e| {
        not_read.push("situation".into());
        unread("the current situation", e)
    });

    let (claims, worktrees) = match machine {
        Ok(None) => (
            json!("This company has no shared claims set up. That stops nothing."),
            json!("Not visible in this company. That stops nothing."),
        ),
        Err(e) => {
            not_read.push("claims and worktrees".into());
            let part = unread("claims and worktrees", e);
            (part.clone(), part)
        }
        Ok(Some(reply)) => {
            let mut claims = Vec::new();
            for claim in reply["claims"].as_array().into_iter().flatten() {
                let files = relevant(&strings(&claim["paths"]), &wanted);
                if files.is_empty() {
                    continue;
                }
                let owner = claim["owner"].as_str().unwrap_or("someone");
                let covers = above.iter().any(|boss| boss == owner);
                if owner != mine && !covers && !wanted.is_empty() {
                    in_the_way.push(format!("{owner} claimed {}", files.join(", ")));
                }
                let left = claim["until"].as_f64().unwrap_or(0.0) as u64;
                claims.push(
                    json!({"owner": owner, "yours": owner == mine, "covers_you": covers, "topic": claim["topic"],
                    "paths": files, "minutes_left": left.saturating_sub(now) / 60}),
                );
            }
            let merged = merged_worktrees(&repo, &reply, &wanted).await;
            let mut worktrees = Vec::new();
            for tree in reply["worktrees"].as_array().into_iter().flatten() {
                let all = strings(&tree["files"]);
                let files = relevant(&all, &wanted);
                let cut = tree["more_files"].as_u64().unwrap_or(0) > 0;
                if files.is_empty() && !cut {
                    continue;
                }
                let name = tree["branch"]
                    .as_str()
                    .or(tree["name"].as_str())
                    .unwrap_or("unnamed");
                let merged_in = merged
                    .iter()
                    .find(|(n, _)| tree["name"].as_str() == Some(n.as_str()))
                    .map(|(_, number)| *number);
                if files.is_empty() {
                    not_read.push(format!("all files of the worktree with branch {name}"));
                } else if !wanted.is_empty() && merged_in.is_none() {
                    in_the_way.push(format!(
                        "unfinished work on this machine, branch {name}, changes {}",
                        short(&files)
                    ));
                }
                let touched = tree["touched"].as_f64().unwrap_or(0.0) as u64;
                worktrees.push(
                    json!({"branch": name, "files": &files[..files.len().min(MAX_FILES)],
                    "file_count": files.len(), "hours_ago": now.saturating_sub(touched) / 3600,
                    "list_is_cut": cut, "merged_in": merged_in}),
                );
            }
            if reply["unreadable"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                not_read.push(format!(
                    "the worktrees {}",
                    short(&strings(&reply["unreadable"]))
                ));
            }
            (json!(claims), json!(worktrees))
        }
    };

    let pulls = match pulls {
        Err(e) => {
            not_read.push("open pull requests".into());
            unread("open pull requests", e)
        }
        Ok(list) => {
            let mut rows = Vec::new();
            let quiet_for = |pull: &Value| {
                let updated = pull["updatedAt"].as_str().and_then(parse_rfc3339_secs);
                now.saturating_sub(updated.unwrap_or(now))
            };
            // Last changed first: the ones beyond a full page matter only when all are recent.
            if list.len() >= crate::github::PULLS_PAGE
                && list.last().is_some_and(|p| quiet_for(p) < QUIET_SECS)
            {
                not_read.push(format!("pull requests after the newest {}", list.len()));
            }
            for pull in &list {
                let nodes = pull["files"]["nodes"].as_array().into_iter().flatten();
                let mut all: Vec<String> = nodes
                    .filter_map(|f| f["path"].as_str().map(str::to_string))
                    .collect();
                let count = pull["files"]["totalCount"].as_u64().unwrap_or(0);
                let mut cut = count > all.len() as u64;
                let quiet = quiet_for(pull);
                let number = &pull["number"];
                if cut && !wanted.is_empty() && quiet < QUIET_SECS {
                    let id = number.as_u64().unwrap_or(0);
                    if let Ok(files) = crate::github::pull_files(&repo, id).await {
                        cut = count > files.len() as u64;
                        all = files;
                    }
                    if cut {
                        not_read.push(format!("all files of pull request #{number}"));
                    }
                }
                let files = relevant(&all, &wanted);
                // A cut list may hide an overlap, so such a pull request is always shown.
                if files.is_empty() && !cut && !wanted.is_empty() {
                    continue;
                }
                let bot = dependency_bot(pull);
                let mut owner = None;
                let mut yours = false;
                let mut covers = false;
                if !files.is_empty() && !wanted.is_empty() && quiet < QUIET_SECS && !bot {
                    if let Some(id) = number
                        .as_u64()
                        .filter(|_| opener_lookups < MAX_OPENER_LOOKUPS)
                    {
                        opener_lookups += 1;
                        owner = answers_for(agents, &repo, id).await;
                    }
                    yours = owner.as_deref() == Some(agent);
                    covers = owner
                        .as_deref()
                        .is_some_and(|id| above.contains(&session(id)));
                    let whose = owner
                        .as_deref()
                        .map(|id| format!(" of {id}"))
                        .unwrap_or_default();
                    let line = format!("pull request #{number}{whose} changes {}", short(&files));
                    if yours || covers {
                        own_pulls.push(line);
                    } else {
                        in_the_way.push(line);
                    }
                }
                // Not checked against the first description: the present one is enough to say whose
                // it is, but not to take it out of the way.
                if owner.is_none() && !bot {
                    let mark = pull["body"].as_str().and_then(crate::github::mark_in);
                    if let Some((_, holder)) =
                        mark.and_then(|mark| crate::pulls::holder(agents, &mark))
                    {
                        yours = holder.id == agent;
                        covers = above.contains(&session(&holder.id));
                        owner = Some(holder.id.clone());
                    }
                }
                rows.push(
                    json!({"number": number, "title": pull["title"], "branch": pull["headRefName"],
                    "author": pull["author"]["login"], "draft": pull["isDraft"],
                    "files": &files[..files.len().min(MAX_FILES)], "file_count": count,
                    "list_is_cut": cut, "last_change_hours_ago": quiet / 3600,
                    "dependency_bot": bot, "belongs_to": owner, "yours": yours,
                    "covers_you": covers}),
                );
            }
            json!(rows)
        }
    };

    let mut next = if wanted.is_empty() {
        "Pick your piece, then call `work` again with the `paths` it changes."
    } else if !in_the_way.is_empty() {
        "Someone is working on these files. Leave them alone: take another piece, or narrow yours to files that are free. Look again when they are done, or after two days: work that nobody touched for that long holds no files. Do not look for a custodian or ask for a handover."
    } else if !not_read.is_empty() {
        "Nothing is in the way in what could be read. Try once more in a minute for the rest. If it still fails, do not wait for it: go on, with a claim if that works, and name the part you could not check in the pull request."
    } else {
        "Nobody is working on these files. If no item in `situation` speaks against it, `claim` them and start; nobody has to confirm that. A worktree with `merged_in` is finished work, and an older open pull request or one of a `dependency_bot` does not hold its files: read it first, leave its branch alone, and say in yours how they relate."
    }
    .to_string();
    if !own_pulls.is_empty() {
        next.push_str(" Your own team's open work is in `own_pull_requests`: it holds nothing against you, and nobody else will finish it, so do not wait for it. When `yours` is true, also because its author has left, finish it now: `claim` the files, fix what the review found on its own branch, push, and ask for a new review; or close it with github_close_pr and replace it. When `covers_you` is true it belongs to an agent above you: do the part you were given. For another change to the same files, build on that branch or finish it first.");
    }
    Ok(
        json!({"repo": repo, "paths": wanted, "in_the_way": in_the_way,
        "own_pull_requests": own_pulls, "not_read": not_read, "next": next,
        "situation": situation, "claims": claims, "worktrees": worktrees,
        "open_pull_requests": pulls}),
    )
}

fn short(files: &[String]) -> String {
    let mut text = files[..files.len().min(4)].join(", ");
    if files.len() > 4 {
        text.push_str(&format!(" and {} more", files.len() - 4));
    }
    text
}

fn topic(args: &Value) -> Result<String, LastDbError> {
    let topic = args["topic"].as_str().unwrap_or("").trim().to_lowercase();
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if topic.is_empty() || topic.len() > 80 || topic.starts_with('-') || !topic.chars().all(fits) {
        return Err(error(
            400,
            "invalid_arguments",
            "`topic` names the change in lowercase words, for example \"restore-member-files\"",
        ));
    }
    Ok(topic)
}

const NO_CLAIMS: &str = "This company has no shared claims set up. That stops nothing: go on.";

/// `claim {repo, topic, paths}`: tell every other agent on this machine who changes these files.
/// When someone above the agent already claimed the change, that claim covers the agent: it is
/// renewed, with any new paths, and nothing has to be handed over.
pub async fn claim(db: &LastDbClient, agent: &str, args: &Value) -> Result<Value, LastDbError> {
    let repo = crate::github::repository(args)?;
    let wanted = paths(args)?;
    if wanted.is_empty() {
        return Err(error(
            400,
            "invalid_arguments",
            "`paths` lists the files or directories you will change",
        ));
    }
    let topic = topic(args)?;
    let mine = session(agent);
    let above = bosses(db, agent).await?;
    let mut argv = vec!["claim".into(), mine.clone(), repo.clone(), topic.clone()];
    argv.extend(wanted.iter().cloned());
    let mut next = "Release it when the change is merged or given up.".to_string();
    if let Ok(Some(reply)) = on_this_machine(db, &repo).await {
        let claims = reply["claims"].as_array().cloned().unwrap_or_default();
        let covering = above.iter().find_map(|boss| {
            claims.iter().find(|c| {
                c["owner"].as_str() == Some(boss.as_str())
                    && (c["topic"].as_str() == Some(topic.as_str())
                        || !relevant(&strings(&c["paths"]), &wanted).is_empty())
            })
        });
        if let Some(cover) = covering {
            let owner = cover["owner"].as_str().unwrap_or_default();
            let held = strings(&cover["paths"]);
            let missing: Vec<String> = wanted
                .iter()
                .filter(|w| !held.iter().any(|h| within(w, h)))
                .cloned()
                .collect();
            argv = vec![
                "claim".into(),
                owner.into(),
                repo.clone(),
                cover["topic"].as_str().unwrap_or_default().into(),
            ];
            argv.extend(if missing.is_empty() { held } else { missing });
            next = format!("The claim of {owner}, who is above you, covers you: start. It also covers others who work under them, so change only the files that are your part. {owner} releases it.");
        }
    }
    let mut said = String::new();
    for attempt in 0..2 {
        match host(&argv).await {
            Ok(None) => return Ok(json!({"claimed": false, "note": NO_CLAIMS})),
            Ok(Some(out)) if out.ok => {
                return Ok(json!({"claimed": true, "claim": tail(&out.stdout), "next": next}))
            }
            Ok(Some(out)) => said = tail(&out.stderr),
            Err(e) => said = e.message,
        }
        // The program fails in the same way when someone else holds the claim and when it does
        // not work. The list of claims tells which it is.
        let Ok(Some(reply)) = on_this_machine(db, &repo).await else {
            continue;
        };
        let held = reply["claims"].as_array().into_iter().flatten().any(|c| {
            let owner = c["owner"].as_str().unwrap_or_default();
            owner != mine
                && !above.iter().any(|boss| boss == owner)
                && (c["topic"].as_str() == Some(topic.as_str())
                    || !relevant(&strings(&c["paths"]), &wanted).is_empty())
        });
        if held {
            return Err(error(
                409,
                "claimed",
                format!("{said} That claim is not yours to take: pick another piece, or files that are free."),
            ));
        }
        if attempt == 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    Ok(
        json!({"claimed": false, "note": format!("The claims on this machine do not work right now ({said}). Nobody refused you. If `work` shows nobody in the way, go on without a claim and say so in the pull request.")}),
    )
}

/// `release {repo, topic}`. The program also succeeds when nothing matches, so a wrong topic
/// would look like a released claim. The agent hears which claims it does hold instead.
pub async fn release(db: &LastDbClient, agent: &str, args: &Value) -> Result<Value, LastDbError> {
    let repo = crate::github::repository(args)?;
    let topic = topic(args)?;
    let mine = session(agent);
    if let Ok(Some(reply)) = on_this_machine(db, &repo).await {
        let held: Vec<&str> = reply["claims"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["owner"].as_str() == Some(mine.as_str()))
            .filter_map(|c| c["topic"].as_str())
            .collect();
        if held.is_empty() {
            return Ok(json!({"released": false,
                "note": format!("You hold no claim on {repo}. If you worked under the claim of someone above you, they release it.")}));
        }
        if !held.contains(&topic.as_str()) {
            return Err(error(
                404,
                "no_such_claim",
                format!("You hold no claim `{topic}` on {repo}. Your claims there: {}. Release them by that topic.", held.join(", ")),
            ));
        }
    }
    let argv = ["release".into(), mine, repo, topic];
    match host(&argv).await? {
        None => Ok(json!({"note": NO_CLAIMS})),
        Some(out) if out.ok => Ok(json!({"released": tail(&out.stdout)})),
        Some(out) => Err(error(
            502,
            "work_command",
            format!(
                "{} The claim ends by itself two hours after it was last renewed.",
                tail(&out.stderr)
            ),
        )),
    }
}
