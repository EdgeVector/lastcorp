//! Bounded stdio MCP transport for the same turn-scoped tools as the CLI.
//! No database bootstrap, model-provided executable, or automatic retries.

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

fn tool_error(id: Value, message: &str) -> Value {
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
            "Native result exceeds the MCP response limit. Check the operation outcome before attempting it again.",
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
        "description":"Call one LastCorp company tool as the current agent. Use the operation and JSON arguments in the company guide. send {to, subject?, body, priority?, needs_answer?} requires \"needs_answer\": false when to is \"owner\"; questions to the owner use ask_owner. Never repeat an uncertain effect without checking its outcome.",
        "inputSchema":{
            "type":"object",
            "properties":{
                "operation":{"type":"string","minLength":1},
                "arguments":{"type":"object","description":"JSON arguments for the operation. send to \"owner\" requires \"needs_answer\": false; questions use ask_owner."}
            },
            "required":["operation","arguments"],
            "additionalProperties":false
        }
    }]})
}

fn tool_request(params: &Value) -> Option<(&str, &Value)> {
    if params.get("name")?.as_str()? != TOOL_NAME {
        return None;
    }
    let fields = params.get("arguments")?.as_object()?;
    let operation = fields.get("operation")?.as_str()?;
    let arguments = fields.get("arguments")?;
    (fields.len() == 2 && !operation.is_empty() && arguments.is_object())
        .then_some((operation, arguments))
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
            // an operation already dispatched to the company.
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
                    || params
                        .get("protocolVersion")
                        .and_then(Value::as_str)
                        .is_none()
                {
                    protocol_error(id.clone(), -32602, "Invalid initialization parameters")
                } else {
                    let version = match params["protocolVersion"].as_str() {
                        Some("2024-11-05") => "2024-11-05",
                        Some("2025-03-26") => "2025-03-26",
                        _ => PROTOCOL_VERSION,
                    };
                    negotiated = true;
                    response(
                        id.clone(),
                        json!({
                            "protocolVersion":version,
                            "capabilities":{"tools":{"listChanged":false}},
                            "serverInfo":{"name":"lastcorp-scoped-tools","version":env!("CARGO_PKG_VERSION")},
                            "instructions":"Use manage for company tools. Finish your turn after rest or leave. Verify external effects before repeating an interrupted call. send {to, subject?, body, priority?, needs_answer?} requires \"needs_answer\": false when to is \"owner\"; questions to the owner use ask_owner."
                        }),
                    )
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
                Some((operation, arguments)) => {
                    match crate::shifts::call_tool(operation, arguments).await {
                        Ok(native) => {
                            let is_error = native.get("ok").and_then(Value::as_bool) != Some(true);
                            response(
                                id.clone(),
                                json!({
                                    "content":[{"type":"text","text":native.to_string()}],
                                    "isError":is_error
                                }),
                            )
                        }
                        Err(error) => tool_error(
                            id.clone(),
                            &format!(
                                "{}: {}. Check the outcome before repeating this operation.",
                                error.code, error.message
                            ),
                        ),
                    }
                }
                None => protocol_error(id.clone(), -32602, "Invalid manage tool parameters"),
            },
            _ => protocol_error(id.clone(), -32601, "Method not found"),
        };
        write_frame(&mut writer, reply).await?;
    }
}
