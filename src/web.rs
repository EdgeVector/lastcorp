//! The owner's page: the company as a tree of agents, each with its mail and notes, and the
//! owner's own inbox. The owner writes to any agent, stops any agent and edits the charter.
mod conversation;
pub(crate) mod sidebar;

use crate::board;
use crate::company::{self, OWNER};
use crate::lastdb::LastDbError;
use crate::project;
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::shifts::Runtime;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;

const UI: &str = include_str!("ui.html");

/// Messages between the owner and an agent that its page shows.
const TALK: usize = 60;

type App = State<Arc<Runtime>>;

/// `port` is the loopback port that the page is served on.
pub fn build_router(rt: Arc<Runtime>, port: u16) -> Router {
    Router::new()
        .route("/", get(|| async { Html(UI) }))
        // The page reads its address: this one opens it on AI Settings.
        .route("/settings", get(|| async { Html(UI) }))
        .route("/api/company", get(sidebar::view))
        .route("/api/company/history", get(sidebar::history))
        .route("/api/models", get(models_view))
        .route("/api/ai/status", get(ai_status))
        .route("/api/settings/ai", get(ai_settings))
        .route("/api/settings/ai/checked", get(ai_settings_checked))
        .route("/api/settings/ai/providers/{id}", patch(update_ai_provider))
        .route("/api/settings/ai/order", post(update_ai_order))
        .route("/api/settings/ai/providers/{id}/first", post(use_ai_first))
        .route(
            "/api/settings/ai/providers/{id}/sign-in",
            get(ai_sign_in).post(start_ai_sign_in),
        )
        .route(
            "/api/settings/reports",
            get(crate::feedback::settings).post(crate::feedback::save_settings),
        )
        .route("/api/agents/{id}", get(agent_view))
        .route("/api/agents/{id}/conversation", get(conversation::view))
        .route("/api/agents/{id}/live", get(live_view))
        .route("/api/agents/{id}/send", post(send))
        .route("/api/agents/{id}/stop", post(stop))
        .route("/api/boards", get(boards))
        .route("/api/boards/{id}", get(board_view))
        .route("/api/projects/{id}/review", post(review_project))
        .route("/api/owner/mail", get(owner_mail))
        .route("/api/owner/mail/read", post(owner_read))
        .route("/api/owner/mail/{id}/read", post(owner_read_one))
        .route("/api/charter", get(charter).post(set_charter))
        .route("/api/culture", get(culture).post(set_culture))
        .route("/api/phone/connect", get(phone_status).post(phone_connect))
        .route("/api/phones", get(phones))
        .route("/api/phones/{side}/remove", post(phone_remove))
        .route(
            "/api/feedback",
            post(crate::feedback::submit).fallback(crate::feedback::method_not_allowed),
        )
        .route(
            "/api/files",
            get(files_index)
                .post(upload_file)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::files::MAX_BYTES + 4096,
                )),
        )
        .route(
            "/api/files/upload",
            post(upload_file).layer(axum::extract::DefaultBodyLimit::max(
                crate::files::MAX_BYTES + 4096,
            )),
        )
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
        let foreground = request.method() == axum::http::Method::GET
            && request
                .headers()
                .get("x-lastcorp-foreground")
                .is_some_and(|v| v == "1");
        let response = next.run(request);
        if foreground {
            crate::lastdb::FOREGROUND.scope((), response).await
        } else {
            response.await
        }
    } else if request.uri().path() == "/api/feedback" {
        if request.method() != axum::http::Method::POST {
            crate::feedback::method_not_allowed().await
        } else {
            crate::feedback::origin_forbidden()
        }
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

#[derive(Deserialize, Default)]
struct UploadQuery {
    #[serde(default)]
    name: Option<String>,
}

async fn files_index(State(rt): App) -> Response {
    crate::files::index_response(&rt.db).await
}

async fn upload_file(
    State(rt): App,
    query: Result<Query<UploadQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.eq_ignore_ascii_case("same-origin") && !s.eq_ignore_ascii_case("none"))
    {
        return fail(company::error(
            403,
            "foreign_request",
            "Upload files only from the owner's page",
        ));
    }
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return fail(company::error(
                413,
                "file_size",
                "Deliverables can be at most 32 MiB",
            ));
        }
        Err(rejection) => {
            return fail(company::error(400, "file_body", rejection.body_text()));
        }
    };
    if bytes.is_empty() {
        return fail(company::error(
            400,
            "file_empty",
            "Choose a non-empty image file",
        ));
    }
    if bytes.len() > crate::files::MAX_BYTES {
        return fail(company::error(
            413,
            "file_size",
            "Deliverables can be at most 32 MiB",
        ));
    }
    let header_name = headers
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let raw_name = query
        .ok()
        .and_then(|Query(q)| q.name)
        .filter(|s| !s.trim().is_empty())
        .or(header_name);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let Some(media) = crate::files::detect_uploaded_image(
        raw_name.as_deref().unwrap_or(""),
        content_type,
        &bytes,
    ) else {
        return fail(company::error(
            415,
            "unsupported_image",
            "Unsupported image format. Upload PNG, JPEG, WebP, GIF, HEIC, HEIF, AVIF, SVG, BMP, or TIFF.",
        ));
    };
    let clean_name = crate::files::sanitize_image_filename(raw_name.as_deref(), media);
    match crate::files::save(&rt.db, OWNER, &clean_name, &bytes).await {
        Ok(doc) => {
            rt.chat.note_files();
            let id = doc.id();
            ok(json!({
                "id": id,
                "name": doc.name,
                "size": doc.size,
                "media_type": media,
                "url": format!("/files/{id}"),
                "markdown": doc.image_markdown(),
                "link": doc.link(),
            }))
        }
        Err(e) => fail(e),
    }
}

/// Model identities selected for provider calls that are active right now. This is deliberately
/// memory-only: configured defaults and completed route logs are not current identities.
async fn models_view(State(rt): App) -> Response {
    ok(rt.router.models_view())
}

/// The provider lights. A due check of the sign-ins runs behind the answer; the page asks again.
async fn ai_status(State(rt): App) -> Response {
    if rt.router.lights_check_due() {
        let rt = rt.clone();
        tokio::spawn(async move {
            // The list of Codex's models is then ready when AI Settings opens.
            let (checked, _, _) = tokio::join!(
                rt.router.refresh_zero_token_auth(),
                crate::router::codex_catalog(),
                rt.router.refresh_host_health(),
            );
            if let Err(error) = checked {
                eprintln!(
                    "lastcorp: router: the sign-in check failed: {}",
                    error.message
                );
            }
        });
    } else if rt.router.host_recheck_due() {
        let rt = rt.clone();
        tokio::spawn(async move {
            rt.router.refresh_host_health().await;
        });
    }
    rt.router.lights().await.map(ok).unwrap_or_else(fail)
}

async fn ai_settings(State(rt): App) -> Response {
    rt.router.settings_view().await.map(ok).unwrap_or_else(fail)
}

/// The same answer after each program was asked for its sign-in, which can take seconds.
async fn ai_settings_checked(State(rt): App) -> Response {
    rt.router
        .settings_checked()
        .await
        .map(ok)
        .unwrap_or_else(fail)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelChanges {
    #[serde(default)]
    fast: Option<String>,
    #[serde(default)]
    normal: Option<String>,
    #[serde(default)]
    hard: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderSettingsBody {
    revision: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    models: Option<ModelChanges>,
}

async fn update_ai_provider(
    State(rt): App,
    Path(id): Path<String>,
    Json(body): Json<ProviderSettingsBody>,
) -> Response {
    let mut models = Vec::new();
    if let Some(changes) = &body.models {
        if let Some(value) = &changes.fast {
            models.push(("fast", value.as_str()));
        }
        if let Some(value) = &changes.normal {
            models.push(("normal", value.as_str()));
        }
        if let Some(value) = &changes.hard {
            models.push(("hard", value.as_str()));
        }
    }
    rt.router
        .update_provider_settings(&id, &body.revision, body.enabled, &models)
        .await
        .map(ok)
        .unwrap_or_else(fail)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderOrderEntry {
    provider_id: String,
    revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderOrderBody {
    providers: Vec<ProviderOrderEntry>,
}

async fn update_ai_order(State(rt): App, Json(body): Json<ProviderOrderBody>) -> Response {
    let requested: Vec<_> = body
        .providers
        .iter()
        .map(|provider| (provider.provider_id.as_str(), provider.revision.as_str()))
        .collect();
    rt.router
        .update_provider_order(&requested)
        .await
        .map(ok)
        .unwrap_or_else(fail)
}

async fn use_ai_first(State(rt): App, Path(id): Path<String>) -> Response {
    rt.router.use_first(&id).await.map(ok).unwrap_or_else(fail)
}

async fn ai_sign_in(State(rt): App, Path(id): Path<String>) -> Response {
    let answer = rt.router.sign_in("check", &id).await;
    answer.map(ok).unwrap_or_else(fail)
}

async fn start_ai_sign_in(State(rt): App, Path(id): Path<String>) -> Response {
    let answer = rt.router.sign_in("start", &id).await;
    answer.map(ok).unwrap_or_else(fail)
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
        let talk = match rt.chat.backfill(&rt, &id).await {
            Ok(()) => rt.chat.talk(&id, &mail, &owner_mail, TALK).await,
            Err(e) => Err(e),
        };
        mail.truncate(50);
        let mut v = agent.view();
        v["in_turn"] = json!(rt.active().await.contains(&id));
        v["waiting"] = json!(rt.waiting().await.contains(&id));
        v["held"] = json!(rt.held().await.get(&id).copied().unwrap_or(0));
        v["secretary_log"] = json!(rt.decisions(&id).await);
        let mut view = json!({"agent": v, "notes": notes, "mail": mail});
        if agent.is_employee() {
            // For the name of the Board tab above the conversation. The conversation does not
            // depend on it: the board itself says why they cannot be read.
            if let Ok(open) = board::open_cards(&rt.db, &id).await {
                let mut driven = 0;
                let waiting = open.iter().filter(|c| c.state == board::WAITING).count();
                let mut waits = open.iter().filter(|c| c.waiting_on == OWNER).count();
                if let Ok(projects) = project::one(&rt.db, &id, 0).await {
                    driven = projects.len();
                    waits += projects.iter().filter(|p| p.reviewer == OWNER).count();
                }
                view["board"] =
                    json!({"open": open.len(), "waiting": waiting, "projects": driven, "waits_for_owner": waits});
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
    #[serde(default)]
    op_id: Option<String>,
}

#[derive(Deserialize)]
struct OwnerSendReceipt {
    to: String,
    digest: String,
    msg_id: String,
}

fn normalize_send_op_id(op_id: Option<&str>) -> Result<Option<&str>, LastDbError> {
    let Some(op_id) = op_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let valid = (1..=64).contains(&op_id.len())
        && op_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(company::error(
            400,
            "op_id_invalid",
            "Operation id must be 1-64 ASCII letters, digits, hyphens or underscores",
        ));
    }
    Ok(Some(op_id))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn owner_send_digest(id: &str, subject: &str, body: &str) -> String {
    let mut hash = Sha256::new();
    for part in [id, subject, body] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hex_lower(&hash.finalize())
}

fn verify_send_receipt(
    row: &crate::lastdb::StoredRecord,
    id: &str,
    digest: &str,
) -> Result<String, LastDbError> {
    let raw = row.record["body_markdown"].as_str().unwrap_or("");
    if let Ok(saved) = serde_json::from_str::<OwnerSendReceipt>(raw) {
        if saved.to == id && saved.digest == digest && !saved.msg_id.is_empty() {
            return Ok(saved.msg_id);
        }
    }
    Err(company::error(
        409,
        "op_id_conflict",
        "This send operation belongs to a different message",
    ))
}

async fn send(State(rt): App, Path(id): Path<String>, Json(body): Json<SendBody>) -> Response {
    let result = owner_send(&rt, &id, &body.subject, &body.body, body.op_id.as_deref()).await;
    result.map(|m| ok(json!({"sent": m}))).unwrap_or_else(fail)
}

/// The owner writes to an agent. A message to an agent that left brings it back to work.
/// When `op_id` is given, an `AgentDoc` receipt under `owner_send/<op_id>` is created in the
/// same write batch as the `CommMessage`, so retries reconcile without duplicating mail.
pub async fn owner_send(
    rt: &Runtime,
    id: &str,
    subject: &str,
    body: &str,
    op_id: Option<&str>,
) -> Result<String, LastDbError> {
    if body.trim().is_empty() || body.len() > company::OWNER_MAIL_BYTES {
        return Err(company::error(400, "body_invalid", "Write 1-60000 bytes"));
    }
    let op_id = normalize_send_op_id(op_id)?;
    let (agent, _) = company::read_agent(&rt.db, id)
        .await?
        .ok_or_else(|| company::error(404, "agent_not_found", format!("No agent {id}")))?;
    let subject = if subject.trim().is_empty() {
        body.chars().take(80).collect()
    } else {
        subject.to_string()
    };
    let Some(op_id) = op_id else {
        if agent.state == company::LEFT {
            company::update_agent(&rt.db, id, |a| {
                a.state = company::RESTING.into();
                a.result = None;
                Ok(())
            })
            .await?;
        }
        let m = company::send(&rt.db, OWNER, id, "message", &subject, body).await?;
        rt.nudge(Some(id));
        // Before the answer, so that the page's next read of the conversation has the message.
        rt.chat.mirror(rt, id).await;
        return Ok(m);
    };

    let digest = owner_send_digest(id, &subject, body);
    let doc_slug = format!("owner_send/{op_id}");
    if let Some(existing) = rt
        .db
        .read_one(SCHEMA_AGENT_DOC, OWNER, Some(&doc_slug))
        .await?
    {
        let saved_msg_id = verify_send_receipt(&existing, id, &digest)?;
        rt.nudge(Some(id));
        rt.chat.mirror(rt, id).await;
        return Ok(saved_msg_id);
    }

    if agent.state == company::LEFT {
        company::update_agent(&rt.db, id, |a| {
            a.state = company::RESTING.into();
            a.result = None;
            Ok(())
        })
        .await?;
    }
    let (msg_id, mail_write) = company::mail_write(OWNER, id, "message", &subject, body, "")?;
    let receipt_body = serde_json::to_string(&json!({
        "to": id,
        "digest": digest,
        "msg_id": msg_id,
    }))
    .map_err(|_| company::error(500, "receipt_encode", "Cannot encode send receipt"))?;
    let receipt_record = json!({
        "owner_id": OWNER,
        "doc_slug": doc_slug,
        "title": format!("Owner send {op_id}"),
        "doc_kind": "memory",
        "body_markdown": receipt_body,
        "updated_by_agent": OWNER,
        "updated_at": crate::time_util::now_rfc3339(),
    });
    let receipt_write = crate::lastdb::mutation::create(
        SCHEMA_AGENT_DOC,
        crate::lastdb::mutation::key_range(OWNER, &doc_slug),
        crate::lastdb::mutation::object(receipt_record)?,
    );
    match rt.db.write_list(vec![receipt_write, mail_write]).await {
        Ok(_) => {
            rt.nudge(Some(id));
            // Before the answer, so that the page's next read of the conversation has the message.
            rt.chat.mirror(rt, id).await;
            Ok(msg_id)
        }
        Err(e) if e.is_conflict() => {
            let Some(existing) = rt
                .db
                .read_one(SCHEMA_AGENT_DOC, OWNER, Some(&doc_slug))
                .await?
            else {
                return Err(e);
            };
            let saved_msg_id = verify_send_receipt(&existing, id, &digest)?;
            rt.nudge(Some(id));
            rt.chat.mirror(rt, id).await;
            Ok(saved_msg_id)
        }
        Err(e) => Err(e),
    }
}

async fn stop(State(rt): App, Path(id): Path<String>) -> Response {
    rt.stop(&id, OWNER).await.map(ok).unwrap_or_else(fail)
}

/// Every open card and project of the company, the newest finished projects, and what waits for
/// the owner.
async fn boards(State(rt): App) -> Response {
    let result = async {
        let agents = rt.roster_snapshot().await?;
        let projects = project::all(&rt.db).await?;
        let done = board::finished_of(&rt.db, &projects).await?;
        let cards = board::all(&rt.db, 0).await?;
        let owner_cards = board::waiting_for(&rt.db, OWNER).await?;
        let mut for_waits = cards.clone();
        for_waits.extend(owner_cards.iter().cloned());
        let (awaited_cards, awaited_projects) = board::awaited(&rt.db, &for_waits)
            .await
            .map_err(dependency_read_error)?;
        let views = |cards: Vec<board::Card>| -> Vec<Value> {
            cards
                .iter()
                .map(|c| board::view_with_wait(c, &agents, &awaited_cards, &awaited_projects))
                .collect()
        };
        let reply = json!({
            "cards": views(cards),
            "awaited": {"cards": awaited_cards, "projects": awaited_projects},
            "waiting_for_owner": views(owner_cards),
            "projects": project::views_with_progress(&projects, &done),
            "owner_reviews": project::views_with_progress(&project::to_review(&rt.db, OWNER).await?, &done),
        });
        Ok::<_, LastDbError>(reply)
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

/// One employee's cards and projects.
async fn board_view(State(rt): App, Path(id): Path<String>) -> Response {
    let result = async {
        let (agents, mut cards, projects) = tokio::try_join!(
            rt.roster_snapshot(),
            board::one(&rt.db, &id, board::DONE_SHOWN),
            project::one(&rt.db, &id, project::DONE_SHOWN),
        )?;
        let done = board::finished_of(&rt.db, &projects).await?;
        let newest: HashSet<String> = cards.iter().map(|c| c.card_id.clone()).collect();
        cards.extend(
            done.iter()
                .filter(|c| !newest.contains(&c.card_id))
                .cloned(),
        );
        let (awaited_cards, awaited_projects) = board::awaited(&rt.db, &cards)
            .await
            .map_err(dependency_read_error)?;
        let cards: Vec<Value> = cards
            .iter()
            .map(|c| board::view_with_wait(c, &agents, &awaited_cards, &awaited_projects))
            .collect();
        let reply = json!({
            "cards": cards,
            "awaited": {"cards": awaited_cards, "projects": awaited_projects},
            "projects": project::views_with_progress(&projects, &done),
        });
        Ok::<_, LastDbError>(reply)
    }
    .await;
    result.map(ok).unwrap_or_else(fail)
}

// Older board clients classify waits themselves and ignore dependency metadata. Fail the
// read rather than letting an incomplete dependency list look like a definitive hold.
fn dependency_read_error(e: LastDbError) -> LastDbError {
    company::error(
        503,
        "board_dependencies_unavailable",
        format!(
            "Waiting dependencies could not be read. Try again. ({})",
            e.message
        ),
    )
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
        rt.sidebar.invalidate_boards();
        rt.nudge(Some(&decided.driver));
        // The decision is also a message in the owner's conversation with the driver.
        rt.chat.mirror(&rt, &decided.driver).await;
        Ok::<_, LastDbError>(json!({"project": decided}))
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
        .map(|changed| {
            rt.sidebar.invalidate_mail();
            ok(json!({"read": usize::from(changed)}))
        })
        .unwrap_or_else(fail)
}

async fn owner_read(State(rt): App) -> Response {
    let result = async {
        let unread = company::unread_mail(&rt.db, OWNER, usize::MAX).await?;
        // One write list holds a bounded number of writes.
        for batch in unread.chunks(500) {
            company::mark_read(&rt.db, batch).await?;
            rt.sidebar.invalidate_mail();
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

async fn culture(State(rt): App) -> Response {
    crate::culture::read(&rt.db)
        .await
        .map(|c| ok(crate::culture::view(&c)))
        .unwrap_or_else(fail)
}

/// A ready-made culture by its id, or the owner's own words.
#[derive(Deserialize)]
struct CultureBody {
    preset: Option<String>,
    text: Option<String>,
}

async fn set_culture(State(rt): App, Json(body): Json<CultureBody>) -> Response {
    let saved = match (body.preset, body.text) {
        (Some(id), None) => crate::culture::choose(&rt.db, &id).await,
        (None, Some(text)) => crate::culture::set_text(&rt.db, &text).await,
        _ => Err(company::error(
            400,
            "culture_invalid",
            "Choose a culture or write your own",
        )),
    };
    match saved {
        Ok(()) => culture(State(rt)).await,
        Err(e) => fail(e),
    }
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
