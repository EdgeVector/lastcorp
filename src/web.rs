//! The owner's page: the company as a tree of agents, each with its mail and notes, and the
//! owner's own inbox. The owner writes to any agent, stops any agent and edits the charter.
use crate::board;
use crate::company::{self, OWNER};
use crate::lastdb::LastDbError;
use crate::project;
use crate::shifts::Runtime;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

const UI: &str = include_str!("ui.html");

/// Messages between the owner and an agent that its page shows.
const TALK: usize = 60;

type App = State<Arc<Runtime>>;

/// `port` is the loopback port that the page is served on.
pub fn build_router(rt: Arc<Runtime>, port: u16) -> Router {
    Router::new()
        .route("/", get(|| async { Html(UI) }))
        .route("/api/company", get(company_view))
        .route("/api/models", get(models_view))
        .route("/api/agents/{id}", get(agent_view))
        .route("/api/agents/{id}/live", get(live_view))
        .route("/api/agents/{id}/send", post(send))
        .route("/api/agents/{id}/stop", post(stop))
        .route("/api/boards", get(boards))
        .route("/api/boards/{id}", get(board_view).post(add_card))
        .route("/api/projects", post(add_project))
        .route("/api/projects/{id}/review", post(review_project))
        .route("/api/owner/mail", get(owner_mail))
        .route("/api/owner/mail/read", post(owner_read))
        .route("/api/owner/mail/{id}/read", post(owner_read_one))
        .route("/api/charter", get(charter).post(set_charter))
        .route("/api/phone/connect", get(phone_status).post(phone_connect))
        .route("/api/phones", get(phones))
        .route("/api/phones/{side}/remove", post(phone_remove))
        .with_state(rt.clone())
        .merge(crate::files::router(rt.db.clone()))
        // Last, so that it covers every route above.
        .layer(middleware::from_fn_with_state(port, own_page_only))
}

/// The page has no login: whoever reaches it acts as the owner. A browser lets any web page
/// send requests to a loopback address, so take only a request that names this server as its
/// host (not a domain that resolves to it) and does not come from another page's origin.
///
/// No answer may be shown in a frame of another page, where a click of the owner could be
/// led onto it.
async fn own_page_only(State(port): State<u16>, request: Request, next: Next) -> Response {
    let mut response = if from_own_page(request.headers(), port) {
        next.run(request).await
    } else {
        fail(company::error(
            403,
            "foreign_request",
            format!("Open the owner's page at http://127.0.0.1:{port}/"),
        ))
    };
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // A route with a policy of its own keeps it.
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static("frame-ancestors 'none'"));
    response
}

fn from_own_page(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let named = ["127.0.0.1", "localhost"].iter().any(|name| {
        // A browser leaves the default port out.
        host.eq_ignore_ascii_case(&format!("{name}:{port}"))
            || (port == 80 && host.eq_ignore_ascii_case(name))
    });
    // A request without an Origin is not a cross-origin write: a navigation, a same-origin
    // read, or a program on this machine.
    named
        && headers.get(header::ORIGIN).is_none_or(|origin| {
            origin
                .to_str()
                .is_ok_and(|origin| origin.eq_ignore_ascii_case(&format!("http://{host}")))
        })
}

pub(crate) fn fail(e: LastDbError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error": e.message, "code": e.code})),
    )
        .into_response()
}

pub(crate) fn ok(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
}

async fn company_view(State(rt): App) -> Response {
    let result = async {
        let agents = company::list_agents(&rt.db).await?;
        let active = rt.active().await;
        let held = rt.held().await;
        let waiting = rt.waiting().await;
        let failures = rt.failures().await;
        let unread = company::unread_mail(&rt.db, OWNER, usize::MAX).await?;
        let owner_unread = unread.len();
        // The unread mail of each sender, for the mark on its row.
        let mut unread_from: std::collections::HashMap<&str, usize> = Default::default();
        for mail in &unread {
            *unread_from.entry(mail.from.as_str()).or_default() += 1;
        }
        let list: Vec<Value> = agents
            .iter()
            .map(|a| {
                let mut v = a.view();
                v["in_turn"] = json!(active.contains(&a.id));
                v["waiting"] = json!(waiting.contains(&a.id));
                v["held"] = json!(held.get(&a.id).copied().unwrap_or(0));
                v["doing"] = json!(rt.live.headline(&a.id));
                v["failure"] = json!(failures.get(&a.id));
                v["unread"] = json!(unread_from.get(a.id.as_str()).copied().unwrap_or(0));
                v
            })
            .collect();
        // No provider state here: reading it runs every program's sign-in check, and this
        // answer is asked for every few seconds. `lastcorp router status` gives it.
        Ok::<_, LastDbError>(json!({"agents": list, "owner_unread": owner_unread}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

/// Model identities selected for provider calls that are active right now. This is deliberately
/// memory-only: configured defaults and completed route logs are not current identities.
async fn models_view(State(rt): App) -> Response {
    ok(rt.router.models_view())
}

async fn agent_view(State(rt): App, Path(id): Path<String>) -> Response {
    let result = async {
        let (agent, _) = company::read_agent(&rt.db, &id)
            .await?
            .ok_or_else(|| company::error(404, "agent_not_found", format!("No agent {id}")))?;
        let notes = company::recent_notes(&rt.db, &id, 50).await?;
        let mut mail = company::recent_mail(&rt.db, &id, 200).await?;
        let owner_mail = company::recent_mail(&rt.db, OWNER, 200).await?;
        // What the owner and this agent wrote to each other, oldest first, from the chat
        // records. The two inboxes only say what is still unread.
        rt.chat.backfill(&rt, &id).await;
        let talk = rt.chat.talk(&id, &mail, &owner_mail, TALK).await;
        mail.truncate(50);
        let mut v = agent.view();
        v["in_turn"] = json!(rt.active().await.contains(&id));
        v["waiting"] = json!(rt.waiting().await.contains(&id));
        v["held"] = json!(rt.held().await.get(&id).copied().unwrap_or(0));
        v["secretary_log"] = json!(rt.decisions(&id).await);
        let mut view = json!({"agent": v, "notes": notes, "mail": mail});
        if agent.is_employee() {
            // For the line above the conversation that opens the board. The conversation does not
            // depend on it: the page of the boards says why they cannot be read.
            if let Ok(open) = board::open_cards(&rt.db, &id).await {
                let mut driven = 0;
                let mut waits = open.iter().filter(|c| c.waiting_on == OWNER).count();
                if let Ok(projects) = project::one(&rt.db, &id, 0).await {
                    driven = projects.len();
                    waits += projects.iter().filter(|p| p.reviewer == OWNER).count();
                }
                view["board"] =
                    json!({"open": open.len(), "projects": driven, "waits_for_owner": waits});
            }
        }
        // The rest of the page does not depend on the chat database.
        match talk {
            Ok(talk) => view["talk"] = json!(talk),
            Err(e) => view["talk_error"] = json!(format!("{}: {}", e.code, e.message)),
        }
        Ok::<_, LastDbError>(view)
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

/// What an agent does right now. The page asks every second, so this reads memory only.
async fn live_view(State(rt): App, Path(id): Path<String>) -> Response {
    let mut v = rt.live.view(&id);
    v["now"] = json!(crate::time_util::now_epoch_secs());
    v["in_turn"] = json!(rt.active().await.contains(&id));
    v["waiting"] = json!(rt.waiting().await.contains(&id));
    v["failure"] = json!(rt.failures().await.get(&id));
    ok(v)
}

#[derive(Deserialize)]
struct SendBody {
    #[serde(default)]
    subject: String,
    body: String,
}

async fn send(State(rt): App, Path(id): Path<String>, Json(body): Json<SendBody>) -> Response {
    let result = owner_send(&rt, &id, &body.subject, &body.body).await;
    result.map(|m| ok(json!({"sent": m}))).unwrap_or_else(fail)
}

/// The owner writes to an agent. A message to an agent that left brings it back to work.
pub async fn owner_send(
    rt: &Runtime,
    id: &str,
    subject: &str,
    body: &str,
) -> Result<String, LastDbError> {
    if body.trim().is_empty() || body.len() > company::OWNER_MAIL_BYTES {
        return Err(company::error(400, "body_invalid", "Write 1-60000 bytes"));
    }
    let (agent, _) = company::read_agent(&rt.db, id)
        .await?
        .ok_or_else(|| company::error(404, "agent_not_found", format!("No agent {id}")))?;
    if agent.state == company::LEFT {
        company::update_agent(&rt.db, id, |a| {
            a.state = company::RESTING.into();
            a.result = None;
            Ok(())
        })
        .await?;
    }
    let subject = if subject.trim().is_empty() {
        body.chars().take(80).collect()
    } else {
        subject.to_string()
    };
    let m = company::send(&rt.db, OWNER, id, "message", &subject, body).await?;
    rt.nudge(Some(id));
    // Before the answer, so that the page's next read of the conversation has the message.
    rt.chat.mirror(rt, id).await;
    Ok(m)
}

async fn stop(State(rt): App, Path(id): Path<String>) -> Response {
    rt.stop(&id, OWNER).await.map(ok).unwrap_or_else(fail)
}

/// Every open card and project of the company, the newest finished ones, and what waits for the
/// owner.
async fn boards(State(rt): App) -> Response {
    let result = async {
        let agents = company::list_agents(&rt.db).await?;
        let views = |cards: Vec<board::Card>| -> Vec<Value> {
            cards.iter().map(|c| board::view(c, &agents)).collect()
        };
        Ok::<_, LastDbError>(json!({
            "cards": views(board::all(&rt.db, board::DONE_ALL).await?),
            "waiting_for_owner": views(board::waiting_for(&rt.db, OWNER).await?),
            "projects": project::views(&project::all(&rt.db).await?),
            "owner_reviews": project::views(&project::to_review(&rt.db, OWNER).await?),
        }))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

/// One employee's cards and projects.
async fn board_view(State(rt): App, Path(id): Path<String>) -> Response {
    let result = async {
        let agents = company::list_agents(&rt.db).await?;
        let cards = board::one(&rt.db, &id, board::DONE_SHOWN).await?;
        let cards: Vec<Value> = cards.iter().map(|c| board::view(c, &agents)).collect();
        let projects = project::one(&rt.db, &id, project::DONE_SHOWN).await?;
        Ok::<_, LastDbError>(json!({"cards": cards, "projects": project::views(&projects)}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct NewProject {
    driver: String,
    title: String,
    done_when: String,
}

/// The owner starts a project for an employee whose supervisor they are.
async fn add_project(State(rt): App, Json(new): Json<NewProject>) -> Response {
    let result = async {
        let p = project::checked(&new.driver, OWNER, &new.title, new.done_when.trim(), "")?;
        let p = project::add(&rt.db, OWNER, p).await?;
        rt.nudge(Some(&p.driver));
        rt.chat.mirror(&rt, &p.driver).await;
        Ok::<_, LastDbError>(json!({"project": p}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct Review {
    decision: String,
    why: String,
}

/// The owner decides on a project.
async fn review_project(
    State(rt): App,
    Path(id): Path<String>,
    Json(said): Json<Review>,
) -> Response {
    let result = async {
        let decision = project::Decision::parse(&said.decision)?;
        let why = project::reason(&said.why)?;
        let decided = project::review(&rt.db, OWNER, &id, decision, why).await?;
        rt.nudge(Some(&decided.driver));
        // The decision is also a message in the owner's conversation with the driver.
        rt.chat.mirror(&rt, &decided.driver).await;
        Ok::<_, LastDbError>(json!({"project": decided}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct NewCard {
    title: String,
}

/// The owner asks an employee for work, from its board.
async fn add_card(State(rt): App, Path(id): Path<String>, Json(new): Json<NewCard>) -> Response {
    let result = async {
        let card = board::Card::new(&id, &board::title(&new.title)?);
        let card = board::ask(&rt.db, OWNER, card).await?;
        rt.nudge(Some(&id));
        // The request is also a message in the owner's conversation with that employee.
        rt.chat.mirror(&rt, &id).await;
        Ok::<_, LastDbError>(json!({"card": card}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<usize>,
}

#[derive(Serialize)]
struct OwnerMail<'a> {
    #[serde(flatten)]
    mail: &'a company::Mail,
    range: &'a str,
}

fn with_range(mail: &company::Mail) -> OwnerMail<'_> {
    OwnerMail {
        mail,
        range: &mail.range,
    }
}

async fn owner_mail(State(rt): App, Query(q): Query<Limit>) -> Response {
    company::recent_mail(&rt.db, OWNER, q.limit.unwrap_or(50).clamp(1, 200))
        .await
        .map(|mail| {
            let messages: Vec<_> = mail.iter().map(with_range).collect();
            ok(json!({"mail": messages}))
        })
        .unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct MailKey {
    range: String,
}

async fn owner_read_one(
    State(rt): App,
    Path(id): Path<String>,
    Json(key): Json<MailKey>,
) -> Response {
    company::mark_owner_mail_read(&rt.db, &key.range, &id)
        .await
        .map(|changed| ok(json!({"read": usize::from(changed)})))
        .unwrap_or_else(fail)
}

async fn owner_read(State(rt): App) -> Response {
    let result = async {
        let unread = company::unread_mail(&rt.db, OWNER, usize::MAX).await?;
        // One write list holds a bounded number of writes.
        for batch in unread.chunks(500) {
            company::mark_read(&rt.db, batch).await?;
        }
        Ok::<_, LastDbError>(json!({"read": unread.len()}))
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

async fn charter(State(rt): App) -> Response {
    company::read_charter(&rt.db)
        .await
        .map(|c| ok(json!({"charter": c.map(|(t, _)| t).unwrap_or_else(|| company::DEFAULT_CHARTER.into())})))
        .unwrap_or_else(fail)
}

#[derive(Deserialize)]
struct CharterBody {
    text: String,
}

async fn set_charter(State(rt): App, Json(body): Json<CharterBody>) -> Response {
    if body.text.trim().is_empty() || body.text.len() > 60_000 {
        return fail(company::error(
            400,
            "charter_invalid",
            "Write 1-60000 bytes",
        ));
    }
    company::set_charter(&rt.db, &body.text)
        .await
        .map(|_| ok(json!({"saved": true})))
        .unwrap_or_else(fail)
}

/// A new code that connects a phone. The answer holds the code, which is a secret: it goes
/// to the owner's page once and is in no log.
async fn phone_connect(State(rt): App) -> Response {
    // In a task of its own: a page that goes away in the middle must not leave a node key
    // that may write and that nothing ends.
    let phones = rt.phones.clone();
    let started = tokio::spawn(async move { phones.start().await })
        .await
        .unwrap_or_else(|_| Err(company::error(500, "phone_connect", "No code was made.")));
    started
        .map(|shown| {
            ok(json!({"code": shown.code.as_str(), "qr_svg": shown.qr_svg,
                "side": shown.side, "expires_at": shown.expires_at_ms / 1000,
                "seconds_left": shown.expires_at_ms.saturating_sub(crate::time_util::now_epoch_ms()).div_ceil(1000)}))
        })
        .unwrap_or_else(fail)
}

/// Where the connection of a phone is. The page asks every 2 seconds.
async fn phone_status(State(rt): App) -> Response {
    ok(rt.phones.status().await)
}

async fn phones(State(rt): App) -> Response {
    rt.phones
        .list()
        .await
        .map(|phones| ok(json!({"phones": phones})))
        .unwrap_or_else(fail)
}

async fn phone_remove(State(rt): App, Path(side): Path<String>) -> Response {
    rt.phones
        .remove(&side)
        .await
        .map(|()| ok(json!({"removed": 1})))
        .unwrap_or_else(fail)
}
