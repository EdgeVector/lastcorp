//! Each agent's secretary decides what new mail does to a running turn.
//!
//! Fixed rules come first and need no model: mail from the owner, an alarm or a watch
//! interrupts at once, and so does mail from an agent the agent named. For other
//! mail, one call to the provider's fast model reads the agent's job, the secretary's
//! instructions and the messages, and puts each message in a queue: `interrupt` (now), or
//! `high`, `normal` or `low`, which wait for the turn to end and then arrive in that order.
//! Boss messages with normal or low priority are reviewed; other boss mail interrupts.
//! The caller must interrupt boss mail if the model cannot give a valid decision.
use crate::company::{Agent, Mail};
use crate::time_util::now_rfc3339;
use serde::Serialize;
use serde_json::Value;

pub const INTERRUPT: &str = "interrupt";
pub const VERDICTS: [&str; 4] = [INTERRUPT, "high", "normal", "low"];

#[derive(Clone, Debug, Serialize)]
pub struct Decision {
    pub msg_id: String,
    pub inbox: String,
    pub from: String,
    pub subject: String,
    /// `interrupt`, `high`, `normal` or `low`.
    pub verdict: String,
    pub why: String,
    /// `rule`, `model` or `fallback`.
    pub by: String,
    pub at: String,
}

impl Decision {
    pub fn new(mail: &Mail, verdict: &str, why: &str, by: &str) -> Self {
        Decision {
            msg_id: mail.id.clone(),
            inbox: mail.inbox.clone(),
            from: mail.from.clone(),
            subject: mail.subject.chars().take(120).collect(),
            verdict: verdict.into(),
            why: why.chars().take(200).collect(),
            by: by.into(),
            at: now_rfc3339(),
        }
    }
}

/// Queue order: interrupt first, then high, normal, low.
pub fn rank(verdict: &str) -> u8 {
    match verdict {
        INTERRUPT => 0,
        "high" => 1,
        "low" => 3,
        _ => 2,
    }
}

/// The rule that makes this mail interrupt without asking the model, if any.
pub fn rule(agent: &Agent, mail: &Mail) -> Option<&'static str> {
    if mail.from == crate::company::OWNER {
        Some("from the owner")
    } else if matches!(mail.kind.as_str(), "alarm" | "watch") {
        Some("an alarm or a watch")
    } else if agent.secretary.interrupt_from.contains(&mail.from) {
        Some("a sender the agent named")
    } else if agent.parent.as_deref() == Some(mail.from.as_str())
        && (mail.kind != "message" || !matches!(mail.priority.as_str(), "" | "normal" | "low"))
    {
        Some("boss mail requiring immediate delivery")
    } else {
        None
    }
}

pub fn prompt(agent: &Agent, mail: &[Mail]) -> String {
    let job: String = agent.instructions.chars().take(1500).collect();
    let now: String = agent.summary.chars().take(600).collect();
    let instructions = if agent.secretary.instructions.trim().is_empty() {
        "(none: use your judgement)".to_string()
    } else {
        agent.secretary.instructions.chars().take(2000).collect()
    };
    let mut items = String::new();
    for m in mail {
        let body = &m.body;
        items.push_str(&format!(
            "--- id {} from `{}` ({}, {}, sender priority {}): {}\n{}\n",
            m.id,
            m.from,
            m.kind,
            if agent.parent.as_deref() == Some(m.from.as_str()) {
                "boss"
            } else {
                "other sender"
            },
            if m.priority.is_empty() {
                "normal"
            } else {
                &m.priority
            },
            m.subject,
            body
        ));
    }
    format!(
        "You are the secretary of {name} (`{id}`), an agent in a company of agents. {name} is in the middle of a turn of work. \
Decide, for each new message below, whether it must interrupt {name} now or can wait until the turn ends.\n\n\
An interrupt stops {name}'s current work and restarts its turn with all its mail, so it costs that work. \
Interrupt for a stop order or a real change to the current plan, including from the boss, and for other things that change what {name} should be doing right now: a blocker it is waiting on, a failure it must react to, something time-critical. For boss mail, interrupt if the message is ambiguous or you are uncertain; only clearly routine messages and acknowledgements can wait, regardless of the sender’s priority. \
Everything else waits in a queue: `high` (read first when the turn ends), `normal`, or `low` (routine progress and acknowledgements). \
The sender's priority is a hint from the sender, not an order.\n\n\
# {name}'s job\n{job}\n\n# What {name} last said it was doing\n{now}\n\n# Instructions from {name} to you\n{instructions}\n\n# New messages\n{items}\n\
Do not run any command or tool. Reply with one JSON object and nothing else:\n\
{{\"decisions\": [{{\"id\": \"<message id>\", \"verdict\": \"interrupt|high|normal|low\", \"why\": \"<at most 12 words>\"}}]}}",
        name = agent.name,
        id = agent.id,
        now = if now.trim().is_empty() { "(nothing yet)" } else { &now },
    )
}

/// The verdicts in the model's reply, by message id. Invalid or duplicate entries are dropped.
pub fn parse(reply: &str, mail: &[Mail]) -> Vec<(String, String, String)> {
    let start = reply.find('{');
    let end = reply.rfind('}');
    let Some(v) = start
        .zip(end)
        .filter(|(s, e)| s < e)
        .and_then(|(s, e)| serde_json::from_str::<Value>(&reply[s..=e]).ok())
    else {
        return Vec::new();
    };
    let Some(decisions) = v["decisions"].as_array() else {
        return Vec::new();
    };
    decisions
        .iter()
        .filter_map(|d| {
            let id = d["id"].as_str()?;
            let verdict = d["verdict"].as_str()?.trim().to_lowercase();
            let why = d["why"].as_str()?.trim();
            if !mail.iter().any(|m| m.id == id)
                || decisions
                    .iter()
                    .filter(|entry| entry["id"].as_str() == Some(id))
                    .count()
                    != 1
                || !VERDICTS.contains(&verdict.as_str())
                || why.is_empty()
            {
                return None;
            }
            Some((id.to_string(), verdict, why.to_string()))
        })
        .collect()
}
