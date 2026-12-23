//! What is new in Brain, for the first agent. The owner decides many things in other
//! conversations that end in Brain. LastCorp looks there every few minutes without a model and
//! mails the first agent what is new, so a decision reaches the company without a message.
use crate::company::{self, error};
use crate::lastdb::LastDbError;
use crate::shifts::Runtime;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// The record types in which the owner settles something.
const TYPES: [&str; 2] = ["decision", "preference"];
/// How far back the first look goes.
const FIRST_LOOK: &str = "7d";
const MAX_LISTED: usize = 40;

/// Records this company's agents wrote through the `app` tool, with the time the write ended.
/// They are not news. A restart forgets them, which at worst repeats a few.
#[derive(Default)]
pub struct OwnWrites(Mutex<HashMap<String, String>>);

impl OwnWrites {
    /// Remember a successful Brain command that writes the record it names.
    pub async fn note(&self, args: &[String]) {
        let writes = matches!(
            args.first().map(String::as_str),
            Some("put" | "append" | "status" | "tag" | "link")
        );
        if let (true, Some(slug)) = (writes, args.get(1)) {
            let mut own = self.0.lock().await;
            if own.len() > 2000 {
                own.clear();
            }
            own.insert(slug.clone(), crate::time_util::now_rfc3339());
        }
    }
}

struct Item {
    kind: &'static str,
    slug: String,
    title: String,
    updated_at: String,
}

pub async fn run(rt: Arc<Runtime>) {
    let every = Duration::from_secs(crate::shifts::env_number("LASTCORP_BRAIN_CHECK_SECS", 600));
    loop {
        if let Err(e) = look(&rt).await {
            eprintln!("lastcorp: brain news: {}: {}", e.code, e.message);
        }
        tokio::time::sleep(every).await;
    }
}

async fn look(rt: &Runtime) -> Result<(), LastDbError> {
    let Some(brain) = crate::deps::installed_dependencies()?
        .into_iter()
        .find(|d| d.app_id == "brain")
    else {
        return Ok(());
    };
    let agents = company::list_agents(&rt.db).await?;
    // A first agent on a break means that the owner paused the company. It catches up later.
    let Some(first) = agents
        .iter()
        .find(|a| a.parent.is_none() && a.state != company::LEFT && !a.on_break)
    else {
        return Ok(());
    };
    let since = first.brain_seen.clone();
    let mut items: Vec<Item> = Vec::new();
    for kind in TYPES {
        let args = [
            "list",
            "--type",
            kind,
            "--updated-since",
            since.as_deref().unwrap_or(FIRST_LOOK),
            "--json",
            "-n",
            "100",
        ]
        .map(str::to_string);
        let out = crate::deps::dependency_output(&brain, &args, None, 512 * 1024).await?;
        let reply: Value = serde_json::from_slice(&out)
            .map_err(|_| error(502, "brain_reply", "Brain sent no readable list"))?;
        let list = reply["items"]
            .as_array()
            .ok_or_else(|| error(502, "brain_reply", "Brain sent a list in an unknown form"))?;
        items.extend(list.iter().filter_map(|item| {
            Some(Item {
                kind,
                slug: item["slug"].as_str()?.to_string(),
                title: item["title"].as_str().unwrap_or("").to_string(),
                updated_at: item["updated_at"].as_str()?.to_string(),
            })
        }));
    }
    // `--updated-since` includes the last record seen; the times are all UTC in one format.
    items.retain(|i| since.as_deref().is_none_or(|s| i.updated_at.as_str() > s));
    let Some(newest) = items.iter().map(|i| i.updated_at.clone()).max() else {
        return Ok(());
    };
    {
        let own = rt.own_writes.0.lock().await;
        items.retain(|i| own.get(&i.slug).is_none_or(|at| i.updated_at > *at));
    }
    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    if !items.is_empty() {
        let mut body = String::from("New or changed in Brain, newest first:\n");
        for i in items.iter().take(MAX_LISTED) {
            body.push_str(&format!(
                "- {} `{}` ({}): {}\n",
                i.kind, i.slug, i.updated_at, i.title
            ));
        }
        if items.len() > MAX_LISTED {
            body.push_str(&format!(
                "- and {} older ones; `app` brain [\"list\", \"--type\", \"decision\", \"--updated-since\", \"7d\"] shows them\n",
                items.len() - MAX_LISTED
            ));
        }
        body.push_str("\nRead the ones that may concern the company (`app` brain [\"get\", \"<slug>\"]) and act on what the owner settled there as if they had told you: correct the goal, roles, plans and drafts, drop a question it answers, and put the right people to work on it. Ignore the rest. The owner needs no message about this unless something they should know changed.");
        company::send(&rt.db, "brain", &first.id, "brain", "New in Brain", &body).await?;
        rt.nudge(Some(&first.id));
    }
    company::update_agent(&rt.db, &first.id, |a| {
        a.brain_seen = Some(newest.clone());
        Ok(())
    })
    .await?;
    Ok(())
}
