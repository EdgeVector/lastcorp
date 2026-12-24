//! What every agent does right now: the steps its running turn reports, in plain words. This is
//! for the owner's page only. It lives in memory, holds no command output and is never stored.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

const KEEP: usize = 40;
const TEXT: usize = 600;

/// Receives each step of a running turn, in the order they happen.
pub type Report = Arc<dyn Fn(Step) + Send + Sync>;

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

#[derive(Default)]
struct Now {
    started: u64,
    ended: Option<u64>,
    /// The messages this turn reads.
    reading: HashSet<String>,
    steps: VecDeque<Step>,
}

#[derive(Default)]
pub struct Live(Mutex<HashMap<String, Now>>);

impl Live {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, Now>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn start(&self, id: &str, reading: HashSet<String>) {
        let text = match reading.len() {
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
            all.insert(
                id.into(),
                Now {
                    started: now,
                    ended: None,
                    reading,
                    steps: VecDeque::from([first]),
                },
            )
        });
    }

    pub fn step(&self, id: &str, mut step: Step) {
        self.with(|all| {
            let Some(now) = all.get_mut(id).filter(|now| now.ended.is_none()) else {
                return;
            };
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
            if let Some(now) = all.get_mut(id) {
                now.ended = Some(crate::time_util::now_epoch_secs());
                for step in now.steps.iter_mut().filter(|s| s.state == "running") {
                    step.state = "done".into();
                }
            }
        });
    }

    /// One line for the list of agents: the agent's own last words, else its last step.
    pub fn headline(&self, id: &str) -> Option<String> {
        self.with(|all| {
            let now = all.get(id).filter(|now| now.ended.is_none())?;
            let said = now.steps.iter().rev().find(|s| s.kind == "says");
            said.or(now.steps.back())
                .map(|s| s.text.chars().take(160).collect())
        })
    }

    pub fn view(&self, id: &str) -> Value {
        self.with(|all| match all.get(id) {
            Some(now) => json!({"started": now.started, "ended": now.ended,
                "reading": now.reading, "steps": now.steps}),
            None => json!({"started": null, "ended": null, "reading": [], "steps": []}),
        })
    }
}

fn short(text: &str) -> String {
    let text = text.trim();
    let mut out: String = text.chars().take(TEXT).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    out
}

/// The command as the agent wrote it, without the shell around it.
fn command(raw: &str) -> String {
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
fn company_tool(arguments: &Value) -> String {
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
        "github_push" => named("Pushes its work to", "repo"),
        "github_open_pr" => named("Opens a pull request in", "repo"),
        "github_merge" => named("Merges a pull request in", "repo"),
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
