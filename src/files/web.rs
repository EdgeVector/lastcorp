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
        .route("/api/files", get(index))
        .route("/files/{id}", get(view))
        .route("/files/{id}/download", get(download))
        .with_state(db)
}

/// A member viewing a shared database need not start a second company runtime.
pub async fn serve(db: LastDbClient, port: u16) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("LastCorp files: http://{}/files", listener.local_addr()?);
    axum::serve(listener, router(db)).await
}

async fn index(State(db): State<LastDbClient>) -> Response {
    let result: Result<_> = async {
        let mut files = Vec::new();
        for row in list(&db).await? {
            let doc = metadata(&row)?;
            files.push(json!({"id":doc.id(), "name":doc.name, "agent":doc.agent,
                "size":doc.size, "created":row.record["updated_at"]}));
        }
        Ok(json!({"files":files}))
    }
    .await;
    result.map(crate::web::ok).unwrap_or_else(fail)
}

async fn view(State(db): State<LastDbClient>, Path(id): Path<String>) -> Response {
    response(&db, &id, false).await.unwrap_or_else(fail)
}
async fn download(State(db): State<LastDbClient>, Path(id): Path<String>) -> Response {
    response(&db, &id, true).await.unwrap_or_else(fail)
}

/// A name does not have to say that a file is text: a patch, a script and a file without an
/// extension are text too. A file is binary only if its bytes are not text.
fn media_type(name: &str, data: &[u8]) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ if !data.contains(&0) && std::str::from_utf8(data).is_ok() => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn response(db: &LastDbClient, id: &str, download: bool) -> Result<Response> {
    let (doc, data) = load(db, id).await?;
    let media = media_type(&doc.name, &data);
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
