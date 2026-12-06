//! MCP endpoint: lets an AI assistant read listening history and manage playlists.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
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

/// Older revisions, chosen with `initialize` (newest first).
pub const LEGACY_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Revisions without `initialize`: every request names its version in `params._meta`.
pub const MODERN_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

/// How long a client may cache `server/discover` and `tools/list`: they only change
/// with a new Pinson version.
const CACHE_TTL_MS: u64 = 3_600_000;

pub const INSTRUCTIONS: &str = "Pinson is a personal music server. Use recent_plays and listening_stats to learn what the listener likes, and search_songs to find a song by title and artist. Build playlists only from song IDs these tools returned; never invent an ID. Ask before adding to an existing playlist the user did not name. play replaces what is playing, so use add_to_queue unless the user asked to hear something now.";

/// `POST /mcp` (JSON-RPC, JSON replies only). `GET` and `DELETE` are 405: there is no
/// session and no server-sent stream. Requests carrying 2026-07-28 `_meta` are served by
/// [`modern`]; everything else follows the older revisions.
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

fn rpc_error_status(
    status: StatusCode,
    id: &Value,
    code: i32,
    message: &str,
    data: Option<Value>,
) -> Response {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    (
        status,
        Json(json!({ "jsonrpc": "2.0", "id": id, "error": error })),
    )
        .into_response()
}

async fn tool_result(ctx: &Ctx, name: &str, args: &Value) -> Value {
    match tools::call(ctx, name, args).await {
        Ok(v) => {
            json!({ "content": [{ "type": "text", "text": v.to_string() }], "isError": false })
        }
        Err(tools::ToolError(m)) => {
            json!({ "content": [{ "type": "text", "text": m }], "isError": true })
        }
    }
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
    let header_version = header_str(&headers, "mcp-protocol-version");
    let modern_meta = params
        .get("_meta")
        .is_some_and(|m| m.get(META_VERSION).is_some());
    if modern_meta || header_version.is_some_and(|v| !LEGACY_PROTOCOL_VERSIONS.contains(&v)) {
        return modern(&ctx, &headers, &id, method, params).await;
    }
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| LEGACY_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(LEGACY_PROTOCOL_VERSIONS[0]);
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
            reply(&id, tool_result(&ctx, name, args).await)
        }
        _ => rpc_error(&id, -32601, "method not found"),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `Mcp-Name` as sent, or decoded from its `=?base64?…?=` form.
fn decoded_name(raw: &str) -> Option<String> {
    let Some(b64) = raw
        .strip_prefix("=?base64?")
        .and_then(|r| r.strip_suffix("?="))
    else {
        return Some(raw.to_owned());
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    String::from_utf8(bytes).ok()
}

/// A request in the 2026-07-28 revision: no session, version and client capabilities in
/// `params._meta`, mirrored in the `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`
/// headers.
async fn modern(
    ctx: &Ctx,
    headers: &HeaderMap,
    id: &Value,
    method: &str,
    params: &Value,
) -> Response {
    let bad = StatusCode::BAD_REQUEST;
    let meta = params.get("_meta");
    let version = meta
        .and_then(|m| m.get(META_VERSION))
        .and_then(Value::as_str);
    let capabilities = meta
        .and_then(|m| m.get(META_CAPABILITIES))
        .filter(|c| c.is_object());
    let (Some(version), Some(_)) = (version, capabilities) else {
        return rpc_error_status(
            bad,
            id,
            -32602,
            "invalid params: _meta needs io.modelcontextprotocol/protocolVersion and io.modelcontextprotocol/clientCapabilities",
            None,
        );
    };
    if !MODERN_PROTOCOL_VERSIONS.contains(&version) {
        return rpc_error_status(
            bad,
            id,
            -32022,
            "Unsupported protocol version",
            Some(json!({ "supported": MODERN_PROTOCOL_VERSIONS, "requested": version })),
        );
    }
    let mismatch =
        |what: &str| rpc_error_status(bad, id, -32020, &format!("Header mismatch: {what}"), None);
    if header_str(headers, "mcp-protocol-version") != Some(version) {
        return mismatch("MCP-Protocol-Version must match the body's protocol version");
    }
    if header_str(headers, "mcp-method") != Some(method) {
        return mismatch("Mcp-Method must match the body's method");
    }
    let mut result = match method {
        "server/discover" => json!({
            "supportedVersions": MODERN_PROTOCOL_VERSIONS,
            "capabilities": { "tools": {} },
            "instructions": INSTRUCTIONS,
            "ttlMs": CACHE_TTL_MS,
            "cacheScope": "public",
        }),
        "tools/list" => json!({
            "tools": tools::definitions(),
            "ttlMs": CACHE_TTL_MS,
            "cacheScope": "public",
        }),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error_status(bad, id, -32602, "invalid params: name is required", None);
            };
            let sent = header_str(headers, "mcp-name").and_then(decoded_name);
            if sent.as_deref() != Some(name) {
                return mismatch("Mcp-Name must match the tool name");
            }
            let args = params.get("arguments").unwrap_or(&Value::Null);
            tool_result(ctx, name, args).await
        }
        _ => {
            return rpc_error_status(StatusCode::NOT_FOUND, id, -32601, "method not found", None);
        }
    };
    result["resultType"] = json!("complete");
    result["_meta"] = json!({
        "io.modelcontextprotocol/serverInfo": { "name": "pinson", "version": env!("CARGO_PKG_VERSION") },
    });
    reply(id, result)
}
