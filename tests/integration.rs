use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{Body, Bytes};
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

async fn post(
    app: &Router,
    body: impl Into<Body>,
    headers: &[(&str, &str)],
) -> (StatusCode, Bytes) {
    let mut req = Request::builder().method("POST").uri("/mcp");
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let resp = app
        .clone()
        .oneshot(req.body(body.into()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes)
}

const JSON: (&str, &str) = ("content-type", "application/json");
const VERSION: (&str, &str) = ("mcp-protocol-version", "2025-06-18");

async fn rpc(app: &Router, body: Value, token: Option<&str>) -> (StatusCode, Value) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut headers = vec![JSON];
    if let Some(value) = auth.as_deref() {
        headers.push(("authorization", value));
    }
    let (status, bytes) = post(app, body.to_string(), &headers).await;
    let value = serde_json::from_slice(&bytes).unwrap();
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

async fn initialize_and_tools_list(app: &Router) {
    let params = json!({
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}
    });
    let mut body = Value::Null;
    for (request, headers, expected) in [
        (
            json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":params}),
            vec![JSON],
            StatusCode::OK,
        ),
        (
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            vec![JSON, VERSION],
            StatusCode::ACCEPTED,
        ),
        (
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            vec![JSON, VERSION],
            StatusCode::OK,
        ),
    ] {
        let (status, bytes) = post(app, request.to_string(), &headers).await;
        assert_eq!(status, expected, "{request}");
        if status == StatusCode::ACCEPTED {
            assert_eq!(bytes.len(), 0);
            println!(
                "notifications/initialized {} ({} bytes)",
                status.as_u16(),
                bytes.len()
            );
            continue;
        }
        body = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["id"], request["id"]);
        if request["method"] == "initialize" {
            assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
            assert_eq!(body["result"]["serverInfo"]["name"], "memory-nexus-mcp");
            assert!(body["result"]["capabilities"]["tools"].is_object());
            println!(
                "initialize {}",
                body["result"]["protocolVersion"].as_str().unwrap()
            );
        }
    }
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

    println!("tools/list {} tools", names.len());
}

#[tokio::test]
async fn demo_round_trip() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    initialize_and_tools_list(&app).await;

    let saved = structured(
        &call(
            &app,
            "memory_remember",
            json!({"title":"Build notes","content":"Run tests before release."}),
        )
        .await,
    );
    let recall = structured(&call(&app, "memory_recall", json!({})).await);
    assert_eq!(recall["memories"], json!([saved["memory"]]));
    println!("memory_remember + memory_recall OK");

    let created = structured(
        &call(
            &app,
            "board_task",
            json!({"action":"create","title":"Review build"}),
        )
        .await,
    );
    let mut claim = json!({"action":"claim","id":created["task"]["id"],"agent":"worker-1"});
    let claimed = structured(&call(&app, "board_task", claim.clone()).await);
    assert_eq!(claimed["task"]["assignee"], "worker-1");
    claim["agent"] = json!("worker-2");
    let duplicate = call(&app, "board_task", claim).await;
    assert!(is_tool_error(&duplicate));
    assert!(duplicate["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("already claimed"));
    println!("board_task duplicate claim rejected");

    drop(app);
    assert_eq!(Store::open(dir.path()).unwrap().counts().await, (1, 1));
    println!("Store reopened with 1 memory and 1 task");
}

#[tokio::test]
async fn unknown_method_and_tool_are_rejected() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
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
async fn rpc_ids_and_initialize_params_are_validated() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    for id in [Value::Null, json!(true), json!(1.5), json!([]), json!({})] {
        let (status, body) =
            rpc(&app, json!({"jsonrpc":"2.0","id":id,"method":"ping"}), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["error"]["code"], -32600, "{id}");
        assert_eq!(body["id"], Value::Null);
    }

    let mut init = json!({"jsonrpc":"2.0","id":-1,"method":"initialize"});
    let (_, body) = rpc(&app, init.clone(), None).await;
    assert_eq!(body["error"]["code"], -32602);
    init["params"] = json!({
        "protocolVersion":"other", "capabilities":{}, "clientInfo":{"name":"test","version":"1"}
    });
    let (status, body) = rpc(&app, init.clone(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], -1);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");

    for (field, invalid) in [
        ("protocolVersion", Value::Null),
        ("protocolVersion", json!(123)),
        ("protocolVersion", json!("")),
        ("protocolVersion", json!(" ")),
        ("capabilities", json!([])),
        ("clientInfo", json!({"name":"test"})),
        ("clientInfo", json!({"version":"1"})),
        ("clientInfo", json!({"name":1,"version":false})),
        ("clientInfo", json!({"name":"","version":"1"})),
    ] {
        let mut request = init.clone();
        request["params"].as_object_mut().unwrap().remove(field);
        for replacement in [None, Some(invalid)] {
            if let Some(value) = replacement {
                request["params"][field] = value;
            }
            let (status, body) = rpc(&app, request.clone(), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["error"]["code"], -32602, "{request}");
            assert_eq!(body["id"], -1);
        }
    }
}

#[tokio::test]
async fn initialize_negotiates_an_unsupported_version_but_http_headers_do_not() {
    let dir = TempDir::new();
    let app = app(dir.path(), None);
    let requested = "2025-03-26";
    let init = json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{
            "protocolVersion":requested, "capabilities":{},
            "clientInfo":{"name":"test","version":"1"}
        }
    });
    let (status, body) = rpc(&app, init, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");

    let ping = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
    let headers = [JSON, ("mcp-protocol-version", requested)];
    assert_eq!(post(&app, ping, &headers).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(&app, ping, &[JSON, VERSION]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn http_headers_are_checked_before_body_collection() {
    let dir = TempDir::new();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let protected = router(AppState::new(
        store.clone(),
        Some(&Uuid::new_v4().to_string()),
    ));
    let app = router(
        AppState::new(store, None).with_allowed_origins(vec!["https://client.example".into()]),
    );
    let oversized = Bytes::from(vec![b'x'; memory_nexus_mcp::server::MAX_BODY_BYTES + 1]);
    assert_eq!(
        post(&protected, oversized.clone(), &[JSON]).await.0,
        StatusCode::UNAUTHORIZED
    );
    for (headers, expected) in [
        (vec![JSON], StatusCode::OK),
        (vec![JSON, VERSION], StatusCode::OK),
        (
            vec![("content-type", "Application/JSON; charset=utf-8")],
            StatusCode::OK,
        ),
        (
            vec![JSON, ("origin", "http://localhost:3000")],
            StatusCode::OK,
        ),
        (vec![JSON, ("origin", "https://127.0.0.1")], StatusCode::OK),
        (vec![JSON, ("origin", "http://[::1]:8080")], StatusCode::OK),
        (
            vec![JSON, ("origin", "https://client.example")],
            StatusCode::OK,
        ),
        (
            vec![JSON, ("origin", "https://client.example:1234")],
            StatusCode::FORBIDDEN,
        ),
        (
            vec![JSON, ("origin", "https://localhost.example")],
            StatusCode::FORBIDDEN,
        ),
        (
            vec![JSON, ("origin", "http://other.example@localhost")],
            StatusCode::FORBIDDEN,
        ),
        (vec![JSON, ("origin", "null")], StatusCode::FORBIDDEN),
        (
            vec![
                JSON,
                ("origin", "http://localhost"),
                ("origin", "https://other.example"),
            ],
            StatusCode::FORBIDDEN,
        ),
        (vec![], StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (
            vec![("content-type", "text/plain")],
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            vec![("content-type", "application/jsonp")],
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            vec![JSON, ("mcp-protocol-version", "other")],
            StatusCode::BAD_REQUEST,
        ),
        (vec![JSON, VERSION, VERSION], StatusCode::BAD_REQUEST),
    ] {
        let payload = if expected.is_success() {
            Bytes::from_static(br#"{"jsonrpc":"2.0","method":"ping","id":1}"#)
        } else {
            oversized.clone()
        };
        assert_eq!(
            post(&app, payload, &headers).await.0,
            expected,
            "{headers:?}"
        );
    }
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
                .header(header::CONTENT_TYPE, "application/json")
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
    let credential = Uuid::new_v4().to_string();
    let app = app(dir.path(), Some(&credential));
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });

    let (status, _) = rpc(&app, init.clone(), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = rpc(&app, init.clone(), Some(&Uuid::new_v4().to_string())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = rpc(&app, init.clone(), Some(&credential)).await;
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

#[test]
fn corrupt_state_file_is_not_silently_discarded() {
    let dir = TempDir::new();
    let path = dir.path().join(STATE_FILE);
    for invalid in [
        "",
        " \n\t",
        "{ broken",
        "[[],[]]",
        "{}",
        r#"{"memories":[]}"#,
        r#"{"tasks":[]}"#,
    ] {
        fs::write(&path, invalid).unwrap();
        let err = Store::open(dir.path()).err().expect("invalid snapshot");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}

#[test]
fn snapshot_rejects_invalid_task_ownership() {
    let dir = TempDir::new();
    let path = dir.path().join(STATE_FILE);
    for (status, assignee) in [
        ("claimed", None),
        ("claimed", Some(" ")),
        ("claimed", Some(" worker ")),
        ("completed", None),
        ("open", Some("worker")),
    ] {
        let mut task = json!({
            "id":"task-1", "title":"Test", "status":status, "created_by":"agent",
            "created_at":"2025-01-01T00:00:00Z", "updated_at":"2025-01-01T00:00:00Z"
        });
        if let Some(owner) = assignee {
            task["assignee"] = json!(owner);
        }
        fs::write(&path, json!({"tasks":[task], "memories":[]}).to_string()).unwrap();
        let err = Store::open(dir.path()).err().expect("invalid task");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("assignee"));
    }
}

#[test]
fn snapshot_rejects_ids_that_cannot_be_looked_up() {
    let dir = TempDir::new();
    let path = dir.path().join(STATE_FILE);
    for id in ["", " ", " padded", "padded\t"] {
        for snapshot in [
            json!({"memories":[], "tasks":[{
                "id":id, "title":"Test", "status":"claimed", "created_by":"agent",
                "assignee":"worker", "created_at":"now", "updated_at":"now"
            }]}),
            json!({"tasks":[], "memories":[{
                "id":id, "title":"Test", "content":"Test", "author":"agent",
                "created_at":"now", "updated_at":"now"
            }]}),
        ] {
            fs::write(&path, snapshot.to_string()).unwrap();
            let err = Store::open(dir.path()).err().expect("invalid id");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("id must"), "{err}");
        }
    }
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
    let credential = Uuid::new_v4().to_string();
    let app = app(dir.path(), Some(&credential));
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();

    for (header_val, expected) in [
        (format!("BEARER {credential}"), StatusCode::OK),
        (format!("bearer   {credential}  "), StatusCode::OK),
        ("Bearer   ".into(), StatusCode::UNAUTHORIZED),
        (format!("Basic {credential}"), StatusCode::UNAUTHORIZED),
    ] {
        let (status, _) = post(&app, ping.clone(), &[JSON, ("authorization", &header_val)]).await;
        assert_eq!(status, expected);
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

    let mut sizes = Vec::new();
    for format in ["full", "brief", "index"] {
        let request = json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"memory_recall","arguments":{"limit":100,"format":format}}
        });
        let (status, bytes) = post(&app, request.to_string(), &[JSON, VERSION]).await;
        assert_eq!(status, StatusCode::OK);
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        let result = &response["result"];
        let payload = structured(result);
        assert_eq!(payload["count"], 100);
        let mirror: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(mirror, payload);
        let structured_bytes = serde_json::to_vec(&payload).unwrap().len();
        let response_bytes = bytes.len();
        println!("MEASURED_100_MEMORIES {format} structured_bytes={structured_bytes} response_bytes={response_bytes}");
        sizes.push((structured_bytes, response_bytes));
    }
    for pair in sizes.windows(2) {
        assert!(pair[0].0 > pair[1].0 && pair[0].1 > pair[1].1);
    }
    assert!(sizes[1].0 * 2 < sizes[0].0);
    assert!(sizes[2].0 * 4 < sizes[0].0);
}
