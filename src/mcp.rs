//! Minimal MCP (Model Context Protocol) JSON-RPC 2.0 dispatcher.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::Format;
use crate::storage::{RememberInput, SearchInput, SharedStore, StoreError, TaskInput};

pub const SERVER_NAME: &str = "memory-nexus-mcp";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

/// Outcome of handling one HTTP request body.
#[derive(Debug)]
pub enum Outcome {
    /// A JSON-RPC response to send with HTTP 200.
    Response(Value),
    /// A notification was accepted; reply with HTTP 202 and no body.
    Accepted,
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn result_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub async fn handle(store: &SharedStore, body: &[u8]) -> Outcome {
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return Outcome::Response(error_response(
                Value::Null,
                -32700,
                format!("parse error: {e}"),
            ))
        }
    };
    if value.is_array() {
        return Outcome::Response(error_response(
            Value::Null,
            -32600,
            "batch requests are not supported",
        ));
    }
    let request: RpcRequest = match serde_json::from_value(value) {
        Ok(r) => r,
        Err(e) => {
            return Outcome::Response(error_response(
                Value::Null,
                -32600,
                format!("invalid request: {e}"),
            ))
        }
    };
    let id = request.id.clone().unwrap_or(Value::Null);
    let is_notification = request.id.is_none();
    if request.jsonrpc.as_deref() != Some("2.0") {
        return Outcome::Response(error_response(id, -32600, "jsonrpc must be \"2.0\""));
    }
    let Some(method) = request.method.as_deref() else {
        return Outcome::Response(error_response(id, -32600, "missing method"));
    };

    if is_notification {
        // Notifications never get a response body.
        return Outcome::Accepted;
    }

    match method {
        "initialize" => Outcome::Response(result_response(id, initialize(request.params.as_ref()))),
        "ping" => Outcome::Response(result_response(id, json!({}))),
        "tools/list" => {
            Outcome::Response(result_response(id, json!({ "tools": tool_definitions() })))
        }
        "tools/call" => match call_tool(store, request.params.as_ref()).await {
            Ok(result) => Outcome::Response(result_response(id, result)),
            Err(message) => Outcome::Response(error_response(id, -32602, message)),
        },
        other => Outcome::Response(error_response(
            id,
            -32601,
            format!("method '{other}' not found"),
        )),
    }
}

fn initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
        _ => SUPPORTED_PROTOCOL_VERSIONS[0],
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Shared memory and task board for multiple agents. Use format=brief or format=index to save context tokens.",
    })
}

fn format_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["full", "brief", "index"],
        "default": "full",
        "description": "Output verbosity: full (all fields), brief (metadata + 160-character preview), index (metadata only)."
    })
}

fn limit_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": crate::model::MAX_LIMIT,
        "default": crate::model::DEFAULT_LIMIT,
        "description": "Maximum number of items to return."
    })
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "memory_remember",
            "description": "Store a new shared memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "author": { "type": "string", "description": "Name of the agent or person storing the memory." },
                    "pinned": { "type": "boolean", "default": false }
                },
                "required": ["title", "content"]
            }
        }),
        json!({
            "name": "memory_recall",
            "description": "Return pinned memories first, followed by the most recent memories.",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": limit_schema(), "format": format_schema() }
            }
        }),
        json!({
            "name": "memory_search",
            "description": "Search memories by keyword (title, content, tags) and/or exact tag.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "tag": { "type": "string" },
                    "limit": limit_schema(),
                    "format": format_schema()
                }
            }
        }),
        json!({
            "name": "memory_pin",
            "description": "Pin or unpin a memory so it is always surfaced by memory_recall.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "pinned": { "type": "boolean", "default": true }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "board_task",
            "description": "Asynchronous task board. Actions: create, claim, complete, cancel, list, get. Claiming is exclusive: a task can be claimed only once.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["create", "claim", "complete", "cancel", "list", "get"] },
                    "id": { "type": "string", "description": "Task id (claim, complete, cancel, get)." },
                    "title": { "type": "string", "description": "Task title (create)." },
                    "description": { "type": "string", "description": "Task details (create)." },
                    "agent": { "type": "string", "description": "Calling agent name (creator on create, required on claim, optional ownership check on complete)." },
                    "result": { "type": "string", "description": "Result note (complete) or reason (cancel)." },
                    "status": { "type": "string", "enum": ["open", "claimed", "completed", "cancelled"], "description": "Status filter (list)." },
                    "limit": limit_schema(),
                    "format": format_schema()
                },
                "required": ["action"]
            }
        }),
    ]
}

fn args_object(params: Option<&Value>) -> Result<(String, serde_json::Map<String, Value>), String> {
    let params = params.ok_or_else(|| "missing params".to_string())?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing tool name".to_string())?
        .to_string();
    let args = match params.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("'arguments' must be an object".to_string()),
    };
    Ok((name, args))
}

fn opt_str(args: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn req_str(args: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    opt_str(args, key)?.ok_or_else(|| format!("'{key}' is required"))
}

fn opt_bool(args: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("'{key}' must be a boolean")),
    }
}

fn opt_limit(args: &serde_json::Map<String, Value>) -> Result<Option<u64>, String> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| "'limit' must be a non-negative integer".to_string()),
    }
}

fn opt_tags(args: &serde_json::Map<String, Value>) -> Result<Vec<String>, String> {
    match args.get("tags") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "'tags' must be an array of strings".to_string())
            })
            .collect(),
        Some(Value::String(s)) => Ok(s.split(',').map(str::to_string).collect()),
        Some(_) => Err("'tags' must be an array of strings".to_string()),
    }
}

fn tool_result(value: Result<Value, StoreError>) -> Value {
    match value {
        Ok(v) => {
            let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string());
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": v,
                "isError": false
            })
        }
        Err(e) => json!({
            "content": [{ "type": "text", "text": format!("Error: {e}") }],
            "isError": true
        }),
    }
}

async fn call_tool(store: &SharedStore, params: Option<&Value>) -> Result<Value, String> {
    let (name, args) = args_object(params)?;
    let format = Format::parse(opt_str(&args, "format")?.as_deref())?;
    let outcome = match name.as_str() {
        "memory_remember" => {
            store
                .remember(RememberInput {
                    title: req_str(&args, "title")?,
                    content: req_str(&args, "content")?,
                    tags: opt_tags(&args)?,
                    author: opt_str(&args, "author")?,
                    pinned: opt_bool(&args, "pinned")?.unwrap_or(false),
                })
                .await
        }
        "memory_recall" => store.recall(opt_limit(&args)?, format).await,
        "memory_search" => {
            store
                .search(SearchInput {
                    query: opt_str(&args, "query")?,
                    tag: opt_str(&args, "tag")?,
                    limit: opt_limit(&args)?,
                    format,
                })
                .await
        }
        "memory_pin" => {
            let id = req_str(&args, "id")?;
            let pinned = opt_bool(&args, "pinned")?.unwrap_or(true);
            store.pin(&id, pinned).await
        }
        "board_task" => {
            store
                .board_task(TaskInput {
                    action: req_str(&args, "action")?,
                    id: opt_str(&args, "id")?,
                    title: opt_str(&args, "title")?,
                    description: opt_str(&args, "description")?,
                    agent: opt_str(&args, "agent")?,
                    result: opt_str(&args, "result")?,
                    status: opt_str(&args, "status")?,
                    limit: opt_limit(&args)?,
                    format,
                })
                .await
        }
        other => return Err(format!("unknown tool '{other}'")),
    };
    Ok(tool_result(outcome))
}
