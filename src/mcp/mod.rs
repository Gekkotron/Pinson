//! MCP endpoint: lets an AI assistant read listening history and manage playlists.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

pub mod songs;
pub mod tools;

/// What every tool needs: the shared services and the songs seen in earlier tool results.
#[derive(Clone)]
pub struct Ctx {
    pub services: crate::api::Services,
    pub seen: songs::SeenSongs,
}

impl Ctx {
    pub fn new(services: crate::api::Services) -> Ctx {
        Ctx {
            services,
            seen: songs::SeenSongs::default(),
        }
    }
}

/// Protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const INSTRUCTIONS: &str = "Pinson is a personal music server. Use recent_plays and listening_stats to learn what the listener likes, and search_songs to find a song by title and artist. Build playlists only from song IDs these tools returned; never invent an ID. Ask before adding to an existing playlist the user did not name. play replaces what is playing, so use add_to_queue unless the user asked to hear something now.";

/// `POST /mcp` (JSON-RPC, JSON replies only). `GET` and `DELETE` are 405: there is no
/// session and no server-sent stream.
pub fn router(services: crate::api::Services) -> Router {
    Router::new()
        .route("/mcp", post(handle).fallback(method_not_allowed))
        .with_state(Ctx::new(services))
}

async fn method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

fn reply(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .into_response()
}

async fn handle(State(ctx): State<Ctx>, headers: HeaderMap, body: Bytes) -> Response {
    // Browsers always send Origin; refusing it keeps web pages (and DNS rebinding) out.
    if headers.contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "browser requests are not allowed").into_response();
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(&Value::Null, -32700, "parse error");
    };
    let Value::Object(msg) = msg else {
        return rpc_error(&Value::Null, -32600, "invalid request");
    };
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);
    let Some(method) = method else {
        if msg.contains_key("result") || msg.contains_key("error") {
            return StatusCode::ACCEPTED.into_response();
        }
        return rpc_error(
            id.as_ref().unwrap_or(&Value::Null),
            -32600,
            "invalid request",
        );
    };
    let Some(id) = id.filter(|id| !id.is_null()) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = msg.get("params").unwrap_or(&Value::Null);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            reply(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "pinson", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => reply(&id, json!({})),
        "tools/list" => reply(&id, json!({ "tools": tools::definitions() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(&id, -32602, "invalid params: name is required");
            };
            let args = params.get("arguments").unwrap_or(&Value::Null);
            let result = match tools::call(&ctx, name, args).await {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": v.to_string() }], "isError": false })
                }
                Err(tools::ToolError(m)) => {
                    json!({ "content": [{ "type": "text", "text": m }], "isError": true })
                }
            };
            reply(&id, result)
        }
        _ => rpc_error(&id, -32601, "method not found"),
    }
}
