//! The window and native menu both read this snapshot. Neither needs to load
//! historical agents, closed projects, or the text of messages at every poll.
use super::{fail, ok, App};
use crate::company::{self, Agent, LEFT, OWNER};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::{board, project};
use axum::extract::State;
use axum::response::Response;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

#[derive(Default, Serialize)]
struct Board {
    open: usize,
    waiting: usize,
    waits_for_owner: usize,
}

#[derive(Default)]
struct Inbox {
    total: usize,
    by_sender: HashMap<String, usize>,
}

// On a change, replace the cell instead of waiting for an in-flight read.
// Its old result cannot overwrite a newer snapshot. Failed reads remain retryable.
#[derive(Default)]
struct Cached<T>(Mutex<Arc<OnceCell<T>>>);

impl<T> Cached<T> {
    fn snapshot(&self) -> Arc<OnceCell<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn invalidate(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Arc::default();
    }
}

#[derive(Default)]
pub(crate) struct Badges {
    mail: Cached<Inbox>,
    boards: Cached<HashMap<String, Board>>,
}

impl Badges {
    pub fn invalidate_boards(&self) {
        self.boards.invalidate();
    }

    pub fn invalidate_mail(&self) {
        self.mail.invalidate();
    }
}

async fn unread(db: &LastDbClient) -> Result<Inbox, LastDbError> {
    let messages = company::unread_mail(db, OWNER, usize::MAX).await?;
    let mut by_sender = HashMap::new();
    let total = messages.len();
    for m in messages {
        *by_sender.entry(m.from).or_default() += 1;
    }
    Ok(Inbox { total, by_sender })
}

async fn counts(db: &LastDbClient) -> Result<HashMap<String, Board>, LastDbError> {
    let (cards, projects) = tokio::try_join!(board::all(db, 0), project::open(db))?;
    let mut counts = HashMap::<String, Board>::new();
    for c in cards {
        let b = counts.entry(c.board).or_default();
        b.open += 1;
        b.waiting += usize::from(c.state == board::WAITING);
        b.waits_for_owner += usize::from(c.waiting_on == OWNER);
    }
    for p in projects {
        if p.reviewer == OWNER {
            counts.entry(p.driver).or_default().waits_for_owner += 1;
        }
    }
    Ok(counts)
}

fn row(a: &Agent) -> Value {
    let mut v = json!({
        "id": a.id, "name": a.name, "short_name": a.short_name,
        "parent": a.parent, "state": a.state, "employee": a.is_employee(),
        "on_break": a.on_break, "card": a.card, "created_at": a.created_at,
        "updated_at": a.updated_at, "headline": a.headline,
    });
    if a.headline.is_empty() {
        v["summary"] = json!(a
            .summary
            .lines()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default()
            .chars()
            .take(240)
            .collect::<String>());
    }
    v
}

#[derive(serde::Deserialize, Default)]
pub(super) struct HistoryQuery {
    limit: Option<usize>,
}

pub(super) async fn history(
    State(rt): App,
    axum::extract::Query(params): axum::extract::Query<HistoryQuery>,
) -> Response {
    let limit = params.limit.unwrap_or(200).clamp(1, 500);
    match rt.roster_snapshot().await {
        Ok(agents) => {
            let mut total_left = 0usize;
            let mut include = vec![false; agents.len()];
            let mut left_worker_indices = Vec::new();
            for (idx, a) in agents.iter().enumerate() {
                if a.state != LEFT {
                    continue;
                }
                total_left += 1;
                if a.is_employee() {
                    include[idx] = true;
                } else {
                    left_worker_indices.push(idx);
                }
            }
            left_worker_indices.sort_by(|&i, &j| {
                let a = &agents[i];
                let b = &agents[j];
                (&b.updated_at, &b.created_at, &b.id).cmp(&(&a.updated_at, &a.created_at, &a.id))
            });
            left_worker_indices.truncate(limit);
            for idx in left_worker_indices {
                include[idx] = true;
            }
            let out: Vec<Value> = agents
                .iter()
                .enumerate()
                .filter(|&(idx, _)| include[idx])
                .map(|(_, a)| row(a))
                .collect();
            ok(json!({
                "agents": out,
                "total_left": total_left,
                "truncated": total_left > out.len(),
            }))
        }
        Err(e) => fail(e),
    }
}

pub(super) async fn view(State(rt): App) -> Response {
    let mail = rt.sidebar.mail.snapshot();
    let boards = rt.sidebar.boards.snapshot();
    let (roster, inbox, boards, active, held, waiting, failures) = tokio::join!(
        rt.active_roster(),
        mail.get_or_try_init(|| unread(&rt.db)),
        boards.get_or_try_init(|| counts(&rt.db)),
        rt.active(),
        rt.held(),
        rt.waiting(),
        rt.failures(),
    );
    let (agents, left) = match roster {
        Ok(data) => data,
        Err(e) => return fail(e),
    };
    let inbox = match inbox {
        Ok(data) => data,
        Err(e) => return fail(e),
    };
    let empty = Board::default();
    let list: Vec<Value> = agents
        .iter()
        .map(|a| {
            let mut v = row(a);
            v["in_turn"] = json!(active.contains(&a.id));
            v["waiting"] = json!(waiting.contains(&a.id));
            v["held"] = json!(held.get(&a.id).copied().unwrap_or(0));
            v["doing"] = json!(rt.live.headline(&a.id));
            v["failure"] = json!(failures.get(&a.id));
            v["unread"] = json!(inbox.by_sender.get(&a.id).copied().unwrap_or(0));
            if a.is_employee() {
                if let Ok(counts) = &boards {
                    v["board"] = json!(counts.get(&a.id).unwrap_or(&empty));
                }
            }
            v
        })
        .collect();
    ok(json!({"agents": list, "left": left, "owner_unread": inbox.total}))
}
