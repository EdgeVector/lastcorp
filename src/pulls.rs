//! Waiting for a pull request. An agent that waits for checks or for a merge rests and gets one
//! message when it happens. LastCorp looks at GitHub once a minute without a model, for all
//! agents together, so nobody has to look again and again or ask others for the state.
use crate::company::{self, error, Agent, PullWatch, LEFT};
use crate::github::{self, PullBrief};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::shifts::Runtime;
use crate::time_util::{now_epoch_secs, now_rfc3339};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

pub const CHECKS: &str = "checks";
pub const MERGED: &str = "merged";
const MOST: usize = 20;
/// A wait ends after this time in any case, so that a forgotten one does not stay for ever.
const LONGEST_SECS: u64 = 3 * 86_400;

/// Wait for a pull request. One that is merged or closed, or has a failed check when the wait is
/// for checks, needs no wait: `reached` says so.
pub async fn wait(
    db: &LastDbClient,
    me: &str,
    repo: &str,
    number: u64,
    until: &str,
    what: &str,
) -> Result<Value, LastDbError> {
    if until != CHECKS && until != MERGED {
        return Err(error(
            400,
            "invalid_arguments",
            "`until` is `checks` or `merged`",
        ));
    }
    let brief = github::pull_briefs(repo, &[number])
        .await?
        .remove(&number)
        .ok_or_else(|| {
            error(
                404,
                "pr_not_found",
                format!("{repo}#{number} does not exist"),
            )
        })?;
    let watch = PullWatch {
        id: format!("pull-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]),
        repo: repo.into(),
        number,
        until: until.into(),
        what: what.into(),
        behind: brief.behind(),
        since: now_epoch_secs(),
    };
    // Green checks need a second look: others may not have started yet.
    if let Some(news) = news(&watch, &brief, false) {
        return Ok(json!({"reached": true, "now": news}));
    }
    company::update_agent(db, me, |a| {
        // The same wait again replaces the earlier one.
        a.pulls
            .retain(|p| !(p.repo == watch.repo && p.number == number && p.until == watch.until));
        if a.pulls.len() >= MOST {
            return Err(error(
                409,
                "too_many_watches",
                "Remove a wait first with `unwatch` (20 at most)",
            ));
        }
        a.pulls.push(watch.clone());
        Ok(())
    })
    .await?;
    Ok(
        json!({"reached": false, "watch": watch, "checks": brief.checks, "next":
        "You get one message when it happens, also while you rest. Go on with other work or rest; do not set an alarm for it, look again or report that you wait."}),
    )
}

/// What to tell the agent, if that for which it waits has happened. `twice`: the checks of this
/// head were already finished at the last look.
fn news(watch: &PullWatch, now: &PullBrief, twice: bool) -> Option<String> {
    let head: String = now.head.chars().take(9).collect();
    if now.state == "MERGED" {
        return Some("It is merged.".into());
    }
    if now.state == "CLOSED" {
        return Some("It was closed without a merge.".into());
    }
    if watch.until == CHECKS {
        return match now.checks.as_str() {
            "FAILURE" | "ERROR" => Some(format!(
                "A check failed on head {head}: {}.",
                if now.failed.is_empty() {
                    "github_pr shows which".to_string()
                } else {
                    now.failed.join(", ")
                }
            )),
            "SUCCESS" if twice => Some(format!(
                "All checks that ran on head {head} passed.{}",
                if now.behind() {
                    " It cannot be merged as it is: github_merge_plan says what to do."
                } else {
                    ""
                }
            )),
            _ => None,
        };
    }
    // Only a change counts: whoever waits for the merge of somebody else's pull request cannot
    // do anything about one that is behind already.
    (now.behind() && !watch.behind).then(|| {
        "It is not merged yet, and now its branch is behind the base or has a conflict. If it is yours or of an agent under you, update it: github_merge_plan says how. This wait is over; set it again if you still need the merge.".into()
    })
}

pub async fn run(rt: Arc<Runtime>) {
    let every = Duration::from_secs(crate::shifts::env_number("LASTCORP_PULL_CHECK_SECS", 60));
    // The head whose checks were finished at the last look, by wait.
    let mut green: HashMap<String, String> = HashMap::new();
    loop {
        tokio::time::sleep(every).await;
        if let Err(e) = look(&rt, &mut green).await {
            eprintln!("lastcorp: pull requests: {}: {}", e.code, e.message);
        }
    }
}

async fn look(rt: &Runtime, green: &mut HashMap<String, String>) -> Result<(), LastDbError> {
    let (agents, _) = rt.active_roster().await?;
    let waiting: Vec<(&Agent, &PullWatch)> = agents
        .iter()
        .filter(|a| a.state != LEFT)
        .flat_map(|a| a.pulls.iter().map(move |p| (a, p)))
        .collect();
    green.retain(|id, _| waiting.iter().any(|(_, p)| p.id == *id));
    let mut repos: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for (_, p) in &waiting {
        let numbers = repos.entry(&p.repo).or_default();
        if !numbers.contains(&p.number) {
            numbers.push(p.number);
        }
    }
    for (repo, numbers) in repos {
        // One repository that cannot be read does not hold back the others.
        let briefs = match github::pull_briefs(repo, &numbers).await {
            Ok(briefs) => briefs,
            Err(e) => {
                eprintln!(
                    "lastcorp: pull requests of {repo}: {}: {}",
                    e.code, e.message
                );
                HashMap::new()
            }
        };
        for (agent, watch) in waiting.iter().filter(|(_, p)| p.repo == repo) {
            let mut said = None;
            if let Some(brief) = briefs.get(&watch.number) {
                let twice = green.get(&watch.id) == Some(&brief.head);
                said = news(watch, brief, twice);
                if watch.behind && brief.caught_up() {
                    // From now on, falling behind is news.
                    caught_up(rt, agent, watch).await;
                }
                if brief.checks == "SUCCESS" {
                    green.insert(watch.id.clone(), brief.head.clone());
                } else {
                    green.remove(&watch.id);
                }
            }
            if said.is_none() && now_epoch_secs().saturating_sub(watch.since) > LONGEST_SECS {
                said = Some("Nothing happened for three days, so this wait is over.".into());
            }
            if let Some(said) = said {
                if let Err(e) = tell(rt, agent, watch, &said).await {
                    eprintln!("lastcorp: pull requests: {}: {}", e.code, e.message);
                }
            }
        }
    }
    Ok(())
}

async fn caught_up(rt: &Runtime, agent: &Agent, watch: &PullWatch) {
    let saved = company::update_agent(&rt.db, &agent.id, |a| {
        for p in a.pulls.iter_mut().filter(|p| p.id == watch.id) {
            p.behind = false;
        }
        Ok(())
    })
    .await;
    if let Err(e) = saved {
        eprintln!("lastcorp: pull requests: {}: {}", e.code, e.message);
    }
}

async fn tell(
    rt: &Runtime,
    agent: &Agent,
    watch: &PullWatch,
    said: &str,
) -> Result<(), LastDbError> {
    let name = format!("{}#{}", watch.repo, watch.number);
    let body = format!(
        "https://github.com/{}/pull/{}\n{said}\nYou waited for: {}",
        watch.repo, watch.number, watch.what
    );
    // One write list ends the wait and brings the message, so neither happens alone. A conflict
    // or a failure leaves the wait as it is, for the next look.
    let Some((mut now, revision)) = company::read_agent(&rt.db, &agent.id).await? else {
        return Ok(());
    };
    // The list of agents can be a moment old: only a wait that is still there is answered.
    if now.state == LEFT || !now.pulls.iter().any(|p| p.id == watch.id) {
        return Ok(());
    }
    now.pulls.retain(|p| p.id != watch.id);
    now.updated_at = now_rfc3339();
    let subject = format!("News on {name}");
    let mail = company::mail_write("watch", &agent.id, "watch", &subject, &body, "")?.1;
    rt.db
        .write_list(vec![company::agent_write(&now, Some(&revision))?, mail])
        .await?;
    rt.nudge(Some(&agent.id));
    Ok(())
}
