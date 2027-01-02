//! What every agent does right now: the steps its running turn reports, in plain words. This is
//! for the owner's page only. It lives in memory, holds no command output and is never stored.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const KEEP: usize = 40;
/// Finished turns the owner can look back on, for each agent.
const TURNS: usize = 30;
const TEXT: usize = 600;
/// Seconds without a first model step before a running turn explains the wait.
const REPLY_DELAY_NOTICE_SECS: u64 = 20;

/// Receives each step of a running turn, in the order they happen.
pub type Report = Arc<dyn Fn(Step) + Send + Sync>;

/// A model identity that the router has selected for a call that is still in progress.
#[derive(Clone, Debug, Serialize)]
pub struct CurrentModel {
    pub agent_id: String,
    pub provider: String,
    pub model: String,
    pub selected_at: u64,
    #[serde(skip)]
    selection_order: u64,
}

/// The model identities that are authoritative right now. Finished route logs and configured
/// defaults do not enter this snapshot.
#[derive(Default)]
struct ActiveModelSelections {
    next_order: u64,
    by_selection_id: HashMap<String, CurrentModel>,
}

#[derive(Default)]
pub struct Models(Mutex<ActiveModelSelections>);

impl Models {
    fn with<T>(&self, f: impl FnOnce(&mut ActiveModelSelections) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Record a final router selection until the returned lease is dropped.
    pub fn activate(self: &Arc<Self>, agent_id: &str, provider: &str, model: &str) -> ModelLease {
        let selection_id = Uuid::new_v4().to_string();
        self.with(|models| {
            let selection_order = models.next_order;
            models.next_order = models
                .next_order
                .checked_add(1)
                .expect("active model selection order overflowed");
            models.by_selection_id.insert(
                selection_id.clone(),
                CurrentModel {
                    agent_id: agent_id.into(),
                    provider: provider.into(),
                    model: model.into(),
                    selected_at: crate::time_util::now_epoch_secs(),
                    selection_order,
                },
            );
        });
        ModelLease {
            models: self.clone(),
            selection_id,
        }
    }

    /// An on-demand view of active authoritative selections. Empty is explicitly unknown.
    pub fn view(&self) -> Value {
        self.with(|models| {
            let mut newest_by_agent: HashMap<&str, &CurrentModel> = HashMap::new();
            for model in models.by_selection_id.values() {
                let newest = newest_by_agent.entry(&model.agent_id).or_insert(model);
                if model.selection_order > newest.selection_order {
                    *newest = model;
                }
            }
            let mut snapshot: Vec<_> = newest_by_agent.into_values().cloned().collect();
            snapshot.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
            json!({
                "status": if snapshot.is_empty() { "unknown" } else { "known" },
                "models": snapshot,
            })
        })
    }
}

/// Removes exactly the selection it installed, leaving every overlapping lease intact.
pub struct ModelLease {
    models: Arc<Models>,
    selection_id: String,
}

impl Drop for ModelLease {
    fn drop(&mut self) {
        self.models.with(|models| {
            models.by_selection_id.remove(&self.selection_id);
        });
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    /// `says` (the agent's own words), `runs` (a command) or `does` (anything else).
    pub kind: String,
    pub text: String,
    /// `running`, `done` or `failed`.
    pub state: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize)]
struct ProjectedTurn<'a> {
    started: u64,
    ended: Option<u64>,
    steps: Cow<'a, VecDeque<Step>>,
}

fn delayed_step(started: u64, current_epoch_secs: u64, host_delay: Option<&str>) -> Option<Step> {
    if let Some(why) = host_delay {
        return Some(Step {
            id: "waiting".into(),
            kind: "does".into(),
            text: short(&format!("Reply delayed: waiting for the AI host ({why})")),
            state: "running".into(),
            at: current_epoch_secs,
        });
    }
    let waited = current_epoch_secs.saturating_sub(started);
    if waited >= REPLY_DELAY_NOTICE_SECS {
        return Some(Step {
            id: "waiting".into(),
            kind: "does".into(),
            text: format!(
                "Reply delayed: waiting for the AI program to answer ({waited}s on a busy Mac or provider)"
            ),
            state: "running".into(),
            at: started + REPLY_DELAY_NOTICE_SECS,
        });
    }
    None
}

#[derive(Default, Serialize)]
struct Now {
    started: u64,
    ended: Option<u64>,
    steps: VecDeque<Step>,
    #[serde(skip)]
    response: Option<String>,
}

#[derive(Default)]
pub struct Live(Mutex<HashMap<String, VecDeque<Now>>>);

impl Live {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, VecDeque<Now>>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn start(&self, id: &str, reading: usize) {
        let text = match reading {
            0 => "Goes on with its work".to_string(),
            1 => "Reads a new message".to_string(),
            n => format!("Reads {n} new messages"),
        };
        let now = crate::time_util::now_epoch_secs();
        let first = Step {
            id: "start".into(),
            kind: "does".into(),
            text,
            state: "done".into(),
            at: now,
        };
        self.with(|all| {
            let turns = all.entry(id.into()).or_default();
            turns.push_back(Now {
                started: now,
                ended: None,
                steps: VecDeque::from([first]),
                response: None,
            });
            while turns.len() > TURNS {
                turns.pop_front();
            }
        });
    }

    pub fn step(&self, id: &str, mut step: Step) {
        self.with(|all| {
            let Some(now) = all
                .get_mut(id)
                .and_then(VecDeque::back_mut)
                .filter(|now| now.ended.is_none())
            else {
                return;
            };
            if step.kind == "says" && !step.text.trim().is_empty() {
                now.response = Some(step.text.clone());
            }
            if let Some(known) = now.steps.iter_mut().find(|s| s.id == step.id) {
                known.text = step.text;
                known.state = step.state;
                return;
            }
            step.at = crate::time_util::now_epoch_secs();
            now.steps.push_back(step);
            while now.steps.len() > KEEP {
                now.steps.pop_front();
            }
        });
    }

    pub fn end(&self, id: &str) {
        self.with(|all| {
            let Some(turns) = all.get_mut(id) else {
                return;
            };
            // A turn that could not start did no work: there is nothing to look back on.
            if turns
                .back()
                .is_some_and(|now| now.ended.is_none() && now.steps.len() <= 1)
            {
                turns.pop_back();
            } else if let Some(now) = turns.back_mut().filter(|now| now.ended.is_none()) {
                now.ended = Some(crate::time_util::now_epoch_secs());
                now.response = None;
                for step in now.steps.iter_mut().filter(|s| s.state == "running") {
                    step.state = "done".into();
                }
            }
        });
    }

    /// The agent's running turn has done something: its program started.
    pub fn under_way(&self, id: &str) -> bool {
        self.with(|all| {
            all.get(id)
                .and_then(VecDeque::back)
                .is_some_and(|now| now.ended.is_none() && now.steps.len() > 1)
        })
    }

    /// The newest nonempty response from the agent's running turn.
    pub fn response(&self, id: &str) -> Option<String> {
        self.with(|all| {
            let now = all.get(id)?.back().filter(|now| now.ended.is_none())?;
            now.response.clone()
        })
    }

    /// One line for the list of agents: the agent's own last words, else its last step.
    pub fn headline(&self, id: &str) -> Option<String> {
        let current_epoch_secs = crate::time_util::now_epoch_secs();
        let host_delay = crate::router::current_host_delay();
        self.with(|all| {
            let now = all.get(id)?.back().filter(|now| now.ended.is_none())?;
            if let Some(said) = now.steps.iter().rev().find(|s| s.kind == "says") {
                return Some(said.text.chars().take(160).collect());
            }
            if now.steps.len() <= 1 {
                if let Some(waiting) =
                    delayed_step(now.started, current_epoch_secs, host_delay.as_deref())
                {
                    return Some(waiting.text.chars().take(160).collect());
                }
            }
            now.steps.back().map(|s| s.text.chars().take(160).collect())
        })
    }

    /// The last turns of an agent, oldest first; one without an end is running.
    pub fn view(&self, id: &str) -> Value {
        let current_epoch_secs = crate::time_util::now_epoch_secs();
        let host_delay = crate::router::current_host_delay();
        self.with(|all| {
            let Some(turns) = all.get(id) else {
                return json!({ "turns": Value::Null });
            };
            let projected: Vec<ProjectedTurn<'_>> = turns
                .iter()
                .map(|now| {
                    let steps = if now.ended.is_none() && now.steps.len() <= 1 {
                        match delayed_step(now.started, current_epoch_secs, host_delay.as_deref()) {
                            Some(waiting) => {
                                let mut with_wait = now.steps.clone();
                                with_wait.push_back(waiting);
                                Cow::Owned(with_wait)
                            }
                            None => Cow::Borrowed(&now.steps),
                        }
                    } else {
                        Cow::Borrowed(&now.steps)
                    };
                    ProjectedTurn {
                        started: now.started,
                        ended: now.ended,
                        steps,
                    }
                })
                .collect();
            json!({ "turns": projected })
        })
    }
}

pub(crate) fn short(text: &str) -> String {
    let text = text.trim();
    let mut out: String = text.chars().take(TEXT).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    out
}

/// The command as the agent wrote it, without the shell around it.
pub(crate) fn command(raw: &str) -> String {
    let inner = ["/bin/zsh -lc ", "/bin/bash -lc ", "bash -lc ", "zsh -lc "]
        .iter()
        .find_map(|shell| raw.strip_prefix(shell))
        .unwrap_or(raw)
        .trim();
    let unquoted = ['\'', '"']
        .iter()
        .find_map(|q| inner.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(inner);
    short(unquoted)
}

/// A company tool call in plain words.
pub(crate) fn company_tool(arguments: &Value) -> String {
    let operation = arguments["operation"].as_str().unwrap_or("a company tool");
    let args = &arguments["arguments"];
    let arg = |name: &str| args[name].as_str().unwrap_or("").to_string();
    let named = |verb: &str, name: &str| {
        let value = arg(name);
        if value.is_empty() {
            verb.to_string()
        } else {
            format!("{verb} {value}")
        }
    };
    let text = match operation {
        "send" if arg("to") == "owner" => "Writes to you".to_string(),
        "send" => format!("{}: {}", named("Writes to", "to"), arg("subject")),
        "ask_owner" => "Prepares a question for you".into(),
        "spawn" => named("Starts", "name"),
        "assign" => "Changes a role or a wake-up".into(),
        "stop" => named("Stops", "id"),
        "note" => "Writes a note for later".into(),
        "notes" | "mail" => "Reads its notes and mail".into(),
        "work" => named("Checks who else works on", "repo"),
        "claim" => named("Claims files in", "repo"),
        "release" => named("Releases its files in", "repo"),
        "alarm" => "Sets an alarm".into(),
        "rest" => "Finishes and rests".into(),
        "leave" => "Finishes its job".into(),
        "save_file" | "publish_file" => "Saves a file for you".into(),
        "app" => {
            let words = args["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            match arg("app").as_str() {
                "brain" => match words.split_once(' ') {
                    Some(("put" | "append", slug)) => format!("Saves in Brain: {slug}"),
                    Some((_, what)) => format!("Looks in Brain: {what}"),
                    None => "Looks in Brain".into(),
                },
                app => format!("Uses {app} {words}"),
            }
        }
        "whoami" | "agents" => "Looks at the team".into(),
        "github_search" => "Searches GitHub".into(),
        "github_read" => named("Reads on GitHub:", "path"),
        "github_clone" => named("Gets a copy of", "repo"),
        "github_pr" => named("Checks pull requests in", "repo"),
        "github_wait" => named("Waits for a pull request in", "repo"),
        "github_push" => named("Pushes its work to", "repo"),
        "github_open_pr" => named("Opens a pull request in", "repo"),
        "github_answer_review" => named("Answers a review in", "repo"),
        "github_close_pr" => named("Closes a pull request in", "repo"),
        "github_merge" => named("Checks the disabled generic merge path in", "repo"),
        other => format!("Uses {}", other.replace('_', " ")),
    };
    short(text.trim().trim_end_matches(':'))
}

/// One line of the provider's event stream as a step, if it says something about the work.
pub fn from_event(event: &Value) -> Option<Step> {
    let kind = event["type"].as_str()?;
    if !matches!(kind, "item.started" | "item.updated" | "item.completed") {
        return None;
    }
    let item = &event["item"];
    let (step, text) = match item["type"].as_str()? {
        "agent_message" => ("says", short(item["text"].as_str()?)),
        "command_execution" => ("runs", command(item["command"].as_str()?)),
        "mcp_tool_call" => ("does", company_tool(&item["arguments"])),
        "file_change" => {
            let files: Vec<&str> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["path"].as_str()?.rsplit('/').next())
                .take(5)
                .collect();
            ("does", short(&format!("Edits {}", files.join(", "))))
        }
        "web_search" => (
            "does",
            short(&format!(
                "Searches the web: {}",
                item["query"].as_str().unwrap_or("")
            )),
        ),
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    let state = if kind != "item.completed" {
        "running"
    } else if item["status"] == "failed" || item["exit_code"].as_i64().is_some_and(|c| c != 0) {
        "failed"
    } else {
        "done"
    };
    Some(Step {
        id: item["id"].as_str()?.into(),
        kind: step.into(),
        text,
        state: state.into(),
        at: 0,
    })
}

/// What an event says about a failure of the provider itself.
pub fn failure(event: &Value) -> Option<String> {
    match event["type"].as_str()? {
        "error" => event["message"].as_str().map(str::to_string),
        "turn.failed" => event["error"]["message"].as_str().map(str::to_string),
        _ => None,
    }
}
