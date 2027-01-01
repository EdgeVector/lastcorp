use super::{list, load, metadata, LastDbClient, Result};
use crate::web::fail;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::json;

pub fn router(db: LastDbClient) -> Router {
    Router::new()
        .route("/files", get(|| async { Html(include_str!("index.html")) }))
        .route("/files/{id}", get(view))
        .route("/files/{id}/download", get(download))
        .with_state(db)
}

/// A member viewing a shared database need not start a second company runtime.
pub async fn serve(db: LastDbClient, port: u16) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("LastCorp files: http://{}/files", listener.local_addr()?);
    let app = Router::new()
        .route("/api/files", get(index))
        .with_state(db.clone())
        .merge(router(db));
    axum::serve(listener, app).await
}

pub(crate) async fn index_response(db: &LastDbClient) -> Response {
    let result: Result<_> = async {
        let mut files = Vec::new();
        for row in list(db).await? {
            let doc = metadata(&row)?;
            files.push(json!({"id":doc.id(), "name":doc.name, "agent":doc.agent,
                "size":doc.size, "created":row.record["updated_at"]}));
        }
        Ok(json!({"files":files}))
    }
    .await;
    result.map(crate::web::ok).unwrap_or_else(fail)
}

async fn index(State(db): State<LastDbClient>) -> Response {
    index_response(&db).await
}

async fn view(State(db): State<LastDbClient>, Path(id): Path<String>) -> Response {
    response(&db, &id, false).await.unwrap_or_else(fail)
}
async fn download(State(db): State<LastDbClient>, Path(id): Path<String>) -> Response {
    response(&db, &id, true).await.unwrap_or_else(fail)
}

async fn response(db: &LastDbClient, id: &str, download: bool) -> Result<Response> {
    let (doc, data) = load(db, id).await?;
    let media = super::media_type(&doc.name, &data);
    let mode = if download || media == "application/octet-stream" {
        "attachment"
    } else {
        "inline"
    };
    let mut encoded = String::new();
    for byte in doc.name.bytes() {
        if byte.is_ascii_alphanumeric() || b"._-".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    let disposition = HeaderValue::from_str(&format!("{mode}; filename*=UTF-8''{encoded}"))
        .map_err(|_| super::invalid())?;
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(media)),
            (header::CONTENT_DISPOSITION, disposition),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
            ),
            (
                header::HeaderName::from_static("cross-origin-resource-policy"),
                HeaderValue::from_static("same-origin"),
            ),
        ],
        data,
    )
        .into_response())
}
