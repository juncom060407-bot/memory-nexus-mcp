use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use memory_nexus_mcp::server::{router, AppState};
use memory_nexus_mcp::storage::{Store, STATE_FILE, SUMMARY_FILE};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("memory-nexus-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn app(dir: &Path, token: Option<&str>) -> Router {
    let store = Arc::new(Store::open(dir).unwrap());
    router(AppState::new(store, token))
}

async fn rpc(app: &Router, body: Value, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

async fn call(app: &Router, name: &str, args: Value) -> Value {
    let (status, body) = rpc(
        app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("error").is_none(), "{body}");
    body["result"].clone()
}

fn structured(result: &Value) -> Value {
    assert_eq!(result["isError"], json!(false), "{result}");
    result["structuredContent"].clone()
}

fn is_tool_error(result: &Value) -> bool {
    result["isError"] == json!(true)
}

#[tokio::test]
async fn health_endpoint_reports_status() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "memory-nexus-mcp");
    assert_eq!(body["auth_enabled"], false);
}

#[tokio::test]
async fn initialize_and_tools_list() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let (status, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } } }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(body["result"]["serverInfo"]["name"], "memory-nexus-mcp");
    assert!(body["result"]["capabilities"]["tools"].is_object());

    let (_, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        None,
    )
    .await;
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "memory_remember",
            "memory_recall",
            "memory_search",
            "memory_pin",
            "board_task"
        ]
    );

    let (_, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "does/not/exist" }),
        None,
    )
    .await;
    assert_eq!(body["error"]["code"], -32601);

    let (_, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "nope" } }),
        None,
    )
    .await;
    assert_eq!(body["error"]["code"], -32602);
}

#[tokio::test]
async fn notifications_are_accepted_without_body() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let (status, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, Value::Null);
}

#[tokio::test]
async fn parse_errors_are_reported() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], -32700);
}

#[tokio::test]
async fn bearer_auth_accepts_and_rejects() {
    let dir = TempDir::new();
    let app = app(dir.path(), Some("test-secret-value"));
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });

    let (status, _) = rpc(&app, init.clone(), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = rpc(&app, init.clone(), Some("wrong-secret")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = rpc(&app, init.clone(), Some("test-secret-value")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"].is_object());

    // Health stays reachable without credentials for liveness probes.
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn remember_recall_search_pin_roundtrip() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);

    let saved = structured(
        &call(
            &app,
            "memory_remember",
            json!({ "title": "Rust tips", "content": "Prefer iterators over index loops.", "tags": ["rust", "style"], "author": "agent-a" }),
        )
        .await,
    );
    let id = saved["memory"]["id"].as_str().unwrap().to_string();
    structured(
        &call(
            &app,
            "memory_remember",
            json!({ "title": "Deploy notes", "content": "Run the dry run before rollout.", "tags": ["ops"], "pinned": true }),
        )
        .await,
    );

    let recall = structured(&call(&app, "memory_recall", json!({})).await);
    assert_eq!(recall["count"], 2);
    assert_eq!(recall["memories"][0]["title"], "Deploy notes");

    let found = structured(&call(&app, "memory_search", json!({ "query": "ITERATORS" })).await);
    assert_eq!(found["count"], 1);
    assert_eq!(found["memories"][0]["id"], id.as_str());

    let tagged = structured(&call(&app, "memory_search", json!({ "tag": "OPS" })).await);
    assert_eq!(tagged["count"], 1);

    let pinned = structured(&call(&app, "memory_pin", json!({ "id": id, "pinned": true })).await);
    assert_eq!(pinned["memory"]["pinned"], true);
    let missing = call(&app, "memory_pin", json!({ "id": "mem-missing" })).await;
    assert!(is_tool_error(&missing));

    let summary = fs::read_to_string(dir.path().join(SUMMARY_FILE)).unwrap();
    assert!(summary.contains("# Memory Nexus Summary"));
    assert!(summary.contains("Rust tips"));
}

#[tokio::test]
async fn formats_reduce_output_and_invalid_format_fails() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let long = "word ".repeat(120);
    structured(
        &call(
            &app,
            "memory_remember",
            json!({ "title": "Long", "content": long, "tags": ["x"] }),
        )
        .await,
    );

    let full = structured(
        &call(
            &app,
            "memory_search",
            json!({ "query": "word", "format": "full" }),
        )
        .await,
    );
    assert!(full["memories"][0].get("content").is_some());

    let brief = structured(&call(&app, "memory_recall", json!({ "format": "brief" })).await);
    let item = &brief["memories"][0];
    assert!(item.get("content").is_none());
    let preview = item["preview"].as_str().unwrap();
    assert_eq!(preview.chars().count(), 161);
    assert!(preview.ends_with('…'));

    let index = structured(&call(&app, "memory_recall", json!({ "format": "index" })).await);
    let item = &index["memories"][0];
    assert!(item.get("content").is_none());
    assert!(item.get("preview").is_none());
    assert!(item.get("title").is_some());

    let full_len = full.to_string().len();
    let brief_len = brief.to_string().len();
    let index_len = index.to_string().len();
    assert!(brief_len < full_len);
    assert!(index_len < brief_len);

    let (_, bad) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "memory_recall", "arguments": { "format": "compact" } } }),
        None,
    )
    .await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
    let (_, body) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "memory_search", "arguments": { "query": "word", "format": 3 } } }),
        None,
    )
    .await;
    assert_eq!(body["error"]["code"], -32602);
}

#[tokio::test]
async fn board_task_transitions_and_duplicate_claim() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);

    let created = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "create", "title": "Write docs", "description": "Document the API.", "agent": "planner" }),
        )
        .await,
    );
    let id = created["task"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["task"]["status"], "open");

    // Cannot complete before it is claimed.
    let early = call(
        &app,
        "board_task",
        json!({ "action": "complete", "id": id }),
    )
    .await;
    assert!(is_tool_error(&early));

    // Claim requires an agent name.
    let no_agent = call(&app, "board_task", json!({ "action": "claim", "id": id })).await;
    assert!(is_tool_error(&no_agent));

    let claimed = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "claim", "id": id, "agent": "worker-1" }),
        )
        .await,
    );
    assert_eq!(claimed["task"]["status"], "claimed");
    assert_eq!(claimed["task"]["assignee"], "worker-1");

    let duplicate = call(
        &app,
        "board_task",
        json!({ "action": "claim", "id": id, "agent": "worker-2" }),
    )
    .await;
    assert!(is_tool_error(&duplicate));
    assert!(duplicate["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("already claimed"));

    let wrong_owner = call(
        &app,
        "board_task",
        json!({ "action": "complete", "id": id, "agent": "worker-2" }),
    )
    .await;
    assert!(is_tool_error(&wrong_owner));

    let done = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "complete", "id": id, "agent": "worker-1", "result": "done", "format": "index" }),
        )
        .await,
    );
    assert_eq!(done["task"]["status"], "completed");
    assert!(done["task"].get("description").is_none());

    let cancel_done = call(&app, "board_task", json!({ "action": "cancel", "id": id })).await;
    assert!(is_tool_error(&cancel_done));
    let reclaim = call(
        &app,
        "board_task",
        json!({ "action": "claim", "id": id, "agent": "worker-3" }),
    )
    .await;
    assert!(is_tool_error(&reclaim));

    let second = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "create", "title": "Second" }),
        )
        .await,
    );
    let second_id = second["task"]["id"].as_str().unwrap().to_string();
    let cancelled = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "cancel", "id": second_id }),
        )
        .await,
    );
    assert_eq!(cancelled["task"]["status"], "cancelled");

    let open = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "list", "status": "open" }),
        )
        .await,
    );
    assert_eq!(open["count"], 0);
    let completed = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "list", "status": "completed", "format": "brief" }),
        )
        .await,
    );
    assert_eq!(completed["count"], 1);
    assert!(completed["tasks"][0].get("preview").is_some());

    let got = structured(&call(&app, "board_task", json!({ "action": "get", "id": id })).await);
    assert_eq!(got["task"]["result"], "done");

    let bad_action = call(&app, "board_task", json!({ "action": "explode" })).await;
    assert!(is_tool_error(&bad_action));
    let (_, bad_format) = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": { "name": "board_task", "arguments": { "action": "list", "format": "tiny" } } }),
        None,
    )
    .await;
    assert_eq!(bad_format["error"]["code"], -32602, "{bad_format}");
}

#[tokio::test]
async fn concurrent_claims_have_exactly_one_winner() {
    let dir = TempDir::new();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let created = store
        .board_task(memory_nexus_mcp::storage::TaskInput {
            action: "create".into(),
            title: Some("Race".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = created["task"]["id"].as_str().unwrap().to_string();

    let mut handles = Vec::new();
    for i in 0..16 {
        let store = store.clone();
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            store
                .board_task(memory_nexus_mcp::storage::TaskInput {
                    action: "claim".into(),
                    id: Some(id),
                    agent: Some(format!("agent-{i}")),
                    ..Default::default()
                })
                .await
                .is_ok()
        }));
    }
    let mut winners = 0;
    for h in handles {
        if h.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1);
}

#[tokio::test]
async fn state_survives_restart_and_is_written_atomically() {
    let dir = TempDir::new();
    let id;
    {
        let app = app(dir.path(), None);
        let saved = structured(
            &call(
                &app,
                "memory_remember",
                json!({ "title": "Persist me", "content": "kept", "pinned": true }),
            )
            .await,
        );
        id = saved["memory"]["id"].as_str().unwrap().to_string();
        structured(
            &call(
                &app,
                "board_task",
                json!({ "action": "create", "title": "Persisted task" }),
            )
            .await,
        );
    }

    // No temporary files are left behind after atomic renames.
    let leftovers: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let raw = fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["memories"].as_array().unwrap().len(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [STATE_FILE, SUMMARY_FILE] {
            let mode = fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name} mode {mode:o}");
        }
    }

    let app = app(dir.path(), None);
    let recall = structured(&call(&app, "memory_recall", json!({})).await);
    assert_eq!(recall["memories"][0]["id"], id.as_str());
    assert_eq!(recall["memories"][0]["pinned"], true);
    let tasks = structured(&call(&app, "board_task", json!({ "action": "list" })).await);
    assert_eq!(tasks["count"], 1);
}

#[tokio::test]
async fn corrupt_state_file_is_not_silently_discarded() {
    let dir = TempDir::new();
    fs::write(dir.path().join(STATE_FILE), "{ broken").unwrap();
    assert!(Store::open(dir.path()).is_err());
}

#[test]
fn second_store_open_on_same_dir_fails_due_to_exclusive_lock() {
    let dir = TempDir::new();
    let first = Store::open(dir.path()).unwrap();
    let err = Store::open(dir.path())
        .err()
        .expect("second open must fail while lock is held");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    drop(first);
    // Once dropped, the OS releases the lock and reopening succeeds cleanly.
    let reopened = Store::open(dir.path());
    assert!(reopened.is_ok());
}

#[tokio::test]
async fn concurrent_task_claims_allow_exactly_one_winner() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);

    let created = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "create", "title": "Contended task", "agent": "lead" }),
        )
        .await,
    );
    let task_id = created["task"]["id"].as_str().unwrap().to_string();

    let mut handles = Vec::new();
    for i in 0..16 {
        let app_clone = app.clone();
        let id_clone = task_id.clone();
        handles.push(tokio::spawn(async move {
            call(
                &app_clone,
                "board_task",
                json!({ "action": "claim", "id": id_clone, "agent": format!("worker-{i}") }),
            )
            .await
        }));
    }

    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for h in handles {
        let res = h.await.unwrap();
        if is_tool_error(&res) {
            conflicts += 1;
        } else {
            winners += 1;
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(conflicts, 15);
}

#[tokio::test]
async fn complete_requires_matching_assignee_and_rejects_missing_agent() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);

    let created = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "create", "title": "Owned task", "agent": "lead" }),
        )
        .await,
    );
    let id = created["task"]["id"].as_str().unwrap().to_string();
    structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "claim", "id": id, "agent": "worker-1" }),
        )
        .await,
    );

    // Omitting agent must NOT bypass assignee verification.
    let missing_agent = call(
        &app,
        "board_task",
        json!({ "action": "complete", "id": id }),
    )
    .await;
    assert!(is_tool_error(&missing_agent), "{missing_agent}");

    // Matching assignee succeeds.
    let ok = structured(
        &call(
            &app,
            "board_task",
            json!({ "action": "complete", "id": id, "agent": "worker-1", "result": "verified" }),
        )
        .await,
    );
    assert_eq!(ok["task"]["status"], "completed");
}

#[tokio::test]
async fn oversized_mcp_body_returns_413_payload_too_large() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let oversized = vec![b'a'; memory_nexus_mcp::server::MAX_BODY_BYTES + 128];
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn bearer_auth_is_case_insensitive_and_rejects_blank_tokens() {
    let dir = TempDir::new();
    let app = app(dir.path(), Some("s3cr3t-token"));
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();

    for (header_val, expected) in [
        ("BEARER s3cr3t-token", StatusCode::OK),
        ("bearer   s3cr3t-token  ", StatusCode::OK),
        ("Bearer   ", StatusCode::UNAUTHORIZED),
        ("Basic s3cr3t-token", StatusCode::UNAUTHORIZED),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, header_val)
                    .body(Body::from(ping.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "header={header_val}");
    }
}

#[tokio::test]
async fn state_commit_survives_summary_file_write_failure() {
    let dir = TempDir::new();
    // Create a directory at MEMORY_SUMMARY.md so atomic rename over it fails.
    fs::create_dir(dir.path().join(SUMMARY_FILE)).unwrap();

    let app = app(dir.path(), None);
    let saved = structured(
        &call(
            &app,
            "memory_remember",
            json!({ "title": "Durable item", "content": "state file must remain committed" }),
        )
        .await,
    );
    let id = saved["memory"]["id"].as_str().unwrap().to_string();

    // In-memory state and nexus-state.json both reflect the committed record.
    let recall = structured(&call(&app, "memory_recall", json!({})).await);
    assert_eq!(recall["count"], 1);
    assert_eq!(recall["memories"][0]["id"], id);

    let raw = fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
    assert!(raw.contains(&id));
}

#[tokio::test]
async fn token_saving_formats_shrink_payload_monotonically_for_100_memories() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let body = "Detailed architectural note covering concurrency invariants, crash recovery, and persistence trade-offs. ".repeat(12);

    for i in 0..100 {
        structured(
            &call(
                &app,
                "memory_remember",
                json!({
                    "title": format!("Design decision #{i:03}"),
                    "content": body,
                    "tags": ["architecture", "rust", "mcp"],
                    "author": "agent-alpha",
                    "pinned": i < 5
                }),
            )
            .await,
        );
    }

    let full = structured(
        &call(
            &app,
            "memory_recall",
            json!({ "limit": 100, "format": "full" }),
        )
        .await,
    );
    let brief = structured(
        &call(
            &app,
            "memory_recall",
            json!({ "limit": 100, "format": "brief" }),
        )
        .await,
    );
    let index = structured(
        &call(
            &app,
            "memory_recall",
            json!({ "limit": 100, "format": "index" }),
        )
        .await,
    );

    let full_bytes = serde_json::to_string(&full).unwrap().len();
    let brief_bytes = serde_json::to_string(&brief).unwrap().len();
    let index_bytes = serde_json::to_string(&index).unwrap().len();

    println!(
        "MEASURED_100_MEMORIES full_bytes={full_bytes} brief_bytes={brief_bytes} index_bytes={index_bytes}"
    );
    assert!(index_bytes < brief_bytes);
    assert!(brief_bytes < full_bytes);
    assert!(brief_bytes * 2 < full_bytes);
    assert!(index_bytes * 4 < full_bytes);
}
