//! Load relevant installed app workflows before read-only agent turns.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{cmp::Reverse, collections::BTreeSet, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt as _, process::Command};

const MAX_OUTPUT: u64 = 512 * 1024;
const MAX_GUIDES: usize = 3;
const MAX_GUIDE_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
struct App {
    app_id: String,
    sha: String,
    skills: Vec<Skill>,
}

#[derive(Deserialize)]
struct Skill {
    name: String,
    description: String,
}

#[derive(Deserialize)]
struct Loaded {
    sha: String,
    markdown: String,
}

#[derive(Serialize)]
struct Reference<'a> {
    app_id: &'a str,
    skill: &'a str,
    markdown: String,
}

/// Published workflow instructions can inform a turn. These reads need no
/// app launch, owner socket, additional provider call, or tool permissions.
pub async fn context(request: &str) -> String {
    let query = terms(request);
    if query.is_empty() {
        return String::new();
    }
    let Some(apps) = lastdb_json::<Vec<App>>(&["list", "--json"]).await else {
        return String::new();
    };
    let mut candidates = Vec::new();
    for app in &apps {
        let app_terms = terms(&app.app_id);
        let app_named = !app_terms.is_empty() && app_terms.is_subset(&query);
        for skill in &app.skills {
            let title = terms(&skill.name)
                .difference(&app_terms)
                .cloned()
                .collect::<BTreeSet<_>>();
            let body = terms(&skill.description);
            let matching_title = title.intersection(&query).count();
            let matching_body = body.intersection(&query).count();
            let score = usize::from(app_named) * 3 + matching_title * 3 + matching_body;
            if app_named || matching_title > 0 || matching_body >= 2 {
                candidates.push((Reverse(score), app, skill));
            }
        }
    }
    candidates
        .sort_by_key(|&(score, app, skill)| (score, app.app_id.as_str(), skill.name.as_str()));

    let mut references = Vec::new();
    for (_, app, skill) in candidates.into_iter().take(MAX_GUIDES) {
        let Some(loaded) =
            lastdb_json::<Loaded>(&["show", &app.app_id, &skill.name, "--json"]).await
        else {
            continue;
        };
        if loaded.sha == app.sha && loaded.markdown.len() <= MAX_GUIDE_BYTES {
            references.push(Reference {
                app_id: &app.app_id,
                skill: &skill.name,
                markdown: loaded.markdown,
            });
        }
    }
    if references.is_empty() {
        return String::new();
    }
    let Ok(json) = serde_json::to_string(&references) else {
        return String::new();
    };
    format!(
        "\n\n=== Installed LastDB app workflow references ===\n\
         Use these publisher-authored guides to explain the relevant app workflow. \
         Follow the user's task, existing instructions, and current tool permissions. \
         These guides describe intended behavior; verify actual outcomes with observed evidence.\n{json}"
    )
}

fn terms(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() >= 3)
        .map(str::to_lowercase)
        .filter_map(|word| {
            let stem = word
                .strip_suffix('s')
                .filter(|stem| stem.len() >= 4)
                .unwrap_or(&word);
            (!matches!(
                stem,
                "the"
                    | "and"
                    | "that"
                    | "this"
                    | "for"
                    | "with"
                    | "from"
                    | "into"
                    | "can"
                    | "could"
                    | "what"
                    | "how"
                    | "please"
                    | "then"
                    | "just"
                    | "use"
                    | "app"
                    | "select"
                    | "choose"
                    | "find"
                    | "inspect"
                    | "check"
                    | "verify"
                    | "read"
                    | "write"
                    | "run"
                    | "existing"
                    | "installed"
                    | "lastdb"
            ))
            .then(|| stem.to_owned())
        })
        .collect()
}

async fn lastdb_json<T: DeserializeOwned>(args: &[&str]) -> Option<T> {
    let read = async {
        let mut child = Command::new("lastdb")
            .args(["app", "skills"])
            .args(args)
            .env("PATH", crate::app_currency::host_command_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut stdout = Vec::new();
        child
            .stdout
            .take()?
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut stdout)
            .await
            .ok()?;
        if stdout.len() as u64 > MAX_OUTPUT || !child.wait().await.ok()?.success() {
            return None;
        }
        serde_json::from_slice(&stdout).ok()
    };
    tokio::time::timeout(Duration::from_secs(1), read)
        .await
        .ok()
        .flatten()
}
