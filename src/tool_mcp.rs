//! A stdio MCP adapter for the existing scoped coordinator transport.
//! This process has no database client, policy state, or retry loop. The native
//! coordinator authenticates each request and retains its actual outcome.

use crate::agent_tools::ToolRequest;
use serde_json::{json, Value};
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const MAX_INPUT_BYTES: usize = 48 * 1024 + 4 * 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const TOOL_NAME: &str = "manage";
const PROTOCOL_VERSION: &str = "2025-06-18";

fn protocol_error(id: Value, code: i64, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn tool_error(id: Value, message: &'static str) -> Value {
    response(
        id,
        json!({"content":[{"type":"text","text":message}],"isError":true}),
    )
}

// Read no more than one bounded frame. In particular, read_line/read_until can
// allocate without a bound before the caller gets a chance to reject a frame.
async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::with_capacity(1024);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame"))
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let length = newline.unwrap_or(available.len());
        if length > MAX_INPUT_BYTES.saturating_sub(frame.len()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame"));
        }
        frame.extend_from_slice(&available[..length]);
        reader.consume(length + usize::from(newline.is_some()));
        if newline.is_some() {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, message: Value) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(&message)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot encode MCP response"))?;
    if encoded.len() >= MAX_OUTPUT_BYTES {
        // The native response may fit its own wire but grow when embedded in
        // MCP text. Never silently lose the distinction after an admitted call.
        encoded = serde_json::to_vec(&tool_error(
            message.get("id").cloned().unwrap_or(Value::Null),
            "Native result exceeds the MCP response limit. Use paged native readers or reconcile the same request_id; do not repeat an effect with a new request_id.",
        ))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot encode MCP response"))?;
    }
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

fn valid_id(id: &Value) -> bool {
    id.as_str().is_some_and(|value| value.len() <= 128)
        || id.as_i64().is_some()
        || id.as_u64().is_some()
}

fn tool_catalog() -> Value {
    json!({"tools":[{
        "name":TOOL_NAME,
        "description":"Call a native LastCorp management, context, or authorized release operation. The coordinator supplies caller identity and enforces scope, ownership, budgets and policy. Keep request_id stable when reconciling a lost reply. Native operation names and arguments are described in the assignment.",
        "inputSchema":{
            "type":"object",
            "properties":{
                "request_id":{"type":"string","minLength":1,"maxLength":80},
                "operation":{"type":"string","minLength":1},
                "arguments":{"type":"object"}
            },
            "required":["request_id","operation","arguments"],
            "additionalProperties":false
        }
    }]})
}

fn tool_request(params: &Value) -> Option<ToolRequest> {
    if params.get("name").and_then(Value::as_str) != Some(TOOL_NAME) {
        return None;
    }
    let arguments = params.get("arguments")?.as_object()?;
    if arguments.len() != 3
        || !arguments.contains_key("request_id")
        || !arguments.contains_key("operation")
        || !arguments.get("arguments")?.is_object()
    {
        return None;
    }
    serde_json::from_value(Value::Object(arguments.clone())).ok()
}

/// MCP uses newline-delimited JSON-RPC over stdio. Only the tools capability is
/// advertised: no resources, prompts, sampling, client execution, or auth setup.
pub async fn serve() -> io::Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut writer = tokio::io::stdout();
    let mut negotiated = false;
    let mut initialized = false;
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                write_frame(
                    &mut writer,
                    protocol_error(Value::Null, -32600, "Invalid or oversized MCP frame"),
                )
                .await?;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let message: Value = match serde_json::from_slice(&frame) {
            Ok(value) => value,
            Err(_) => {
                write_frame(
                    &mut writer,
                    protocol_error(Value::Null, -32700, "Invalid JSON"),
                )
                .await?;
                continue;
            }
        };
        if !message.is_object() || message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            write_frame(
                &mut writer,
                protocol_error(Value::Null, -32600, "Invalid JSON-RPC request"),
            )
            .await?;
            continue;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            write_frame(
                &mut writer,
                protocol_error(Value::Null, -32600, "Invalid JSON-RPC request"),
            )
            .await?;
            continue;
        };
        let Some(id) = message.get("id") else {
            // Notifications never receive responses. Cancellation cannot undo
            // an admitted native effect; the coordinator retains its outcome.
            if method == "notifications/initialized" && negotiated {
                initialized = true;
            }
            continue;
        };
        if !valid_id(id) {
            write_frame(
                &mut writer,
                protocol_error(Value::Null, -32600, "Invalid JSON-RPC request ID"),
            )
            .await?;
            continue;
        }
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let reply = match method {
            "ping" => response(id.clone(), json!({})),
            "initialize" if negotiated => {
                protocol_error(id.clone(), -32600, "Server is already initialized")
            }
            "initialize" => {
                if !params.get("capabilities").is_some_and(Value::is_object)
                    || !params.get("clientInfo").is_some_and(Value::is_object)
                    || params.get("protocolVersion").and_then(Value::as_str).is_none()
                {
                    protocol_error(id.clone(), -32602, "Invalid initialization parameters")
                } else {
                    let version = match params["protocolVersion"].as_str() {
                        Some("2024-11-05") => "2024-11-05",
                        Some("2025-03-26") => "2025-03-26",
                        _ => PROTOCOL_VERSION,
                    };
                    negotiated = true;
                    response(id.clone(), json!({
                        "protocolVersion":version,
                        "capabilities":{"tools":{"listChanged":false}},
                        "serverInfo":{"name":"lastcorp-scoped-tools","version":env!("CARGO_PKG_VERSION")},
                        "instructions":"Use manage for native scoped operations. Keep request_id stable per intended operation. Native policy and receipts are authoritative. After wait/yield/request_owner returns waiting=true, finish the provider turn. Lost replies require reconciliation, never a new effect ID."
                    }))
                }
            }
            _ if !initialized => protocol_error(id.clone(), -32002, "Server is not initialized"),
            "tools/list" => {
                if params.get("cursor").is_some_and(|cursor| !cursor.is_null()) {
                    protocol_error(id.clone(), -32602, "Invalid tool cursor")
                } else {
                    response(id.clone(), tool_catalog())
                }
            }
            "tools/call" => match tool_request(&params) {
                Some(request) => match crate::agent_runtime::scoped_tool_request(request).await {
                    Ok(native) => {
                        let is_error = native.get("ok").and_then(Value::as_bool) != Some(true);
                        match serde_json::to_string(&native) {
                            Ok(text) => response(id.clone(), json!({
                                "content":[{"type":"text","text":text}],"isError":is_error
                            })),
                            Err(_) => tool_error(id.clone(), "Native reply could not be encoded. Reconcile the same request_id; do not repeat an effect with a new request_id."),
                        }
                    }
                    Err(_) => tool_error(id.clone(), "Native tool request did not return a confirmed reply. Its effect may already be recorded. Reconcile the same request_id using native readers; do not repeat an effect with a new request_id."),
                },
                None => protocol_error(id.clone(), -32602, "Invalid manage tool parameters"),
            },
            _ => protocol_error(id.clone(), -32601, "Method not found"),
        };
        write_frame(&mut writer, reply).await?;
    }
}
