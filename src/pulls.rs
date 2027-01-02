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

/// The agent whose mark a pull request has, and the agent that answers for it now: itself, or
/// when it has left, the nearest agent above it that is still here.
pub fn holder<'a>(agents: &'a [Agent], mark: &str) -> Option<(&'a Agent, &'a Agent)> {
    let opener = agents.iter().find(|a| github::pull_mark(&a.id) == mark)?;
    let mut agent = opener;
    for _ in 0..agents.len() {
        if agent.state != LEFT {
            return Some((opener, agent));
        }
        let boss = agent.parent.as_deref()?;
        agent = agents.iter().find(|a| a.id == boss)?;
    }
    None
}

/// Whose a pull request is, for the agent `me` that looks at it. All agents and the owner share
/// one GitHub account, so its author there says nothing.
pub fn whose(agents: &[Agent], me: &str, mark: Option<&str>, open: bool) -> Value {
    let Some(mark) = mark else {
        return json!({"belongs_to": null, "note": "No agent of this company opened it with github_open_pr."});
    };
    let Some((opener, holder)) = holder(agents, mark) else {
        return json!({"belongs_to": null, "note": "An agent opened it, but nobody here answers for it any more."});
    };
    let yours = holder.id == me;
    let left = opener.state == LEFT;
    let note = match (yours, left) {
        _ if !open => String::new(),
        (true, true) => "An agent under you opened it and has left, so it is yours now. Nobody else works on it: a wait or a comment does not move it. Finish it on its own branch, or close it with github_close_pr.".into(),
        (true, false) => "You opened it, so finishing it is yours.".into(),
        (false, _) => format!("If you need it, write to {} with `send`; a comment on GitHub wakes nobody here.", holder.id),
    };
    json!({"belongs_to": holder.id, "yours": yours, "author_left": left, "note": note})
}

const YOUR_OWN_DRAFT: &str = "It is still a draft, which nobody merges, and it is yours: you opened it, or an agent under you did and has left. So nobody else ends this wait. Finish it on its own branch: update it, have it reviewed, then call github_open_pr for its branch without `draft` to mark it ready for review. Or close it with github_close_pr, when something else replaces it. If it stays a draft because only the owner may allow the change, ask with `ask_owner` and the card that waits for it.";

/// Whether `me` waits for the merge of a draft that only `me` can finish.
fn own_draft(agents: &[Agent], me: &str, until: &str, now: &PullBrief) -> bool {
    until == MERGED
        && now.state == "OPEN"
        && now.draft
        && now
            .mark
            .as_deref()
            .and_then(|mark| holder(agents, mark))
            .is_some_and(|(_, holder)| holder.id == me)
}

/// Wait for a pull request. One that is merged or closed, or has a failed check when the wait is
/// for checks, needs no wait: `reached` says so. The merge of a draft that only the caller can
/// finish is refused, because it would never come.
pub async fn wait(
    db: &LastDbClient,
    agents: &[Agent],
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
    if own_draft(agents, me, until, &brief) {
        return Err(error(409, "nobody_ends_this_wait", YOUR_OWN_DRAFT));
    }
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
        json!({"reached": false, "watch": watch, "checks": brief.checks,
        "whose": whose(agents, me, brief.mark.as_deref(), true), "next":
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
                "A check failed on head {head}: {}. github_pr shows the end of its log: read that before you change anything.",
                if now.failed.is_empty() {
                    "its name did not arrive".to_string()
                } else {
                    now.failed.join(", ")
                }
            )),
            "SUCCESS" if twice => Some(format!(
                "All checks that ran on head {head} passed.{}{}",
                match now.open_threads {
                    0 => String::new(),
                    n => format!(
                        " But {n} review comment{} on it not resolved: read open_review_comments in github_pr now. {}",
                        if n == 1 { " is" } else { "s are" },
                        github::OPEN_THREADS
                    ),
                },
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
    if repos.is_empty() {
        return Ok(());
    }
    // Also those that left: a draft of one of them falls to the agent above it.
    let everyone = rt.roster_snapshot().await?;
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
                said = news(watch, brief, twice).or_else(|| {
                    own_draft(&everyone, &agent.id, &watch.until, brief)
                        .then(|| YOUR_OWN_DRAFT.to_string())
                });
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
