use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{json, Value};

use super::*;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir() -> TempDirGuard {
    let p = std::env::temp_dir().join(format!("wb-relay-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&p).unwrap();
    TempDirGuard(p)
}

struct HomeGuard {
    dir: TempDirGuard,
    prev: Option<OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

async fn isolate_home() -> HomeGuard {
    // 与全 crate 改写 `WB_SWITCH_HOME` 的用例共用同一把进程级串行锁。
    let lock = crate::modules::config::test_support::lock_home_env().await;
    let dir = temp_dir();
    let prev = std::env::var_os(crate::modules::config::HOME_ENV_VAR);
    std::env::set_var(crate::modules::config::HOME_ENV_VAR, &dir.0);
    HomeGuard {
        dir,
        prev,
        _lock: lock,
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        let _ = &self.dir;
        match self.prev.take() {
            Some(v) => std::env::set_var(crate::modules::config::HOME_ENV_VAR, v),
            None => std::env::remove_var(crate::modules::config::HOME_ENV_VAR),
        }
    }
}

fn fake_account(id: &str, at: &str, cn: bool) -> Value {
    json!({
        "id": id,
        "uid": format!("uid-{id}"),
        "access_token": at,
        "variant": if cn { "cn" } else { "ai" },
    })
}

fn test_deps(acc: Value, device: Option<&str>) -> RelayDeps {
    test_deps_opt(Some(acc), device)
}

fn test_deps_opt(acc: Option<Value>, device: Option<&str>) -> RelayDeps {
    let dev = device.map(str::to_string);
    RelayDeps {
        account_lookup: Arc::new(move |_| acc.clone()),
        device_token: Arc::new(move || {
            let dev = dev.clone();
            Box::pin(async move { dev })
        }),
    }
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        max_attempts: MAX_UPSTREAM_ATTEMPTS,
        model_busy_delays_ms: vec![0, 0],
        server_retry_delay_ms: 0,
        queue_wait_timeout_ms: 60_000,
    }
}

struct MockReply {
    status: u16,
    content_type: &'static str,
    body: String,
    headers: Vec<(&'static str, &'static str)>,
    delay_ms: u64,
}

impl Clone for MockReply {
    fn clone(&self) -> Self {
        Self {
            status: self.status,
            content_type: self.content_type,
            body: self.body.clone(),
            headers: self.headers.clone(),
            delay_ms: self.delay_ms,
        }
    }
}

fn sse_success_body() -> String {
    concat!(
        "data: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"你好\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"世界\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string()
}

fn sse_success_reply() -> MockReply {
    MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: sse_success_body(),
        headers: Vec::new(),
        delay_ms: 0,
    }
}

fn json_reply(status: u16, body: Value) -> MockReply {
    MockReply {
        status,
        content_type: "application/json",
        body: body.to_string(),
        headers: Vec::new(),
        delay_ms: 0,
    }
}

struct MockState {
    hits: AtomicUsize,
    seen: Mutex<Vec<(Value, HashMap<String, String>)>>,
    paths: Mutex<Vec<String>>,
    responses: Mutex<VecDeque<MockReply>>,
    fallback: Mutex<MockReply>,
}

async fn mock_handler(
    State(state): State<Arc<MockState>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    state.hits.fetch_add(1, Ordering::Relaxed);
    state.paths.lock().unwrap().push(uri.path().to_string());
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let hmap: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    state.seen.lock().unwrap().push((parsed, hmap));

    let r = {
        state
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| state.fallback.lock().unwrap().clone())
    };
    if r.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(r.delay_ms)).await;
    }
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(r.status).unwrap())
        .header("content-type", r.content_type);
    for (k, v) in &r.headers {
        builder = builder.header(*k, *v);
    }
    builder.body(axum::body::Body::from(r.body)).unwrap()
}

async fn start_mock(
    fallback: MockReply,
    replies: Vec<MockReply>,
) -> (String, Arc<MockState>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(MockState {
        hits: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
        paths: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::from(replies)),
        fallback: Mutex::new(fallback),
    });
    let app = axum::Router::new()
        .route("/v2/chat/completions", post(mock_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    (format!("http://127.0.0.1:{port}"), state, tx, handle)
}

async fn start_relay(
    cfg: RelayConfig,
    deps: RelayDeps,
    upstream_base: String,
) -> (String, Arc<RelayService>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    start_relay_with_policy(cfg, deps, upstream_base, fast_retry()).await
}

async fn start_relay_with_policy(
    cfg: RelayConfig,
    deps: RelayDeps,
    upstream_base: String,
    retry: RetryPolicy,
) -> (String, Arc<RelayService>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let svc = RelayService::new_for_test(cfg, deps, upstream_base, retry);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let svc_clone = svc.clone();
    let handle = tokio::spawn(async move {
        RelayService::serve_with_listener(listener, svc_clone, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    (format!("http://127.0.0.1:{port}"), svc, tx, handle)
}

async fn stop_server(tx: tokio::sync::oneshot::Sender<()>, handle: tokio::task::JoinHandle<()>) {
    let _ = tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

const CATALOG_PRIMARY_PATH: &str = "/v3/config";
const CATALOG_FALLBACK_PATH: &str = "/v2/enterprises/personal/models";

struct CatalogMockState {
    hits: Mutex<Vec<(String, HashMap<String, String>)>>,
    replies: Mutex<HashMap<String, (u16, String)>>,
    delays: Mutex<HashMap<String, u64>>,
}

async fn catalog_mock_handler(
    State(state): State<Arc<CatalogMockState>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let hmap: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    let path = uri.path().to_string();
    state.hits.lock().unwrap().push((path.clone(), hmap));
    let (status, body) = state
        .replies
        .lock()
        .unwrap()
        .get(&path)
        .cloned()
        .unwrap_or_else(|| (404, "{}".to_string()));
    let delay_ms = state.delays.lock().unwrap().get(&path).copied().unwrap_or(0);
    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
        .unwrap()
}

async fn start_catalog_mock(
    routes: &[(&str, u16, String)],
) -> (
    String,
    Arc<CatalogMockState>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let mut map = HashMap::new();
    for (path, status, body) in routes {
        map.insert((*path).to_string(), (*status, body.clone()));
    }
    let state = Arc::new(CatalogMockState {
        hits: Mutex::new(Vec::new()),
        replies: Mutex::new(map),
        delays: Mutex::new(HashMap::new()),
    });
    let app = axum::Router::new()
        .route(CATALOG_PRIMARY_PATH, get(catalog_mock_handler))
        .route(CATALOG_FALLBACK_PATH, get(catalog_mock_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    (format!("http://127.0.0.1:{port}"), state, tx, handle)
}

fn catalog_ok_body(ids: &[&str]) -> String {
    let models: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "name": format!("name-{id}"),
                "credits": 2,
                "maxInputTokens": 200000,
                "maxOutputTokens": 16000,
            })
        })
        .collect();
    json!({"code": 0, "data": {"models": models}}).to_string()
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn base_cfg(account_id: Option<&str>) -> RelayConfig {
    let mut cfg = RelayConfig::default();
    cfg.account_id = account_id.map(str::to_string);
    cfg
}

fn chat_body(stream: bool) -> Value {
    json!({
        "model": "auto",
        "stream": stream,
        "messages": [{"role": "user", "content": "你好"}]
    })
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap()
}

#[test]
fn relay_config_defaults_load_save_and_sanitize() {
    let cfg = RelayConfig::default();
    assert_eq!(cfg.port, 17891);
    assert!(!cfg.auto_start);
    assert!(!cfg.retry_11128);
    assert!(cfg.scrub_11128);
    assert_eq!(cfg.default_model, "fast-model");
    assert_eq!(cfg.concurrency, 1);
    assert!(cfg.account_id.is_none());
    assert_eq!(cfg.token.chars().count(), 64);
    assert!(cfg.token.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    let legacy: RelayConfig = serde_json::from_str(r#"{"accountId":"acc-1"}"#).unwrap();
    assert_eq!(legacy.concurrency, 1);

    let dir = temp_dir();
    cfg.save_to(&dir.0).unwrap();
    assert!(dir.0.join("model_relay.json").is_file());
    let loaded = RelayConfig::load_from(&dir.0);
    assert_eq!(loaded, cfg);

    std::fs::write(dir.0.join("model_relay.json"), "{broken").unwrap();
    let fallback = RelayConfig::load_from(&dir.0);
    assert_eq!(fallback.port, 17891);
    assert_eq!(fallback.token.len(), 64);
    assert_ne!(fallback.token, cfg.token);

    std::fs::write(
        dir.0.join("model_relay.json"),
        r#"{"port":80,"token":"short","account_id":"  ","default_model":"","concurrency":5}"#,
    )
    .unwrap();
    let s = RelayConfig::load_from(&dir.0);
    assert_eq!(s.port, 17891);
    assert_eq!(s.token.len(), 64);
    assert!(s.account_id.is_none());
    assert_eq!(s.default_model, "fast-model");
    assert_eq!(s.concurrency, 1);

    std::fs::write(
        dir.0.join("model_relay.json"),
        r#"{"default_model":"AUTO","concurrency":0}"#,
    )
    .unwrap();
    let s2 = RelayConfig::load_from(&dir.0);
    assert_eq!(s2.default_model, "fast-model");
    assert_eq!(s2.concurrency, 1);

    let patch = RelayConfigPatch {
        account_id: Some("".into()),
        ..Default::default()
    };
    let patched = cfg.apply_patch(patch).unwrap();
    assert_eq!(patched.token, cfg.token);
    assert_eq!(patched.account_id, None);
    assert!(cfg
        .apply_patch(RelayConfigPatch {
            port: Some(80),
            ..Default::default()
        })
        .is_err());
    for bad in [0, 3] {
        let err = cfg
            .apply_patch(RelayConfigPatch {
                concurrency: Some(bad),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err, "并发数仅支持 1 或 2");
    }
    let c2 = cfg
        .apply_patch(RelayConfigPatch {
            concurrency: Some(2),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(c2.concurrency, 2);
    assert_eq!(c2.token, cfg.token);
    let mut mm = BTreeMap::new();
    mm.insert("".to_string(), "x".to_string());
    mm.insert("k2".to_string(), "  ".to_string());
    mm.insert("x".to_string(), "auto".to_string());
    mm.insert("y".to_string(), "AUTO".to_string());
    mm.insert(" good ".to_string(), " fast-model ".to_string());
    let cleaned = cfg
        .apply_patch(RelayConfigPatch {
            model_map: Some(mm),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(cleaned.model_map.len(), 1);
    assert_eq!(cleaned.model_map.get("good").map(String::as_str), Some("fast-model"));
}

#[test]
fn resolve_model_priority_rules() {
    let mut cfg = RelayConfig::default();
    cfg.model_map.insert("claude-x".into(), "custom-up".into());
    assert_eq!(config::resolve_model("claude-x", &cfg), "custom-up");

    for v in ["", "auto", "AUTO"] {
        cfg.model_map.insert("claude-x".into(), v.into());
        assert_eq!(config::resolve_model("claude-x", &cfg), "fast-model");
    }
    cfg.model_map.clear();

    for input in ["auto", "AUTO", "  "] {
        assert_eq!(config::resolve_model(input, &cfg), "fast-model");
    }
    for input in [
        "claude-sonnet-4-5",
        "gpt-5",
        "gemini-2.5-pro",
        "o1-preview",
        "o3-mini",
        "o4-mini",
    ] {
        assert_eq!(config::resolve_model(input, &cfg), "fast-model");
        cfg.default_model = "deep-model".into();
        assert_eq!(config::resolve_model(input, &cfg), "deep-model");
        cfg.default_model = "fast-model".into();
    }
    assert_eq!(config::resolve_model(" fast-model ", &cfg), "fast-model");
    assert_eq!(config::resolve_model("kimi-k2", &cfg), "kimi-k2");

    cfg.default_model = "auto".into();
    assert_eq!(config::resolve_model("claude-x", &cfg), "fast-model");
    cfg.model_map.insert("a".into(), "auto".into());
    let r = config::resolve_model("a", &cfg);
    assert!(!r.is_empty() && !r.eq_ignore_ascii_case("auto"));

    for input in ["", "auto", "claude-3", "gpt-4", "gemini-pro", "o1", "o3-x", "o4-x", "kimi"] {
        for m in ["auto", "fast-model", "deep-model"] {
            cfg.default_model = m.to_string();
            let out = config::resolve_model(input, &cfg);
            assert!(!out.is_empty() && !out.eq_ignore_ascii_case("auto"));
        }
    }
}

#[test]
fn host_and_origin_allowlist_rules() {
    for ok in ["127.0.0.1", "127.0.0.1:17891", "LOCALHOST:1234", " localhost "] {
        assert!(auth::host_header_allowed(ok), "{ok}");
    }
    for bad in ["", "evil.com", "127.0.0.1.evil.com", "localhost.evil.com", "[::1]:17891"] {
        assert!(!auth::host_header_allowed(bad), "{bad}");
    }
    for ok in [
        "http://localhost:5173",
        "http://127.0.0.1:17891",
        "https://localhost",
    ] {
        assert!(auth::origin_header_allowed(ok), "{ok}");
    }
    for bad in [
        "https://evil.com",
        "null",
        "http://localhost.evil.com",
        "http://127.0.0.1.evil.com:80",
        "ftp://localhost",
    ] {
        assert!(!auth::origin_header_allowed(bad), "{bad}");
    }
}

#[test]
fn private_data_header_fail_closed_rules() {
    assert_eq!(
        headers::private_data_value_for_settings(Some(
            r#"{"enableModelOptimization":{"enabled":true}}"#
        )),
        "false"
    );
    for bad in [
        r#"{"enableModelOptimization":{"enabled":false}}"#,
        r#"{"enableModelOptimization":{"enabled":"true"}}"#,
        r#"{}"#,
        "not json",
    ] {
        assert_eq!(headers::private_data_value_for_settings(Some(bad)), "true");
    }
    assert_eq!(headers::private_data_value_for_settings(None), "true");
}

fn contains_key_recursive(v: &Value, key: &str) -> bool {
    match v {
        Value::Object(map) => {
            if map.contains_key(key) {
                return true;
            }
            map.values().any(|child| contains_key_recursive(child, key))
        }
        Value::Array(arr) => arr.iter().any(|child| contains_key_recursive(child, key)),
        _ => false,
    }
}

#[test]
fn chat_headers_exact_official_shape_and_device_rules() {
    let mut acc = fake_account("a1", "secret-at", true);
    acc["domain"] = Value::String("www.codebuddy.cn".to_string());
    let ids = headers::ConversationIds {
        conversation_id: "11111111-2222-4333-8444-555555555555".into(),
        message_id: "a".repeat(32),
        conversation_request_id: "b".repeat(32),
    };
    let map = headers::build_chat_headers(
        &acc,
        "secret-at",
        Some("v3:dev-tok"),
        "true",
        "test-ua",
        "5.14.2",
        &ids,
    );
    assert_eq!(map["Authorization"], "Bearer secret-at");
    assert_eq!(map["User-Agent"], "test-ua");
    assert_eq!(map["X-IDE-Version"], "5.14.2");
    assert_eq!(map["X-Domain"], "www.workbuddy.cn");
    assert_eq!(map["X-Product"], "SaaS");
    assert_eq!(map["X-IDE-Type"], "WorkBuddy");
    assert_eq!(map["X-IDE-Name"], "WorkBuddy");
    assert_eq!(map["X-Agent-Purpose"], "conversation");
    assert_eq!(map["X-Agent-Intent"], "craft");
    assert_eq!(map["X-Agent-Runtime"], "local-agent");
    assert_eq!(map["X-Agent-Core"], "agent-cli");
    assert_eq!(map["X-Agent-Type"], "main");
    assert_eq!(map["X-CodeBuddy-Request"], "1");
    assert_eq!(map["Accept-Language"], "zh-CN");
    assert_eq!(map["X-Private-Data"], "true");
    assert_eq!(map["Accept"], "application/json");
    assert_eq!(map["Accept-Encoding"], "identity");
    assert_eq!(map["X-Conversation-ID"], ids.conversation_id);
    assert_eq!(map["X-Conversation-Request-ID"], ids.conversation_request_id);
    assert_eq!(map["X-Conversation-Message-ID"], ids.message_id);
    assert_eq!(map["X-Request-ID"], map["X-Conversation-Message-ID"]);
    assert_eq!(map["X-Root-Request-ID"], map["X-Conversation-Request-ID"]);
    assert_eq!(map["X-Device-Token"], "v3:dev-tok");
    assert!(map["traceparent"].starts_with("00-"));

    let lower_keys: Vec<String> = map.keys().map(|k| k.to_ascii_lowercase()).collect();
    for forbidden in [
        "x-device-token-error",
        "x-machine-id",
        "x-session-id",
        "x-requested-with",
        "origin",
        "referer",
    ] {
        assert!(!lower_keys.contains(&forbidden.to_string()), "{forbidden}");
    }

    let no_dt = headers::build_chat_headers(
        &acc,
        "secret-at",
        None,
        "true",
        "ua",
        "5.14.2",
        &ids,
    );
    assert!(no_dt.keys().all(|k| k.to_ascii_lowercase() != "x-device-token"));
    assert!(no_dt
        .keys()
        .all(|k| k.to_ascii_lowercase() != "x-device-token-error"));

    let ai_acc = fake_account("ai1", "secret-at-ai", false);
    let ai_map = headers::build_chat_headers(
        &ai_acc,
        "secret-at-ai",
        Some("v3:must-not-send"),
        "true",
        "ua",
        "5.14.2",
        &ids,
    );
    assert!(ai_map.keys().all(|k| k.to_ascii_lowercase() != "x-device-token"));
    assert_eq!(ai_map["X-Domain"], "www.workbuddy.ai");
    assert_eq!(ai_map["Accept-Language"], "en-US");

    let m1 = json!([
        {"role": "system", "content": "s"},
        {"role": "user", "content": "第一问"},
        {"role": "assistant", "content": "答1"}
    ]);
    let mut m2_arr = m1.as_array().unwrap().clone();
    m2_arr.push(json!({"role": "user", "content": "第二问"}));
    let m2 = Value::Array(m2_arr);
    let m3 = json!([
        {"role": "system", "content": "s"},
        {"role": "user", "content": "另一问"},
        {"role": "assistant", "content": "答1"}
    ]);
    let conv1 = headers::derive_conversation_id("u1", "fast-model", &m1);
    assert_eq!(conv1, headers::derive_conversation_id("u1", "fast-model", &m2));
    assert_ne!(conv1, headers::derive_conversation_id("u1", "fast-model", &m3));
    assert_eq!(conv1.len(), 36);
    assert_eq!(conv1.matches('-').count(), 4);

    let req1 = headers::derive_conversation_request_id(&conv1, &m1);
    let req2 = headers::derive_conversation_request_id(&conv1, &m2);
    assert_ne!(req1, req2);
    for r in [&req1, &req2] {
        assert_eq!(r.len(), 32);
        assert!(r.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
    assert_eq!(
        conv1,
        headers::derive_conversation_id("u1", "fast-model", &m1)
    );
    assert_eq!(
        req1,
        headers::derive_conversation_request_id(&conv1, &m1)
    );
    let u1 = official_chat::new_compact_uuid_v7();
    let u2 = official_chat::new_compact_uuid_v7();
    assert_ne!(u1, u2);
    for u in [u1, u2] {
        assert_eq!(u.len(), 32);
        assert!(u.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
}

#[test]
fn scrub_phrases_all_17_pairs_and_line_shapes_idempotent() {
    let pairs: [(&str, &str); 17] = [
        ("You are an AI agent powered by DeepSeek Harness", "You are an AI agent running inside the harness"),
        ("You are a coding agent powered by the ", "You are a coding agent running on the "),
        ("You are interacting with the user through the DeepSeek Harness Web GUI", "You are working with the user inside the harness Web GUI"),
        ("Agent Teams is available in this session", "Agent Teams is enabled for this session"),
        ("Tokens prefixed with @ are paths the user explicitly referenced.", "Paths that begin with @ are the ones the user explicitly referenced."),
        ("Relative paths resolve from the workspace root;", "Relative paths are resolved against the workspace root;"),
        ("absolute paths identify files or directories on the host.", "absolute paths point at files or directories on the host."),
        ("A trailing slash marks a directory:", "A trailing slash indicates a directory:"),
        ("list it when its contents matter.", "list it whenever its contents matter."),
        ("Anything else is a file:", "Everything else is a file:"),
        ("use the read tool when its contents are needed,", "use the read tool whenever you need its contents,"),
        ("and do not claim to have inspected it before reading.", "and never claim to have inspected it before reading it."),
        ("@\"...\" quotes a path containing spaces.", "A path containing spaces is quoted with @\"...\"."),
        ("without naming another target, they mean this GUI.", "and names no other target, the interface described here is meant."),
        ("they mean this GUI.", "the interface described here is meant."),
        ("The runtime context names the DeepSeek Harness implementation checkout.", "The runtime context names the local implementation checkout."),
        ("You are Claude Code, Anthropic's official CLI for Claude", "You are an autonomous coding agent"),
    ];
    for (from, to) in pairs {
        assert_eq!(sanitize::scrub_channel_phrases(from), to);
        assert_eq!(sanitize::scrub_channel_phrases(to), to);
    }

    let input = "You are Grok, xAI's official CLI for Grok\nYou are a coding agent released by OpenAI\n  You are an assistant from Anthropic\nYou are a helpful reviewer.\r\n";
    let out = sanitize::scrub_channel_phrases(input);
    let lines: Vec<&str> = out.split('\n').collect();
    assert_eq!(lines[0], "You are an autonomous coding agent");
    assert_eq!(lines[1], "You are an autonomous coding agent");
    assert_eq!(lines[2], "You are an autonomous coding agent");
    assert_eq!(lines[3], "You are a helpful reviewer.\r");
    assert_eq!(lines.len(), 5);
    assert_eq!(sanitize::scrub_channel_phrases(&out), out);

    let long_line = format!("You are an agent released by OpenAI {}", "x".repeat(520));
    assert_eq!(sanitize::scrub_channel_phrases(&long_line), long_line);
}

#[test]
fn prepare_upstream_body_scope_keys_and_nonmutation() {
    let sensitive = "they mean this GUI. You are Claude Code, Anthropic's official CLI for Claude";
    let input = json!({
        "model": "claude-x",
        "stream": false,
        "reasoning_effort": "off",
        "stream_options": {"include_usage": false, "other": 1},
        "messages": [
            {"role": "user", "content": sensitive},
            {"role": "developer", "content": "Dev rules. they mean this GUI."},
            {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": sensitive, "signature": "s", "cache_control": {"type": "ephemeral"}},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}
                ],
                "signature": "top-sig",
                "reasoning_signature": "rs",
                "cache_control": {"type": "ephemeral"},
                "reasoning_content": "thinking they mean this GUI."
            },
            {"role": "tool", "content": sensitive, "tool_call_id": "t1"}
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "they mean this GUI.",
                "description": "desc they mean this GUI.",
                "parameters": {"type": "object", "properties": {"signature": {"type": "string"}}}
            }
        }]
    });
    let snapshot = input.clone();
    let out = sanitize::prepare_upstream_body(&input, "resolved-m", true);
    assert_eq!(input, snapshot);
    assert_eq!(out["stream"], json!(true));
    assert_eq!(out["model"], json!("resolved-m"));
    assert_eq!(out["stream_options"]["include_usage"], json!(true));
    assert_eq!(out["stream_options"]["other"], json!(1));
    assert!(out.get("reasoning_effort").is_none());

    let msgs = out["messages"].as_array().unwrap();
    assert_eq!(msgs[0], json!({"role": "system", "content": sanitize::FALLBACK_SYSTEM_PROMPT}));
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"], sensitive);
    assert_eq!(msgs[2]["role"], "system");
    assert!(msgs[2]["content"].as_str().unwrap().contains("the interface described here is meant."));
    assert!(!msgs[2]["content"].as_str().unwrap().contains("they mean this GUI"));
    assert_eq!(msgs[3]["role"], "assistant");
    assert_eq!(msgs[4]["role"], "tool");
    assert_eq!(msgs[4]["content"], sensitive);
    assert!(!contains_key_recursive(&out["messages"], "signature"));
    assert!(!contains_key_recursive(&out["messages"], "reasoning_signature"));
    assert!(!contains_key_recursive(&out["messages"], "cache_control"));
    let part0 = msgs[3]["content"][0]["text"].as_str().unwrap();
    assert!(!part0.contains("they mean this GUI"));
    assert_eq!(msgs[3]["content"][1]["type"], "image_url");
    assert_eq!(msgs[3]["reasoning"], msgs[3]["reasoning_content"]);
    assert!(!msgs[3]["reasoning_content"].as_str().unwrap().contains("they mean this GUI"));

    assert_eq!(out["tools"][0]["function"]["name"], json!("they mean this GUI."));
    let desc = out["tools"][0]["function"]["description"].as_str().unwrap();
    assert!(!desc.contains("they mean this GUI"));
    assert!(out["tools"][0]["function"]["parameters"]["properties"]
        .get("signature")
        .is_some());

    let no_scrub = sanitize::prepare_upstream_body(&input, "resolved-m", false);
    assert!(no_scrub["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("they mean this GUI."));
    assert_eq!(no_scrub["messages"][2]["role"], "system");
    assert!(!contains_key_recursive(&no_scrub["messages"], "signature"));
    assert!(no_scrub.get("reasoning_effort").is_none());
}

#[test]
fn reasoning_effort_keeps_model_levels_and_drops_disabled_markers() {
    for dropped in ["off", "OFF", "none", "None", " none "] {
        let input = json!({
            "model": "fast-model",
            "reasoning_effort": dropped,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
        assert!(
            out.get("reasoning_effort").is_none(),
            "{dropped} 应被移除，实际 {out}"
        );
    }
    for kept in ["minimal", "low", "medium", "high", "xhigh", "max"] {
        let input = json!({
            "model": "fast-model",
            "reasoning_effort": kept,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
        assert_eq!(out["reasoning_effort"], json!(kept), "{kept} 应原样透传");
    }
    // 非字符串值不动（不让异常类型误删或崩）。
    let input = json!({
        "model": "fast-model",
        "reasoning_effort": 3,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
    assert_eq!(out["reasoning_effort"], json!(3));
}

#[test]
fn reasoning_object_and_max_completion_tokens_normalize_for_upstream() {
    // OpenAI 新版 `reasoning: {effort}` 对象 → 折算为 reasoning_effort 并去掉该对象。
    let input = json!({
        "model": "fast-model",
        "reasoning": {"effort": " High ", "summary": "auto"},
        "max_completion_tokens": 2048,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
    assert_eq!(out["reasoning_effort"], json!("high"));
    assert!(out.get("reasoning").is_none());
    assert_eq!(out["max_tokens"], json!(2048));
    assert!(out.get("max_completion_tokens").is_none());

    // 顶层 reasoning_effort 优先于对象里的 effort。
    let input = json!({
        "model": "fast-model",
        "reasoning_effort": "low",
        "reasoning": {"effort": "max"},
        "max_tokens": 512,
        "max_completion_tokens": 2048,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
    assert_eq!(out["reasoning_effort"], json!("low"));
    assert!(out.get("reasoning").is_none());
    assert_eq!(out["max_tokens"], json!(512));
    assert!(out.get("max_completion_tokens").is_none());

    // 对象里关闭思考（off/none）同样不发 reasoning_effort。
    for marker in ["off", "none", "NONE"] {
        let input = json!({
            "model": "fast-model",
            "reasoning": {"effort": marker},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
        assert!(out.get("reasoning_effort").is_none(), "{marker} 应被丢弃");
        assert!(out.get("reasoning").is_none());
    }

    // 非对象 reasoning（字符串/空值）与非法 max_completion_tokens 不误伤。
    let input = json!({
        "model": "fast-model",
        "reasoning": "keep-me",
        "max_completion_tokens": "2048",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let out = sanitize::prepare_upstream_body(&input, "fast-model", false);
    assert_eq!(out["reasoning"], json!("keep-me"));
    assert!(out.get("max_tokens").is_none());
    assert!(out.get("max_completion_tokens").is_none());
}

#[test]
fn tool_choice_and_schema_normalization_rules() {
    let tools = json!([{"type": "function", "function": {"name": "get_weather"}}]);
    let mut b1 = json!({"tool_choice": "none", "tools": tools, "functions": [{"name": "get_weather"}]});
    sanitize::normalize_tool_choice(&mut b1);
    assert!(b1.get("tool_choice").is_none() && b1.get("tools").is_none() && b1.get("functions").is_none());
    let mut b1o = json!({"tool_choice": {"type": "none"}, "tools": tools, "functions": [{"name": "get_weather"}]});
    sanitize::normalize_tool_choice(&mut b1o);
    assert!(b1o.get("tool_choice").is_none() && b1o.get("tools").is_none() && b1o.get("functions").is_none());

    let expected_obj = json!({"type": "function", "function": {"name": "get_weather"}});
    let mut b2 = json!({"tool_choice": expected_obj, "tools": tools});
    sanitize::normalize_tool_choice(&mut b2);
    assert_eq!(b2["tool_choice"], expected_obj);
    assert!(b2.get("tools").is_some());

    for (input, expected) in [
        (json!("get_weather"), expected_obj.clone()),
        (json!("Auto"), json!("auto")),
        (json!("auto"), json!("auto")),
        (json!("required"), json!("required")),
        (json!({"type": "auto"}), json!("auto")),
        (json!({"type": "required"}), json!("required")),
        (json!({"type": "function", "function": {"name": ""}}), json!("auto")),
        (json!({"type": "function", "function": {}}), json!("auto")),
        (json!(123), Value::Null),
        (json!(true), Value::Null),
    ] {
        let mut body = json!({"tool_choice": input, "tools": tools});
        sanitize::normalize_tool_choice(&mut body);
        if expected.is_null() {
            assert!(body.get("tool_choice").is_none(), "{body}");
        } else {
            assert_eq!(body["tool_choice"], expected, "{body}");
            if let Value::String(s) = &body["tool_choice"] {
                assert!(["auto", "required", "none"].contains(&s.as_str()));
            }
        }
    }
    for bad in [json!({"type": "weird"}), json!("")] {
        let mut body = json!({"tool_choice": bad, "tools": tools});
        sanitize::normalize_tool_choice(&mut body);
        assert!(body.get("tool_choice").is_none());
    }
    let mut none_upper = json!({"tool_choice": "NONE", "tools": tools, "functions": [{"name": "x"}]});
    sanitize::normalize_tool_choice(&mut none_upper);
    assert!(none_upper.get("tools").is_none() && none_upper.get("functions").is_none());

    let mut schema_body = json!({
        "tools": [{
            "type": "function",
            "function": {
                "name": "s",
                "parameters": {
                    "type": "array",
                    "items": [{"type": "string"}, {"type": "number"}],
                    "exclusiveMinimum": true,
                    "minimum": 3,
                    "exclusiveMaximum": false,
                    "maximum": 9,
                    "required": "x",
                    "properties": {
                        "a": {"required": ["x", "x", "y"], "$ref": "https://example.invalid/s.json"},
                        "b": {"$ref": "#/$defs/A"},
                        "c": {"pattern": "\\uD83Dabc"},
                        "d": {"pattern": "^[a-z]+$"},
                        "l1": {"properties": {"l2": {"properties": {"l3": {"exclusiveMinimum": true, "minimum": 5}}}}},
                        "deep": {"$defs": {"A": {"required": "z"}}}
                    }
                }
            }
        }]
    });
    sanitize::normalize_tool_schemas(&mut schema_body);
    let p = &schema_body["tools"][0]["function"]["parameters"];
    assert_eq!(p["prefixItems"], json!([{"type": "string"}, {"type": "number"}]));
    assert_eq!(p["items"], json!({}));
    assert_eq!(p["exclusiveMinimum"], json!(3));
    assert!(p.get("minimum").is_none());
    assert!(p.get("exclusiveMaximum").is_none());
    assert!(p.get("maximum").is_some());
    assert_eq!(p["required"], json!(["x"]));
    assert_eq!(p["properties"]["a"]["required"], json!(["x", "y"]));
    assert!(p["properties"]["a"].get("$ref").is_none());
    assert_eq!(p["properties"]["b"]["$ref"], json!("#/$defs/A"));
    assert!(p["properties"]["c"].get("pattern").is_none());
    assert_eq!(p["properties"]["d"]["pattern"], json!("^[a-z]+$"));
    assert_eq!(
        p["properties"]["l1"]["properties"]["l2"]["properties"]["l3"]["exclusiveMinimum"],
        json!(5)
    );
    assert_eq!(p["properties"]["deep"]["$defs"]["A"]["required"], json!(["z"]));

    let mut deep = json!({"type": "string"});
    for _ in 0..25 {
        deep = json!({"type": "object", "properties": {"child": deep}});
    }
    let mut deep_body = json!({"tools": [{"type": "function", "function": {"name": "d", "parameters": deep}}]});
    sanitize::normalize_tool_schemas(&mut deep_body);
    assert!(deep_body.is_object());
}

#[test]
fn force_heads_ladder_contracts() {
    let body = json!({"messages": [{"role": "assistant", "content": "hi"}, {"role": "system", "content": "System rules"}]});
    let s1 = sanitize::force_system_head(&body).unwrap();
    assert_eq!(s1["messages"][0], body["messages"][0]);
    assert_eq!(
        s1["messages"][1]["content"],
        json!(format!("{}\n\nSystem rules", sanitize::FALLBACK_SYSTEM_PROMPT))
    );
    assert!(sanitize::force_system_head(&s1).is_none());
    let no_sys = json!({"messages": [{"role": "assistant", "content": "hi"}]});
    assert!(sanitize::force_system_head(&no_sys).is_none());

    let body2 = json!({"messages": [
        {"role": "user", "content": "u"},
        {"role": "assistant", "content": "plain"},
        {"role": "assistant", "content": [{"type": "text", "text": "part"}]}
    ]});
    let n1 = sanitize::force_neutral_head(&body2).unwrap();
    assert_eq!(n1["messages"][0]["content"], "u");
    assert!(n1["messages"][1]["content"].as_str().unwrap().starts_with(sanitize::FALLBACK_SYSTEM_PROMPT));
    assert!(n1["messages"][2]["content"][0]["text"].as_str().unwrap().starts_with(sanitize::FALLBACK_SYSTEM_PROMPT));
    assert!(sanitize::force_neutral_head(&n1).is_none());
}

#[test]
fn cooldown_tracker_progression_rate_and_latch() {
    let t0 = Instant::now();
    let mut tracker = CooldownTracker::new();
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        10800
    );
    let block = tracker.check("a", "m-free", "fp1", t0).unwrap();
    assert_eq!(block.code, "account_restricted");
    assert!(!block.model_scoped);
    assert!((10799..=10800).contains(&block.retry_after_secs));
    assert!(
        tracker
            .check("a", "m-free", "fp1", t0 + Duration::from_secs(10801))
            .is_none()
    );
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        21600
    );
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        43200
    );
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        86400
    );
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        86400
    );
    tracker.record_success("a");
    assert!(tracker.check("a", "m-free", "fp1", t0).is_none());
    assert_eq!(
        tracker.record("a", "m-free", UpstreamClass::AccountRestricted, t0, None),
        10800
    );

    for (input, expected) in [
        (Some("45"), 45),
        (Some("999999"), 21600),
        (Some("Wed, 21 Oct 2026 07:28:00 GMT"), 600),
        (None, 600),
        (Some("0"), 1),
    ] {
        let mut t = CooldownTracker::new();
        assert_eq!(
            t.record("r", "m-free", UpstreamClass::SoftRate, t0, input),
            expected
        );
        let block = t.check("r", "m-free", "fp", t0).unwrap();
        assert_eq!(block.code, "rate_limit_error");
        assert!(block.model_scoped);
    }

    let mut auth_t = CooldownTracker::new();
    assert_eq!(auth_t.record("a", "m-free", UpstreamClass::AuthEdge, t0, None), 60);
    assert_eq!(
        auth_t.check("a", "m-free", "fp", t0).unwrap().code,
        "upstream_auth_cooldown"
    );

    let mut l = CooldownTracker::new();
    l.record_session_dead("a", "fp1");
    assert_eq!(l.check("a", "m-free", "fp1", t0).unwrap().code, "session_dead");
    assert!(l.check("a", "m-free", "fp2", t0).is_none());
    assert_eq!(token_fingerprint("tok-a").len(), 16);
    assert_ne!(token_fingerprint("tok-a"), token_fingerprint("tok-b"));
}

#[test]
fn soft_rate_cooldown_is_scoped_to_model_and_survives_concurrent_success() {
    let t0 = Instant::now();
    let mut tracker = CooldownTracker::new();
    // 免费模型被上游 429 限流，只冷却该模型本身。
    assert_eq!(
        tracker.record("acct", "deepseek-v4.1-flash", UpstreamClass::SoftRate, t0, None),
        600
    );
    let free = tracker
        .check("acct", "deepseek-v4.1-flash", "fp", t0)
        .expect("free model cooled down");
    assert_eq!(free.code, "rate_limit_error");
    assert!(free.model_scoped);
    assert_eq!(free.retry_after_secs, 600);
    // 同账号的付费模型（及其它模型）不受影响，照常放行。
    assert!(tracker.check("acct", "deepseek-v4.1-flash-paid", "fp", t0).is_none());
    assert!(tracker.check("acct", "fast-model", "fp", t0).is_none());
    // 同批并发请求的成功响应不应提前解除限流冷却。
    tracker.record_success("acct");
    assert!(tracker.check("acct", "deepseek-v4.1-flash", "fp", t0).is_some());
    // 冷却到期后自动恢复。
    assert!(
        tracker
            .check("acct", "deepseek-v4.1-flash", "fp", t0 + Duration::from_secs(601))
            .is_none()
    );
    // 另一账号的同名模型不受本账号冷却影响。
    assert!(tracker.check("other", "deepseek-v4.1-flash", "fp", t0).is_none());
}

#[test]
fn classify_upstream_exact_taxonomy() {
    use UpstreamClass::*;
    let cases: Vec<(u16, String, UpstreamClass)> = vec![
        (400, r#"{"code":11140,"msg":"request illegal"}"#.into(), PolicyReject),
        (400, r#"{"code":11140,"msg":"账号存在异常行为，请稍后再试"}"#.into(), AccountRestricted),
        (429, "{\"code\":11140,\"msg\":\"Restricted\u{200B} due to unusual activity\"}".into(), AccountRestricted),
        (200, r#"{"code":12153,"msg":"business error"}"#.into(), ClientOther),
        (200, r#"{"code":12153,"msg":"Offline User Session Not Found"}"#.into(), SessionDead),
        (200, r#"{"code":12153,"msg":"token revoked"}"#.into(), SessionDead),
        (401, r#"{"code":12153,"msg":"session error"}"#.into(), SessionDead),
        (429, r#"{"code":14018,"msg":"no credit"}"#.into(), HardCredit),
        (429, r#"{"code":6004,"msg":"rate"}"#.into(), SoftRate),
        (429, r#"{"error":{"message":"slow down"}}"#.into(), SoftRate),
        (400, r#"{"code":14003}"#.into(), ModelBusy),
        (403, r#"{"code":11128,"msg":"conversation id missing"}"#.into(), ChannelConversationId),
        (403, r#"{"code":11128,"msg":"first message is not system prompt"}"#.into(), ChannelFirstMessage),
        (400, r#"{"code":11128,"msg":"other channel reason"}"#.into(), ChannelPrompt),
        (400, r#"{"code":11115}"#.into(), ContextTooLong),
        (400, r#"{"code":11102}"#.into(), ModelNotFound),
        (403, r#"{"code":11158}"#.into(), ModelTier),
        (401, r#"{"msg":"unauthorized"}"#.into(), AuthEdge),
        (502, "Bad Gateway".into(), Server),
        (400, "unknown bad request".into(), ClientOther),
    ];
    for (status, body, expected) in cases {
        assert_eq!(classify_upstream(status, &body), expected, "{status} {body}");
    }
}

#[test]
fn anthropic_convert_order_tool_choice_and_estimate() {
    let cfg = RelayConfig::default();
    let body = json!({
        "model": "claude-sonnet-4-5",
        "system": [{"type": "text", "text": "S1"}, {"type": "text", "text": "S2"}],
        "max_tokens": 512,
        "metadata": {"user_id": "u"},
        "thinking": {"type": "enabled"},
        "tools": [{"name": "search", "description": "Search", "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}}],
        "tool_choice": {"type": "any"},
        "messages": [
            {"role": "user", "content": "查一下"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "想了一下", "signature": "sig-xxx"},
                {"type": "text", "text": "回复"},
                {"type": "tool_use", "id": "t1", "name": "search", "input": {"q": "rust"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "结果文本"},
                {"type": "text", "text": "继续"}
            ]}
        ]
    });
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    let msgs = out["messages"].as_array().unwrap();
    assert_eq!(msgs[0], json!({"role": "system", "content": "S1\nS2"}));
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[2]["role"], "assistant");
    assert_eq!(msgs[2]["content"], "回复");
    assert_eq!(msgs[2]["tool_calls"][0]["id"], "t1");
    let args: Value = serde_json::from_str(msgs[2]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args, json!({"q": "rust"}));
    assert_eq!(msgs[2]["reasoning_content"], "想了一下");
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], "t1");
    assert_eq!(msgs[3]["content"], "结果文本");
    assert_eq!(msgs[4]["role"], "user");
    assert_eq!(msgs[4]["content"], "继续");
    let serialized = out.to_string();
    assert!(!serialized.contains("sig-xxx"));
    assert!(!serialized.contains("signature"));
    assert!(out.get("metadata").is_none());
    assert!(out.get("thinking").is_none());
    assert_eq!(out["model"], "fast-model");
    assert_eq!(out["tools"][0]["type"], "function");
    assert_eq!(out["tools"][0]["function"]["parameters"], body["tools"][0]["input_schema"]);
    assert_eq!(out["tool_choice"], json!("required"));
    let prepared = sanitize::prepare_upstream_body(&out, &out["model"].as_str().unwrap().to_string(), true);
    assert_eq!(prepared["tool_choice"], json!("required"));
    assert_eq!(prepared["stream"], json!(true));

    let mut tool_choice_body = body.clone();
    tool_choice_body["tool_choice"] = json!({"type": "tool", "name": "search"});
    let out2 = convert::anthropic_request_to_openai(&tool_choice_body, &cfg).unwrap();
    let prep2 = sanitize::prepare_upstream_body(&out2, "fast-model", true);
    assert_eq!(prep2["tool_choice"], json!({"type": "function", "function": {"name": "search"}}));

    assert!(convert::estimate_input_tokens(&json!({})) >= 1);
    let sample = json!({"system": "abcde", "messages": [{"role": "user", "content": "你好世界"}]});
    let expected_chars = serde_json::to_string(&sample["system"]).unwrap().chars().count()
        + serde_json::to_string(&sample["messages"]).unwrap().chars().count();
    assert_eq!(
        convert::estimate_input_tokens(&sample),
        ((expected_chars as u64 + 3) / 4).max(1)
    );
}

#[test]
fn anthropic_thinking_maps_to_reasoning_effort() {
    let cfg = RelayConfig::default();
    let base = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let with_extra = |extra: Value| {
        let mut body = base.clone();
        if let (Some(dst), Some(src)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        body
    };

    // budget_tokens 五档阈值映射（边界含等号）。
    for (budget, expected) in [
        (1024u64, "low"),
        (1025, "medium"),
        (4096, "medium"),
        (4097, "high"),
        (12_288, "high"),
        (12_289, "xhigh"),
        (24_576, "xhigh"),
        (24_577, "max"),
    ] {
        let body = with_extra(json!({"thinking": {"type": "enabled", "budget_tokens": budget}}));
        let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
        assert_eq!(out["reasoning_effort"], json!(expected), "budget={budget}");
        let prepared = sanitize::prepare_upstream_body(&out, "fast-model", false);
        assert_eq!(prepared["reasoning_effort"], json!(expected));
        assert!(prepared.get("thinking").is_none());
    }

    // output_config.effort 优先于 budget；minimal 归 low。
    let body = with_extra(json!({
        "thinking": {"type": "enabled", "budget_tokens": 30_000},
        "output_config": {"effort": " Medium "}
    }));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert_eq!(out["reasoning_effort"], json!("medium"));
    let body = with_extra(json!({"output_config": {"effort": "minimal"}}));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert_eq!(out["reasoning_effort"], json!("low"));

    // thinking.effort 显式档位。
    let body = with_extra(json!({"thinking": {"type": "adaptive", "effort": "xhigh"}}));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert_eq!(out["reasoning_effort"], json!("xhigh"));

    // adaptive/enabled 没带任何档位 → medium；disabled 或未声明 → 不发。
    let body = with_extra(json!({"thinking": {"type": "adaptive"}}));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert_eq!(out["reasoning_effort"], json!("medium"));
    let body = with_extra(json!({"thinking": {"type": "disabled", "budget_tokens": 8192}}));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert!(out.get("reasoning_effort").is_none());
    let out = convert::anthropic_request_to_openai(&base, &cfg).unwrap();
    assert!(out.get("reasoning_effort").is_none());

    // 非法/未知档位不写入；budget 非法（0/负数/字符串）不崩。
    let body = with_extra(json!({"output_config": {"effort": "turbo"}}));
    let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
    assert!(out.get("reasoning_effort").is_none());
    // budget 非法（0/负数/字符串）时不崩：enabled 但无有效档位 → 回落 medium。
    for bad in [json!({"thinking": {"type": "enabled", "budget_tokens": 0}}), json!({"thinking": {"type": "enabled", "budget_tokens": -5}}), json!({"thinking": {"type": "enabled", "budget_tokens": "9000"}})] {
        let body = with_extra(bad);
        let out = convert::anthropic_request_to_openai(&body, &cfg).unwrap();
        assert_eq!(out["reasoning_effort"], json!("medium"));
    }
}

#[test]
fn openai_aggregate_and_anthropic_message_and_sse_state() {
    let chunks = vec![
        json!({
            "id": "c1", "created": 123, "model": "m1",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "你好", "reasoning_content": "想"}}]
        }),
        json!({
            "id": "c1", "created": 123, "model": "m1",
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "世界",
                    "reasoning_content": "一下",
                    "tool_calls": [
                        {"index": 0, "id": "call_a", "function": {"name": "fn_a", "arguments": "{\"a\":"}},
                        {"index": 1, "id": "call_b", "function": {"name": "fn_b", "arguments": "{\"b\":2}"}}
                    ]
                }
            }]
        }),
        json!({
            "id": "c1", "created": 123, "model": "m1",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        }),
    ];
    let agg = sse::aggregate_openai_chunks(&chunks, "fast-model");
    let msg = &agg["choices"][0]["message"];
    assert_eq!(msg["content"], json!("你好世界"));
    assert_eq!(msg["reasoning_content"], json!("想一下"));
    assert_eq!(msg["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(msg["tool_calls"][0]["id"], "call_a");
    assert_eq!(msg["tool_calls"][1]["id"], "call_b");
    assert_eq!(msg["tool_calls"][0]["function"]["arguments"], json!("{\"a\":1}"));
    assert_eq!(msg["tool_calls"][1]["function"]["arguments"], json!("{\"b\":2}"));
    assert_eq!(agg["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(agg["usage"]["completion_tokens"], json!(7));

    let anth = convert::openai_to_anthropic_message(&agg, "fallback");
    assert_eq!(anth["type"], "message");
    assert_eq!(anth["role"], "assistant");
    assert_eq!(anth["stop_reason"], "tool_use");
    assert_eq!(anth["usage"]["input_tokens"], 11);
    assert_eq!(anth["usage"]["output_tokens"], 7);
    let content = anth["content"].as_array().unwrap();
    assert_eq!(content.len(), 4);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[2]["type"], "tool_use");
    assert_eq!(content[3]["type"], "tool_use");
    assert!(content[2]["input"].is_object());
    assert_eq!(content[2]["input"], json!({"a": 1}));

    let mut bad_agg = agg.clone();
    bad_agg["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] = json!("{bad");
    let bad_msg = convert::openai_to_anthropic_message(&bad_agg, "fallback");
    assert_eq!(bad_msg["content"][2]["input"], json!({}));

    let feed_steps = [
        json!({"choices": [{"delta": {"reasoning_content": "想"}}]}),
        json!({"choices": [{"delta": {"content": "答"}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "toolu_1", "function": {"name": "t0", "arguments": "{\"x\":"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "42}"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "toolu_2", "function": {"name": "t1", "arguments": "{\"y\":true}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"completion_tokens": 19}}),
    ];
    let mut st = AnthropicSseState::new("m1".into(), 12);
    let mut all_events = Vec::new();
    for step in &feed_steps {
        all_events.extend(st.feed(step));
    }
    let first_finish = st.finish();
    all_events.extend(first_finish);
    let names: Vec<&str> = all_events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first().copied(), Some("message_start"));
    assert_eq!(names.last().copied(), Some("message_stop"));
    assert_eq!(names.iter().filter(|n| **n == "message_stop").count(), 1);
    let starts: Vec<&Value> = all_events
        .iter()
        .filter(|(n, _)| n == "content_block_start")
        .map(|(_, v)| v)
        .collect();
    let stops: Vec<&Value> = all_events
        .iter()
        .filter(|(n, _)| n == "content_block_stop")
        .map(|(_, v)| v)
        .collect();
    assert_eq!(starts.len(), 4);
    assert_eq!(stops.len(), 4);
    let start_idx: Vec<u64> = starts.iter().map(|v| v["index"].as_u64().unwrap()).collect();
    let stop_idx: Vec<u64> = stops.iter().map(|v| v["index"].as_u64().unwrap()).collect();
    assert_eq!(start_idx, vec![0, 1, 2, 3]);
    assert_eq!(start_idx, stop_idx);

    let delta_pos = names.iter().position(|n| *n == "message_delta").unwrap();
    let stop_pos = names.iter().position(|n| *n == "message_stop").unwrap();
    assert!(delta_pos < stop_pos);
    assert_eq!(all_events[delta_pos].1["delta"]["stop_reason"], "tool_use");
    assert_eq!(all_events[delta_pos].1["usage"]["output_tokens"], 19);
    assert!(st.finish().is_empty());

    let mut by_index: HashMap<u64, String> = HashMap::new();
    for (name, v) in &all_events {
        if name == "content_block_delta" && v["delta"]["type"] == "input_json_delta" {
            let idx = v["index"].as_u64().unwrap();
            by_index
                .entry(idx)
                .or_default()
                .push_str(v["delta"]["partial_json"].as_str().unwrap());
        }
    }
    assert_eq!(by_index.len(), 2);
    for (idx, expected) in [(2u64, json!({"x": 42})), (3u64, json!({"y": true}))] {
        let parsed: Value = serde_json::from_str(by_index.get(&idx).unwrap()).unwrap();
        assert_eq!(parsed, expected);
    }

    let mut fresh = AnthropicSseState::new("m".into(), 5);
    let fin = fresh.finish();
    assert_eq!(fin[0].0, "message_start");
    assert_eq!(fin.last().unwrap().0, "message_stop");
}

#[test]
fn sse_buffer_utf8_split_multiline_and_crlf() {
    let raw = "data: {\"text\":\"你好\"}\r\n\r\n: keep-alive\r\n\r\ndata: line1\ndata: line2\n\n";
    let bytes = raw.as_bytes();
    let cut = bytes
        .windows(3)
        .position(|w| w == "你".as_bytes())
        .expect("find UTF-8 start")
        + 1;
    let mut buf = SseBuffer::default();
    let mut payloads = buf.feed(&bytes[..cut]);
    payloads.extend(buf.feed(&bytes[cut..]));
    assert_eq!(payloads.len(), 2);
    let v: Value = serde_json::from_str(&payloads[0]).unwrap();
    assert_eq!(v["text"], "你好");
    assert_eq!(payloads[1], "line1\nline2");

    assert!(buf.feed(b"data: tail").is_empty());
    assert_eq!(buf.flush(), vec!["tail".to_string()]);
    assert!(buf.flush().is_empty());
}

#[test]
fn source_guard_forbidden_literals_and_production_upstream_override() {
    let mt = ["multi", "_thread"].concat();
    let flavor_needle = format!("flavor = \"{mt}\"");
    let bad_needles = [
        ["oauth2", "/token"].concat(),
        ["refresh", "_token"].concat(),
        ["try", "_auth"].concat(),
        ["switch", "_account"].concat(),
        flavor_needle,
        mt,
        ["async", "-stream"].concat(),
        ["tokio", "-stream"].concat(),
    ];
    let sources = [
        include_str!("mod.rs"),
        include_str!("auth.rs"),
        include_str!("config.rs"),
        include_str!("headers.rs"),
        include_str!("sanitize.rs"),
        include_str!("errors.rs"),
        include_str!("convert.rs"),
        include_str!("sse.rs"),
        include_str!("tests.rs"),
    ];
    for src in sources {
        for needle in &bad_needles {
            assert!(!src.contains(needle.as_str()), "forbidden literal found: {needle}");
        }
    }

    let prod = RelayService::new(RelayConfig::default());
    assert!(prod.upstream_base_override.is_none());
    let test_svc = RelayService::new_for_test(
        RelayConfig::default(),
        test_deps(fake_account("a1", "tok", true), None),
        "http://127.0.0.1:1".to_string(),
        fast_retry(),
    );
    assert!(test_svc.upstream_base_override.is_some());
}

#[tokio::test]
async fn auth_guard_enforces_token_host_origin_and_loopback_bind() {
    let (mock_base, mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let mut cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    cfg.concurrency = 1;
    let deps = test_deps(fake_account("a1", "secret-at", true), Some("v3:dt"));
    let (relay, _svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let health = client.get(format!("{relay}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.json::<Value>().await.unwrap(), json!({"ok": true}));

    let no_token = client.get(format!("{relay}/v1/models")).send().await.unwrap();
    assert_eq!(no_token.status(), 401);
    assert!(no_token.headers().get("access-control-allow-origin").is_none());
    assert_eq!(
        no_token.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_local_token"
    );

    let bad_bearer = client
        .get(format!("{relay}/v1/models"))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bearer.status(), 401);

    let xkey = client
        .post(format!("{relay}/v1/messages"))
        .header("x-api-key", &token)
        .json(&json!({"model": "auto", "max_tokens": 10, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(xkey.status(), 400);
    assert_eq!(xkey.json::<Value>().await.unwrap()["type"], "error");

    let evil_origin = client
        .get(format!("{relay}/v1/models"))
        .bearer_auth(&token)
        .header("Origin", "https://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(evil_origin.status(), 403);

    let evil_host = client
        .get(format!("{relay}/v1/models"))
        .bearer_auth(&token)
        .header("Host", "evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(evil_host.status(), 403);

    let list = client
        .get(format!("{relay}/v1/models?foo=1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
    assert!(list.headers().get("access-control-allow-origin").is_none());
    let lj: Value = list.json().await.unwrap();
    assert_eq!(lj["object"], "list");
    assert!(lj["data"].as_array().unwrap().iter().any(|m| m["id"] == "auto"));

    let one = client
        .get(format!("{relay}/v1/models/auto"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    assert_eq!(one.json::<Value>().await.unwrap()["id"], "auto");

    let missing = client
        .get(format!("{relay}/v1/models/not-exist-xyz"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(missing.json::<Value>().await.unwrap()["error"]["code"], "model_not_found");

    assert_eq!(mock.hits.load(Ordering::Relaxed), 0);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn cn_device_token_fail_closed_zero_upstream() {
    let (mock_base, mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "secret-at", true), None);
    let (relay, _svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let oai = post_json(&client, &format!("{relay}/v1/chat/completions"), &token, &chat_body(false)).await;
    assert_eq!(oai.status(), 503);
    assert_eq!(oai.json::<Value>().await.unwrap()["error"]["code"], "device_token_not_ready");

    let anth = post_json(
        &client,
        &format!("{relay}/v1/messages"),
        &token,
        &json!({"model": "claude-3", "max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(anth.status(), 503);
    let aj: Value = anth.json().await.unwrap();
    assert!(aj["error"]["message"].as_str().unwrap().contains("device_token_not_ready"));

    assert_eq!(mock.hits.load(Ordering::Relaxed), 0);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn openai_nonstream_aggregates_and_upstream_forced_stream_headers() {
    let _home = isolate_home().await;
    let (mock_base, mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "secret-at", true), Some("v3:dt"));
    let (relay, _svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let resp = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "auto", "stream": false, "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "你好"}]}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(resp.headers()["content-type"].to_str().unwrap().contains("application/json"));
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "你好世界");

    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (ub, uh) = &seen[0];
        assert_eq!(ub["stream"], json!(true));
        assert_eq!(ub["stream_options"]["include_usage"], json!(true));
        assert_eq!(ub["model"], json!("fast-model"));
        assert_eq!(uh["x-device-token"], "v3:dt");
        assert!(!uh["user-agent"].is_empty());
        assert_eq!(uh["x-domain"], "www.workbuddy.cn");
        assert!(uh["accept-encoding"].contains("identity"));
        assert_eq!(uh["x-request-id"], uh["x-conversation-message-id"]);
        assert_eq!(uh["x-request-id"].len(), 32);
        assert_eq!(uh["x-root-request-id"], uh["x-conversation-request-id"]);
        assert_eq!(uh["x-root-request-id"].len(), 32);
        assert!(!uh["x-conversation-id"].is_empty());
        assert!(uh["x-conversation-id"].contains('-'));
        for absent in ["origin", "referer", "x-device-token-error"] {
            assert!(!uh.contains_key(absent), "{absent}");
        }
    }

    let resp2 = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "fast-model", "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "你好"}, {"role": "assistant", "content": "你好世界"}, {"role": "user", "content": "第二句"}]}),
    )
    .await;
    assert_eq!(resp2.status(), 200);
    let _ = resp2.bytes().await.unwrap();
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let (_, h1) = &seen[0];
        let (_, h2) = &seen[1];
        assert_eq!(h1["x-conversation-id"], h2["x-conversation-id"]);
        assert_ne!(h1["x-conversation-request-id"], h2["x-conversation-request-id"]);
        assert_ne!(h1["x-conversation-message-id"], h2["x-conversation-message-id"]);
        assert_ne!(h1["x-request-id"], h2["x-request-id"]);
    }
    assert!(mock.paths.lock().unwrap().iter().all(|p| p == "/v2/chat/completions"));

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn anthropic_nonstream_stream_and_count_tokens_flow() {
    let _home = isolate_home().await;
    let (mock_base, mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "secret-at", true), Some("v3:dt"));
    let (relay, _svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let ct = post_json(
        &client,
        &format!("{relay}/v1/messages/count_tokens"),
        &token,
        &json!({"model": "claude-x", "messages": [{"role": "user", "content": "你好世界"}]}),
    )
    .await;
    assert_eq!(ct.status(), 200);
    assert!(ct.json::<Value>().await.unwrap()["input_tokens"].as_u64().unwrap() >= 1);
    assert_eq!(mock.hits.load(Ordering::Relaxed), 0);

    let req = json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 64,
        "stream": false,
        "system": "sys",
        "messages": [{"role": "user", "content": "你好"}]
    });
    let ns = post_json(&client, &format!("{relay}/v1/messages"), &token, &req).await;
    assert_eq!(ns.status(), 200);
    let nj: Value = ns.json().await.unwrap();
    assert_eq!(nj["type"], "message");
    assert!(nj["content"].as_array().unwrap().iter().any(|b| b["type"] == "text"));
    assert!(nj["stop_reason"].is_string());

    let mut sreq = req.clone();
    sreq["stream"] = json!(true);
    let sr = post_json(&client, &format!("{relay}/v1/messages"), &token, &sreq).await;
    assert_eq!(sr.status(), 200);
    assert!(sr.headers()["content-type"].to_str().unwrap().contains("text/event-stream"));
    let text = sr.text().await.unwrap();
    let mut last = 0usize;
    for ev in ["event: message_start", "event: content_block_delta", "event: message_delta", "event: message_stop"] {
        let pos = text.find(ev).unwrap_or_else(|| panic!("missing {ev} in {text}"));
        assert!(pos >= last, "event {ev} order wrong");
        last = pos;
    }
    assert!(!text.contains("data: [DONE]"));
    assert!(mock.paths.lock().unwrap().iter().all(|p| p == "/v2/chat/completions"));

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn channel_11128_default_no_retry_and_ladder_bounded() {
    let _home = isolate_home().await;
    let (mock_base, mock, mtx, mh) = start_mock(
        json_reply(403, json!({"code": 11128, "msg": "prompt fingerprint blocked"})),
        vec![],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mock_base).await;
    let client = http_client();
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &token, &chat_body(false)).await;
    assert_eq!(r.status(), 400);
    let j: Value = r.json().await.unwrap();
    assert_eq!(j["error"]["code"], "channel_reject");
    assert_eq!(j["error"]["type"], "invalid_request_error");
    assert_eq!(mock.hits.load(Ordering::Relaxed), 1);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;

    let (mock_base2, mock2, mtx2, mh2) = start_mock(
        json_reply(403, json!({"code": 11128, "msg": "prompt fingerprint blocked"})),
        vec![],
    )
    .await;
    let mut cfg2 = base_cfg(Some("a1"));
    cfg2.retry_11128 = true;
    let token2 = cfg2.token.clone();
    let (relay2, _s2, tx2, h2) = start_relay(
        cfg2,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base2,
    )
    .await;
    let body_lad = json!({
        "model": "fast-model",
        "messages": [
            {"role": "system", "content": "Sys rules"},
            {"role": "assistant", "content": "Old assistant answer"},
            {"role": "user", "content": "q"}
        ]
    });
    let r2 = tokio::time::timeout(
        Duration::from_secs(5),
        post_json(&client, &format!("{relay2}/v1/chat/completions"), &token2, &body_lad),
    )
    .await
    .expect("ladder must return within 5s");
    assert_eq!(r2.status(), 400);
    assert_eq!(r2.json::<Value>().await.unwrap()["error"]["code"], "channel_reject");
    assert_eq!(mock2.hits.load(Ordering::Relaxed), 3);
    {
        let seen = mock2.seen.lock().unwrap();
        assert_ne!(seen[1].0, seen[2].0);
        let m3 = seen[2].0["messages"].as_array().unwrap();
        let asst = m3.iter().find(|m| m["role"] == "assistant").unwrap();
        assert!(asst["content"]
            .as_str()
            .unwrap()
            .starts_with(sanitize::FALLBACK_SYSTEM_PROMPT));
    }
    stop_server(tx2, h2).await;
    stop_server(mtx2, mh2).await;

    let (mock_base3, mock3, mtx3, mh3) = start_mock(
        json_reply(403, json!({"code": 11128, "msg": "prompt fingerprint blocked"})),
        vec![],
    )
    .await;
    let mut cfg3 = base_cfg(Some("a1"));
    cfg3.retry_11128 = true;
    let token3 = cfg3.token.clone();
    let (relay3, _s3, tx3, h3) = start_relay(
        cfg3,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base3,
    )
    .await;
    let prepped_body = json!({
        "model": "fast-model",
        "messages": [
            {"role": "system", "content": format!("{} custom", sanitize::FALLBACK_SYSTEM_PROMPT)},
            {"role": "assistant", "content": format!("{} already", sanitize::FALLBACK_SYSTEM_PROMPT)},
            {"role": "user", "content": "q"}
        ]
    });
    let r3 = tokio::time::timeout(
        Duration::from_secs(5),
        post_json(&client, &format!("{relay3}/v1/chat/completions"), &token3, &prepped_body),
    )
    .await
    .unwrap();
    assert_eq!(r3.status(), 400);
    assert_eq!(r3.json::<Value>().await.unwrap()["error"]["code"], "channel_reject");
    assert!(mock3.hits.load(Ordering::Relaxed) <= 4);
    stop_server(tx3, h3).await;
    stop_server(mtx3, mh3).await;

    let (mock_base4, mock4, mtx4, mh4) = start_mock(
        json_reply(403, json!({"code": 11128, "msg": "conversation id missing"})),
        vec![],
    )
    .await;
    let mut cfg4 = base_cfg(Some("a1"));
    cfg4.retry_11128 = true;
    let token4 = cfg4.token.clone();
    let (relay4, _s4, tx4, h4) = start_relay(
        cfg4,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base4,
    )
    .await;
    let r4 = post_json(&client, &format!("{relay4}/v1/chat/completions"), &token4, &chat_body(false)).await;
    assert_eq!(r4.status(), 400);
    assert_eq!(r4.json::<Value>().await.unwrap()["error"]["code"], "channel_reject");
    assert_eq!(mock4.hits.load(Ordering::Relaxed), 1);
    stop_server(tx4, h4).await;
    stop_server(mtx4, mh4).await;
}

#[tokio::test]
async fn model_busy_and_server_retry_share_budget() {
    let _home = isolate_home().await;
    let client = http_client();

    let (mb, m, mtx, mh) = start_mock(
        sse_success_reply(),
        vec![
            json_reply(400, json!({"code": 14003})),
            json_reply(400, json!({"code": 14003})),
            sse_success_reply(),
        ],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r.status(), 200);
    let _ = r.bytes().await.unwrap();
    assert_eq!(m.hits.load(Ordering::Relaxed), 3);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;

    let (mb2, m2, mtx2, mh2) = start_mock(json_reply(400, json!({"code": 14003})), vec![]).await;
    let cfg2 = base_cfg(Some("a1"));
    let tok2 = cfg2.token.clone();
    let (relay2, _s2, tx2, h2) = start_relay(cfg2, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb2).await;
    let r2 = post_json(&client, &format!("{relay2}/v1/chat/completions"), &tok2, &chat_body(false)).await;
    assert_eq!(r2.status(), 503);
    assert!(r2.headers().contains_key("retry-after"));
    assert_eq!(r2.json::<Value>().await.unwrap()["error"]["code"], "model_busy");
    assert_eq!(m2.hits.load(Ordering::Relaxed), 3);
    stop_server(tx2, h2).await;
    stop_server(mtx2, mh2).await;

    let (mb3, m3, mtx3, mh3) = start_mock(
        sse_success_reply(),
        vec![MockReply { status: 503, content_type: "application/json", body: "err".into(), headers: vec![], delay_ms: 0 }, sse_success_reply()],
    )
    .await;
    let cfg3 = base_cfg(Some("a1"));
    let tok3 = cfg3.token.clone();
    let (relay3, _s3, tx3, h3) = start_relay(cfg3, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb3).await;
    let r3 = post_json(&client, &format!("{relay3}/v1/chat/completions"), &tok3, &chat_body(false)).await;
    assert_eq!(r3.status(), 200);
    let _ = r3.bytes().await.unwrap();
    assert_eq!(m3.hits.load(Ordering::Relaxed), 2);
    stop_server(tx3, h3).await;
    stop_server(mtx3, mh3).await;

    let (mb4, m4, mtx4, mh4) = start_mock(
        MockReply { status: 503, content_type: "application/json", body: "err".into(), headers: vec![], delay_ms: 0 },
        vec![],
    )
    .await;
    let cfg4 = base_cfg(Some("a1"));
    let tok4 = cfg4.token.clone();
    let (relay4, _s4, tx4, h4) = start_relay(cfg4, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb4).await;
    let r4 = post_json(&client, &format!("{relay4}/v1/chat/completions"), &tok4, &chat_body(false)).await;
    assert!(r4.status().as_u16() >= 500);
    let _ = r4.bytes().await.unwrap();
    assert_eq!(m4.hits.load(Ordering::Relaxed), 2);
    stop_server(tx4, h4).await;
    stop_server(mtx4, mh4).await;
}

#[tokio::test]
async fn policy_reject_11140_does_not_cooldown() {
    let _home = isolate_home().await;
    let (mb, m, mtx, mh) = start_mock(
        json_reply(400, json!({"code": 11140, "msg": "request illegal"})),
        vec![],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();
    for _ in 0..2 {
        let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
        assert_eq!(r.status(), 400);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "policy_reject");
    }
    assert_eq!(m.hits.load(Ordering::Relaxed), 2);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn account_restricted_progressive_cooldown_blocks_second_call() {
    let _home = isolate_home().await;
    let (mb, m, mtx, mh) = start_mock(
        json_reply(429, json!({"code": 11140, "msg": "账号存在异常行为"})),
        vec![],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();
    let r1 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r1.status(), 429);
    let ra: u64 = r1.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((10790..=10800).contains(&ra), "{ra}");
    assert_eq!(r1.json::<Value>().await.unwrap()["error"]["code"], "account_restricted");
    let r2 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r2.status(), 429);
    let v2: Value = r2.json().await.unwrap();
    assert_eq!(v2["error"]["code"], "account_restricted");
    assert_eq!(v2["error"]["type"], "rate_limit_error");
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn session_dead_latch_memory_only_and_new_token_bypasses() {
    let _home = isolate_home().await;
    let store = _home.dir.0.join(".wb-switch");
    std::fs::create_dir_all(&store).unwrap();
    let seed_path = store.join("accounts.json");
    let seed_bytes = br#"{"accounts":[{"id":"sentinel-not-a-real-account"}]}"#.to_vec();
    std::fs::write(&seed_path, &seed_bytes).unwrap();
    fn collect_accounts_json(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    collect_accounts_json(&p, out);
                } else if p.file_name().and_then(|n| n.to_str()) == Some("accounts.json") {
                    out.push(p);
                }
            }
        }
    }
    let (mb, m, mtx, mh) = start_mock(
        sse_success_reply(),
        vec![json_reply(401, json!({"code": 12153, "msg": "token revoked"}))],
    )
    .await;
    let acc_cell = Arc::new(Mutex::new(fake_account("a1", "first-token-123456", true)));
    let lookup_cell = acc_cell.clone();
    let deps = RelayDeps {
        account_lookup: Arc::new(move |_| Some(lookup_cell.lock().unwrap().clone())),
        device_token: Arc::new(|| Box::pin(async { Some("v3:dt".to_string()) })),
    };
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, deps, mb).await;
    let client = http_client();

    for expected_hits in [1, 1] {
        let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "session_dead");
        assert_eq!(m.hits.load(Ordering::Relaxed), expected_hits);
    }
    acc_cell.lock().unwrap()["access_token"] = json!("brand-new-token-abcdef");
    let r3 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r3.status(), 200);
    let _ = r3.bytes().await.unwrap();
    assert_eq!(m.hits.load(Ordering::Relaxed), 2);
    assert_eq!(std::fs::read(&seed_path).unwrap(), seed_bytes);
    let mut found_accounts = Vec::new();
    collect_accounts_json(&_home.dir.0, &mut found_accounts);
    assert_eq!(found_accounts, vec![seed_path]);
    assert!(!store.join("model_relay.json").exists());

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn hard_credit_6004_and_passthrough_codes() {
    let _home = isolate_home().await;
    let client = http_client();

    let (mb, m, mtx, mh) = start_mock(json_reply(429, json!({"code": 14018})), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    for _ in 0..2 {
        let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
        assert_eq!(r.status(), 429);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "insufficient_quota");
    }
    assert_eq!(m.hits.load(Ordering::Relaxed), 2);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;

    let mut rate_reply = json_reply(429, json!({"code": 6004}));
    rate_reply.headers.push(("retry-after", "30"));
    let (mb2, m2, mtx2, mh2) = start_mock(rate_reply, vec![]).await;
    let cfg2 = base_cfg(Some("a1"));
    let tok2 = cfg2.token.clone();
    let (relay2, _s2, tx2, h2) = start_relay(cfg2, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb2).await;
    let r1 = post_json(&client, &format!("{relay2}/v1/chat/completions"), &tok2, &chat_body(false)).await;
    assert_eq!(r1.status(), 429);
    assert_eq!(r1.headers()["retry-after"], "30");
    let _ = r1.bytes().await.unwrap();
    let r2 = post_json(&client, &format!("{relay2}/v1/chat/completions"), &tok2, &chat_body(false)).await;
    assert_eq!(r2.status(), 429);
    assert!(r2.headers().contains_key("retry-after"));
    let v2: Value = r2.json().await.unwrap();
    assert_eq!(v2["error"]["type"], "rate_limit_error");
    assert_eq!(m2.hits.load(Ordering::Relaxed), 1);
    stop_server(tx2, h2).await;
    stop_server(mtx2, mh2).await;

    let (mb3, m3, mtx3, mh3) = start_mock(
        sse_success_reply(),
        vec![
            json_reply(400, json!({"code": 11115})),
            json_reply(400, json!({"code": 11102})),
            json_reply(403, json!({"code": 11158})),
        ],
    )
    .await;
    let cfg3 = base_cfg(Some("a1"));
    let tok3 = cfg3.token.clone();
    let (relay3, _s3, tx3, h3) = start_relay(cfg3, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb3).await;
    for (status, code) in [(400, "context_length_exceeded"), (400, "model_not_found"), (403, "model_tier_not_allowed")] {
        let r = post_json(&client, &format!("{relay3}/v1/chat/completions"), &tok3, &chat_body(false)).await;
        assert_eq!(r.status(), status);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], code);
    }
    assert_eq!(m3.hits.load(Ordering::Relaxed), 3);
    stop_server(tx3, h3).await;
    stop_server(mtx3, mh3).await;
}

#[tokio::test]
async fn soft_rate_on_free_model_does_not_block_paid_model() {
    let _home = isolate_home().await;
    // 第一次上游请求返回 6004（免费模型限流，无 Retry-After → 默认 600s 冷却），
    // 之后任何真正到达上游的请求都成功。
    let (mb, m, mtx, mh) = start_mock(
        sse_success_reply(),
        vec![json_reply(429, json!({"code": 6004}))],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) =
        start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();

    let mut free_body = chat_body(false);
    free_body["model"] = json!("deepseek-v4.1-flash");
    let r1 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &free_body).await;
    assert_eq!(r1.status(), 429);
    assert_eq!(r1.headers()["retry-after"], "600");
    let _ = r1.bytes().await.unwrap();
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);

    // 同账号再次请求同一免费模型：被本地模型级冷却拦截，不打上游。
    let r2 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &free_body).await;
    assert_eq!(r2.status(), 429);
    let v2: Value = r2.json().await.unwrap();
    assert_eq!(v2["error"]["code"], "rate_limit_error");
    assert!(
        v2["error"]["message"]
            .as_str()
            .unwrap()
            .contains("deepseek-v4.1-flash"),
        "{v2}"
    );
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);

    // 同账号的付费模型不受免费模型冷却连坐：照常打到上游并成功（并发成功也不会解除免费模型冷却）。
    let mut paid_body = chat_body(false);
    paid_body["model"] = json!("deepseek-v4.1-flash-paid");
    let r3 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &paid_body).await;
    assert_eq!(r3.status(), 200, "paid model must not be blocked by free-model 429");
    let _ = r3.bytes().await.unwrap();
    assert_eq!(m.hits.load(Ordering::Relaxed), 2);

    // 付费模型成功之后，免费模型仍处于自己的冷却期（不会被并发的 200 提前清掉）。
    let r4 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &free_body).await;
    assert_eq!(r4.status(), 429);
    assert_eq!(m.hits.load(Ordering::Relaxed), 2);
    let _ = r4.bytes().await.unwrap();

    // 付费模型可以连续请求。
    let r5 = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &paid_body).await;
    assert_eq!(r5.status(), 200);
    let _ = r5.bytes().await.unwrap();
    assert_eq!(m.hits.load(Ordering::Relaxed), 3);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn sse_business_error_midstream_becomes_protocol_error_frame() {
    let _home = isolate_home().await;
    let mid_err_body = concat!(
        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"code\":6004,\"msg\":\"mid stream quota\"}\n\n"
    );
    let reply = || MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: mid_err_body.to_string(),
        headers: vec![],
        delay_ms: 0,
    };

    let (mb, m, mtx, mh) = start_mock(reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(true)).await;
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(text.contains("\"error\"") && text.contains("rate_limit_error"), "{text}");
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;

    let (mb2, m2, mtx2, mh2) = start_mock(reply(), vec![]).await;
    let cfg2 = base_cfg(Some("a1"));
    let tok2 = cfg2.token.clone();
    let (relay2, _s2, tx2, h2) = start_relay(cfg2, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb2).await;
    let r2 = post_json(
        &client,
        &format!("{relay2}/v1/messages"),
        &tok2,
        &json!({"model": "claude-3", "max_tokens": 16, "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r2.status(), 200);
    let text2 = r2.text().await.unwrap();
    assert!(text2.contains("event: error") && text2.contains("\"type\":\"error\""), "{text2}");
    assert!(!text2.contains("data: [DONE]"));
    assert_eq!(m2.hits.load(Ordering::Relaxed), 1);
    stop_server(tx2, h2).await;
    stop_server(mtx2, mh2).await;
}

#[tokio::test]
async fn local_credential_and_account_guards_make_zero_upstream_calls() {
    let _home = isolate_home().await;
    let (mb, m, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let client = http_client();

    let cases: Vec<(Option<&str>, Option<Value>, Value, u16, &str)> = vec![
        (None, Some(fake_account("a1", "tok", true)), chat_body(false), 400, "account_not_configured"),
        (Some("missing"), None, chat_body(false), 400, "account_not_found"),
        (
            Some("a1"),
            Some(json!({"id": "a1", "variant": "cn", "access_token": "tok", "needs_relogin": true})),
            chat_body(false),
            401,
            "account_needs_relogin",
        ),
        (Some("a1"), Some(fake_account("a1", "", true)), chat_body(false), 401, "token_unavailable"),
        (
            Some("a1"),
            Some(fake_account("a1", "tok", true)),
            json!({"model": "auto", "messages": []}),
            400,
            "invalid_request_error",
        ),
    ];

    for (acc_id, acc_val, body, status, code) in cases {
        let cfg = base_cfg(acc_id);
        let tok = cfg.token.clone();
        let (relay, _s, tx, h) = start_relay(
            cfg,
            test_deps_opt(acc_val, Some("v3:dt")),
            mb.clone(),
        )
        .await;
        let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &body).await;
        assert_eq!(r.status(), status);
        assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], code);
        stop_server(tx, h).await;
    }
    assert_eq!(m.hits.load(Ordering::Relaxed), 0);
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn probe_loopback_checks_health_and_authenticated_models() {
    let (mb, m, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let port = relay.rsplit(':').next().unwrap().parse::<u16>().unwrap();

    let ok = probe_loopback(port, &tok).await.unwrap();
    assert_eq!(ok["ok"], true);
    assert!(ok["models"].as_u64().unwrap() >= 1);

    let bad_token = "wrong-token-should-not-leak-xyz";
    let err = probe_loopback(port, bad_token).await.unwrap_err();
    assert!(!err.contains(bad_token));

    let client = http_client();
    for path in ["/healthz", "/v1/models"] {
        let r = client
            .get(format!("{relay}{path}"))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.headers().get("access-control-allow-origin").is_none());
    }
    assert_eq!(m.hits.load(Ordering::Relaxed), 0);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn concurrency_limit_enforces_queue_timeout_and_active_count() {
    let _home = isolate_home().await;
    let mut delayed = sse_success_reply();
    delayed.delay_ms = 300;
    let (mb, m, mtx, mh) = start_mock(delayed.clone(), vec![]).await;
    *m.fallback.lock().unwrap() = delayed;
    let mut cfg = base_cfg(Some("a1"));
    cfg.concurrency = 1;
    let tok = cfg.token.clone();
    let policy = RetryPolicy {
        queue_wait_timeout_ms: 100,
        ..fast_retry()
    };
    let (relay, service, tx, h) = start_relay_with_policy(
        cfg,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mb,
        policy,
    )
    .await;
    let client = http_client();
    let url_a = format!("{relay}/v1/chat/completions");
    let tok_a = tok.clone();
    let client_a = client.clone();
    let task_a = tokio::spawn(async move {
        post_json(&client_a, &url_a, &tok_a, &chat_body(false)).await
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while m.hits.load(Ordering::Relaxed) < 1 {
        assert!(Instant::now() < deadline, "mock never received request A");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let rb = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(rb.status(), 429);
    assert_eq!(rb.headers()["retry-after"], "10");
    assert_eq!(rb.headers()["x-should-retry"], "false");
    assert_eq!(rb.json::<Value>().await.unwrap()["error"]["code"], "local_busy");

    let st = service.status_json(true, Some(relay.rsplit(':').next().unwrap().parse().unwrap()), None).await;
    assert_eq!(st["activeStreams"], 1);
    assert_eq!(st["concurrency"], 1);

    let invalid = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &tok,
        &json!({"model": "auto", "messages": []}),
    )
    .await;
    assert_eq!(invalid.status(), 400);
    let _ = invalid.bytes().await.unwrap();

    let ra = tokio::time::timeout(Duration::from_secs(5), task_a)
        .await
        .expect("request A timed out")
        .unwrap();
    assert_eq!(ra.status(), 200);
    let _ = ra.bytes().await.unwrap();

    let deadline2 = Instant::now() + Duration::from_secs(2);
    loop {
        let st2 = service.status_json(true, None, None).await;
        if st2["activeStreams"] == 0 {
            break;
        }
        assert!(Instant::now() < deadline2, "activeStreams did not drop to 0");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);

    let mut delayed2 = sse_success_reply();
    delayed2.delay_ms = 100;
    let (mb2, m2, mtx2, mh2) = start_mock(delayed2, vec![]).await;
    let mut cfg2 = base_cfg(Some("a1"));
    cfg2.concurrency = 2;
    let tok2 = cfg2.token.clone();
    let policy2 = RetryPolicy {
        queue_wait_timeout_ms: 1000,
        ..fast_retry()
    };
    let (relay2, _s2, tx2, h2) = start_relay_with_policy(
        cfg2,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mb2,
        policy2,
    )
    .await;
    let u2 = format!("{relay2}/v1/chat/completions");
    let body2a = chat_body(false);
    let body2b = chat_body(false);
    let r1f = post_json(&client, &u2, &tok2, &body2a);
    let r2f = post_json(&client, &u2, &tok2, &body2b);
    let (r1, r2) = tokio::join!(r1f, r2f);
    assert_eq!(r1.status(), 200);
    assert_eq!(r2.status(), 200);
    let _ = r1.bytes().await.unwrap();
    let _ = r2.bytes().await.unwrap();
    assert_eq!(m2.hits.load(Ordering::Relaxed), 2);

    let mut update = service.config_snapshot().await;
    update.concurrency = 2;
    service.update_config(update.clone()).await;
    let permits2 = { service.stream_sem.lock().unwrap().available_permits() };
    assert_eq!(permits2, 2);
    update.concurrency = 1;
    service.update_config(update).await;
    let permits1 = { service.stream_sem.lock().unwrap().available_permits() };
    assert_eq!(permits1, 1);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
    stop_server(tx2, h2).await;
    stop_server(mtx2, mh2).await;
}

#[test]
fn anthropic_sse_interleaved_parallel_tool_calls_stay_intact() {
    let frames = [
        json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_a", "function": {"name": "sea", "arguments": "{\"q\":"}},
            {"index": 1, "id": "call_b", "function": {"name": "read", "arguments": "{\"path\":"}}
        ]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [
            {"index": 1, "function": {"arguments": "\"/tmp/x\"}"}},
            {"index": 0, "function": {"name": "rch", "arguments": "\"rust\"}"}}
        ]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 9, "completion_tokens": 15}}),
    ];
    let mut st = AnthropicSseState::new("fast-model".into(), 9);
    let mut all_events = Vec::new();
    for f in &frames {
        all_events.extend(st.feed(f));
    }
    all_events.extend(st.finish());
    assert!(st.finish().is_empty());

    let starts: Vec<&Value> = all_events
        .iter()
        .filter(|(n, _)| n == "content_block_start")
        .map(|(_, v)| v)
        .collect();
    let stops: Vec<&Value> = all_events
        .iter()
        .filter(|(n, _)| n == "content_block_stop")
        .map(|(_, v)| v)
        .collect();
    assert_eq!(starts.len(), 2, "{all_events:?}");
    assert_eq!(stops.len(), 2, "{all_events:?}");
    assert_eq!(starts[0]["index"], 0);
    assert_eq!(starts[1]["index"], 1);
    assert_eq!(stops[0]["index"], 0);
    assert_eq!(stops[1]["index"], 1);
    assert_eq!(starts[0]["content_block"]["id"], "call_a");
    assert_eq!(starts[0]["content_block"]["name"], "search");
    assert_eq!(starts[1]["content_block"]["id"], "call_b");
    assert_eq!(starts[1]["content_block"]["name"], "read");

    let pos_of = |ev_name: &str, idx: u64| -> usize {
        all_events
            .iter()
            .position(|(n, v)| n == ev_name && v["index"].as_u64() == Some(idx))
            .unwrap()
    };
    let s0 = pos_of("content_block_start", 0);
    let d0 = pos_of("content_block_delta", 0);
    let p0 = pos_of("content_block_stop", 0);
    let s1 = pos_of("content_block_start", 1);
    let d1 = pos_of("content_block_delta", 1);
    let p1 = pos_of("content_block_stop", 1);
    assert!(s0 < d0 && d0 < p0 && p0 < s1 && s1 < d1 && d1 < p1);

    let mut by_index: HashMap<u64, String> = HashMap::new();
    for (name, v) in &all_events {
        if name == "content_block_delta" && v["delta"]["type"] == "input_json_delta" {
            by_index
                .entry(v["index"].as_u64().unwrap())
                .or_default()
                .push_str(v["delta"]["partial_json"].as_str().unwrap());
        }
    }
    let j0: Value = serde_json::from_str(by_index.get(&0).unwrap()).unwrap();
    let j1: Value = serde_json::from_str(by_index.get(&1).unwrap()).unwrap();
    assert_eq!(j0, json!({"q": "rust"}));
    assert_eq!(j1, json!({"path": "/tmp/x"}));

    let md_pos = all_events.iter().position(|(n, _)| n == "message_delta").unwrap();
    let ms_pos = all_events.iter().position(|(n, _)| n == "message_stop").unwrap();
    assert!(p1 < md_pos && md_pos < ms_pos);
    assert_eq!(all_events[md_pos].1["delta"]["stop_reason"], "tool_use");
}

#[tokio::test]
async fn nonstream_midstream_business_error_not_masked_as_200() {
    let _home = isolate_home().await;
    let body = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"}}]}\n\n",
        "data: {\"code\":6004,\"msg\":\"mid stream rate limit\"}\n\n",
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"tail\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let reply = MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: body.to_string(),
        headers: Vec::new(),
        delay_ms: 0,
    };
    let (mb, m, mtx, mh) = start_mock(reply, vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r.status(), 429);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["code"], "rate_limit_error", "{v}");
    assert_eq!(v["error"]["type"], "rate_limit_error", "{v}");
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn nonstream_empty_sse_body_returns_502_not_fake_200() {
    let _home = isolate_home().await;
    let reply = MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: ": keep-alive\n\n".to_string(),
        headers: Vec::new(),
        delay_ms: 0,
    };
    let (mb, m, mtx, mh) = start_mock(reply, vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, _s, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)).await;
    assert_eq!(r.status(), 502);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["code"], "upstream_error");
    assert_eq!(m.hits.load(Ordering::Relaxed), 1);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn client_disconnect_releases_permit_and_active_stream_returns_zero() {
    let _home = isolate_home().await;
    async fn slow_then_fast(State(hits): State<Arc<AtomicUsize>>, _body: axum::body::Bytes) -> Response {
        let n = hits.fetch_add(1, Ordering::Relaxed);
        let body = if n == 0 {
            let s = futures_util::stream::unfold(0u8, |step| async move {
                match step {
                    0 => Some((
                        Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(
                            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"first\"}}]}\n\n",
                        )),
                        1,
                    )),
                    _ => {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        None
                    }
                }
            });
            axum::body::Body::from_stream(s)
        } else {
            axum::body::Body::from(sse_success_body())
        };
        Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(body)
            .unwrap()
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/v2/chat/completions", post(slow_then_fast))
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mport = listener.local_addr().unwrap().port();
    let (mtx, mrx) = tokio::sync::oneshot::channel::<()>();
    let mh = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { let _ = mrx.await; })
            .await;
    });
    let mb = format!("http://127.0.0.1:{mport}");

    let cfg = base_cfg(Some("a1"));
    assert_eq!(cfg.concurrency, 1);
    let tok = cfg.token.clone();
    let (relay, svc, tx, h) = start_relay(cfg, test_deps(fake_account("a1", "tok", true), Some("v3:dt")), mb).await;
    let client = http_client();

    let (got_first_tx, got_first_rx) = tokio::sync::oneshot::channel::<()>();
    let c2 = client.clone();
    let url1 = format!("{relay}/v1/chat/completions");
    let tok1 = tok.clone();
    let reader = tokio::spawn(async move {
        let resp = post_json(&c2, &url1, &tok1, &chat_body(true)).await;
        assert_eq!(resp.status(), 200);
        let mut bs = resp.bytes_stream();
        let first = bs.next().await;
        assert!(first.is_some());
        let _ = got_first_tx.send(());
    });
    tokio::time::timeout(Duration::from_secs(5), got_first_rx).await.unwrap().unwrap();
    reader.await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while service_active(&svc) != 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(service_active(&svc), 0, "active stream count must drop to 0 after client disconnect");

    let r2 = tokio::time::timeout(
        Duration::from_secs(5),
        post_json(&client, &format!("{relay}/v1/chat/completions"), &tok, &chat_body(false)),
    )
    .await
    .expect("second request should not be stuck behind local_busy");
    assert_eq!(r2.status(), 200);
    let text2 = r2.text().await.unwrap();
    assert!(text2.contains("你好"), "{text2}");
    assert_eq!(hits.load(Ordering::Relaxed), 2);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

fn service_active(svc: &RelayService) -> usize {
    svc.runtime_stats().0
}

fn official_model(id: &str) -> OfficialModel {
    OfficialModel {
        id: id.to_string(),
        name: None,
        credits: None,
        max_input_tokens: Some(128_000),
        max_output_tokens: Some(8_192),
        supports_reasoning: None,
        only_reasoning: None,
        supports_images: None,
        supports_tool_call: None,
        reasoning: None,
        context_window: None,
        client_listed: false,
    }
}

fn usage_records(svc: &RelayService) -> Vec<usage_log::RelayUsageRecord> {
    let path = svc.usage_log().path();
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<usage_log::RelayUsageRecord>(line).unwrap())
        .collect()
}

fn sse_no_usage_body() -> String {
    concat!(
        "data: {\"id\":\"chatcmpl-test\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string()
}

#[test]
fn resolve_model_with_truth_table_all_rows() {
    use std::collections::BTreeSet;
    let official: BTreeSet<String> = [
        "claude-sonnet-4-5",
        "gpt-6-astra",
        "gemini-3-flash",
        "o3-xxx",
        "o4-mini",
        "deep-model",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut cfg = RelayConfig::default();
    assert_eq!(cfg.default_model, "fast-model");

    // 行 1：显式映射优先于官方真名与前缀。
    cfg.model_map.insert("claude-sonnet-4-5".into(), "custom-up".into());
    cfg.model_map.insert("claude-x".into(), "custom-up".into());
    assert_eq!(
        config::resolve_model_with("claude-sonnet-4-5", &cfg, &official),
        "custom-up"
    );
    assert_eq!(config::resolve_model_with("claude-x", &cfg, &official), "custom-up");
    cfg.model_map.clear();

    // 行 2/3：官方真名带前缀也原样直通。
    for name in [
        "claude-sonnet-4-5",
        "gpt-6-astra",
        "gemini-3-flash",
        "o3-xxx",
        "o4-mini",
    ] {
        assert_eq!(config::resolve_model_with(name, &cfg, &official), name);
    }
    // 行 4：不带前缀的官方真名不变。
    assert_eq!(config::resolve_model_with("deep-model", &cfg, &official), "deep-model");
    // 行 5：不在清单的带前缀名仍改写为 default_model。
    assert_eq!(
        config::resolve_model_with("claude-other", &cfg, &official),
        "fast-model"
    );
    // 行 6：空 / auto / AUTO → default_model。
    for input in ["", "auto", "AUTO", "   "] {
        assert_eq!(config::resolve_model_with(input, &cfg, &official), "fast-model");
    }
    // 行 7：auto 即便被塞进 official 也绝不直通。
    let mut poisoned = official.clone();
    poisoned.insert("auto".into());
    assert_eq!(
        config::resolve_model_with("auto", &cfg, &poisoned),
        "fast-model"
    );
    assert_eq!(
        config::resolve_model_with("AUTO", &cfg, &poisoned),
        "fast-model"
    );
    // 行 8：不在清单、无前缀 → 原样。
    assert_eq!(config::resolve_model_with("kimi-k2", &cfg, &official), "kimi-k2");
    // 行 9：前后空白 trim。
    assert_eq!(
        config::resolve_model_with(" claude-sonnet-4-5 ", &cfg, &official),
        "claude-sonnet-4-5"
    );
    // 行 10：被 sanitize 丢弃的映射（→空 / →auto）回落到前缀规则。
    let cfg_sanitized = cfg
        .apply_patch(RelayConfigPatch {
            model_map: Some(BTreeMap::from([
                ("claude-x".to_string(), "".to_string()),
                ("claude-y".to_string(), "auto".to_string()),
            ])),
            ..Default::default()
        })
        .unwrap();
    assert!(cfg_sanitized.model_map.is_empty());
    assert_eq!(
        config::resolve_model_with("claude-x", &cfg_sanitized, &official),
        "fast-model"
    );
    assert_eq!(
        config::resolve_model_with("claude-y", &cfg_sanitized, &official),
        "fast-model"
    );

    // 空集合与旧 resolve_model 等价（矩阵复跑）。
    let empty = BTreeSet::new();
    for input in [
        "",
        "auto",
        "AUTO",
        "claude-sonnet-4-5",
        "gpt-5",
        "gemini-2.5-pro",
        "o1-preview",
        "o3-mini",
        "o4-mini",
        " fast-model ",
        "kimi-k2",
        "deep-model",
    ] {
        assert_eq!(
            config::resolve_model_with(input, &cfg_sanitized, &empty),
            config::resolve_model(input, &cfg_sanitized),
            "mismatch for {input:?}"
        );
    }
}

#[tokio::test]
async fn official_models_list_union_and_variant_isolation() {
    let _home = isolate_home().await;
    let (mock_base, _mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let mut cfg = base_cfg(Some("a1"));
    cfg.model_map.insert("mapped-key".into(), "upstream-target".into());
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    svc.set_official_models_for_test(
        WbVariant::Cn,
        vec![official_model("m1"), official_model("m2")],
    );
    svc.set_official_models_for_test(WbVariant::Ai, vec![official_model("ai-only")]);

    let client = http_client();
    let resp = client
        .get(format!("{relay}/v1/models"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let ids: std::collections::BTreeSet<String> = json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    let expected: std::collections::BTreeSet<String> = [
        "auto",
        "fast-model",
        "mapped-key",
        "m1",
        "m2",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(ids, expected);
    assert!(!ids.contains("ai-only"));

    let one = client
        .get(format!("{relay}/v1/models/m1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    assert_eq!(one.json::<Value>().await.unwrap()["id"], "m1");
    let ai_only = client
        .get(format!("{relay}/v1/models/ai-only"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(ai_only.status(), 404);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn official_names_passthrough_map_priority_and_fallback_end_to_end() {
    let _home = isolate_home().await;
    let (mock_base, mock, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let client = http_client();

    // A-1：官方真名直通。
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base.clone()).await;
    svc.set_official_models_for_test(WbVariant::Cn, vec![official_model("claude-sonnet-4-5")]);
    let r = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "claude-sonnet-4-5", "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let _ = r.bytes().await.unwrap();
    assert_eq!(mock.seen.lock().unwrap().last().unwrap().0["model"], "claude-sonnet-4-5");
    stop_server(tx, h).await;

    // A-2：显式映射优先于官方真名。
    let mut cfg2 = base_cfg(Some("a1"));
    cfg2.model_map
        .insert("claude-sonnet-4-5".into(), "custom-up".into());
    let token2 = cfg2.token.clone();
    let (relay2, svc2, tx2, h2) = start_relay(
        cfg2,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base.clone(),
    )
    .await;
    svc2.set_official_models_for_test(WbVariant::Cn, vec![official_model("claude-sonnet-4-5")]);
    let r2 = post_json(
        &client,
        &format!("{relay2}/v1/chat/completions"),
        &token2,
        &json!({"model": "claude-sonnet-4-5", "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r2.status(), 200);
    let _ = r2.bytes().await.unwrap();
    assert_eq!(mock.seen.lock().unwrap().last().unwrap().0["model"], "custom-up");
    stop_server(tx2, h2).await;

    // A-3：auto 不变量 → default_model。
    let mut cfg3 = base_cfg(Some("a1"));
    cfg3.default_model = "deep-model".into();
    let token3 = cfg3.token.clone();
    let (relay3, svc3, tx3, h3) = start_relay(
        cfg3,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base.clone(),
    )
    .await;
    svc3.set_official_models_for_test(WbVariant::Cn, vec![official_model("m1")]);
    let r3 = post_json(
        &client,
        &format!("{relay3}/v1/chat/completions"),
        &token3,
        &json!({"model": "auto", "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r3.status(), 200);
    let _ = r3.bytes().await.unwrap();
    assert_eq!(mock.seen.lock().unwrap().last().unwrap().0["model"], "deep-model");
    stop_server(tx3, h3).await;

    // A-4：清单为空 → 退回旧行为（claude-x → default_model；kimi-k2 原样）。
    let cfg4 = base_cfg(Some("a1"));
    let token4 = cfg4.token.clone();
    let (relay4, _svc4, tx4, h4) = start_relay(
        cfg4,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mock_base.clone(),
    )
    .await;
    for (requested, expected) in [("claude-x", "fast-model"), ("kimi-k2", "kimi-k2")] {
        let r4 = post_json(
            &client,
            &format!("{relay4}/v1/chat/completions"),
            &token4,
            &json!({"model": requested, "stream": false, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
        assert_eq!(r4.status(), 200);
        let _ = r4.bytes().await.unwrap();
        assert_eq!(
            mock.seen.lock().unwrap().last().unwrap().0["model"],
            expected,
            "requested={requested}"
        );
    }
    stop_server(tx4, h4).await;
    stop_server(mtx, mh).await;
}

#[test]
fn classify_upstream_is_variant_independent() {
    let cn_account = json!({"id": "a-cn", "variant": "cn"});
    let ai_account = json!({"id": "a-ai", "variant": "ai"});
    assert_eq!(account::variant_of(&cn_account), WbVariant::Cn);
    assert_eq!(account::variant_of(&ai_account), WbVariant::Ai);

    // 每个用例给出 CN / AI 各自档位的响应文本（如 11140 的中英文文案），
    // 用真实账号解析出的档位选择 body，断言两档位分类结果与期望一致。
    let cases: [(u16, &str, &str, UpstreamClass); 6] = [
        (401, "{}", "{}", UpstreamClass::AuthEdge),
        (
            200,
            "{\"code\":12153,\"message\":\"offline user session not found\"}",
            "{\"code\":12153,\"message\":\"offline user session not found\"}",
            UpstreamClass::SessionDead,
        ),
        (
            429,
            "{\"code\":6004,\"msg\":\"rate\"}",
            "{\"code\":6004,\"msg\":\"rate\"}",
            UpstreamClass::SoftRate,
        ),
        (
            403,
            "{\"code\":11128,\"msg\":\"blocked\"}",
            "{\"code\":11128,\"msg\":\"blocked\"}",
            UpstreamClass::ChannelPrompt,
        ),
        (
            403,
            "{\"code\":11140,\"msg\":\"账号存在异常行为\"}",
            "{\"code\":11140,\"msg\":\"Restricted due to unusual activity\"}",
            UpstreamClass::AccountRestricted,
        ),
        (500, "boom", "boom", UpstreamClass::Server),
    ];
    let classify_for = |account: &Value, status: u16, cn_body: &str, ai_body: &str| {
        let body = match account::variant_of(account) {
            WbVariant::Cn => cn_body,
            WbVariant::Ai => ai_body,
        };
        classify_upstream(status, body)
    };
    for (status, cn_body, ai_body, expected) in &cases {
        let cn_class = classify_for(&cn_account, *status, cn_body, ai_body);
        let ai_class = classify_for(&ai_account, *status, cn_body, ai_body);
        assert_eq!(cn_class, *expected, "cn status={status} body={cn_body}");
        assert_eq!(ai_class, *expected, "ai status={status} body={ai_body}");
        assert_eq!(cn_class, ai_class, "status={status}");
    }
}

#[test]
fn local_error_response_carries_local_error_code_extension() {
    let openai = errors::local_error_response(
        Protocol::OpenAi,
        400,
        "channel_reject",
        "invalid_request_error",
        "upstream rejected",
        None,
    );
    assert_eq!(
        openai
            .extensions()
            .get::<errors::LocalErrorCode>()
            .map(|c| c.0.as_str()),
        Some("channel_reject")
    );
    let anthropic = errors::local_error_response(
        Protocol::Anthropic,
        429,
        "local_busy",
        "rate_limit_error",
        "busy",
        Some(10),
    );
    assert_eq!(
        anthropic
            .extensions()
            .get::<errors::LocalErrorCode>()
            .map(|c| c.0.as_str()),
        Some("local_busy")
    );
    assert_eq!(anthropic.headers()["retry-after"], "10");
    assert_eq!(anthropic.headers()["x-should-retry"], "false");
}

#[test]
fn copilot_host_literal_appears_only_in_official_models() {
    let needle = ["copilot", "tencent", "com"].join(".");
    let sources = [
        ("mod.rs", include_str!("mod.rs")),
        ("config.rs", include_str!("config.rs")),
        ("errors.rs", include_str!("errors.rs")),
        ("headers.rs", include_str!("headers.rs")),
        ("auth.rs", include_str!("auth.rs")),
        ("convert.rs", include_str!("convert.rs")),
        ("sanitize.rs", include_str!("sanitize.rs")),
        ("sse.rs", include_str!("sse.rs")),
        ("models_json.rs", include_str!("models_json.rs")),
        ("usage_log.rs", include_str!("usage_log.rs")),
        ("tests.rs", include_str!("tests.rs")),
    ];
    for (name, source) in sources {
        assert!(
            !source.contains(&needle),
            "copilot host literal leaked into {name}"
        );
    }
    assert!(include_str!("official_models.rs").contains(&needle));
    for domain in ["www.workbuddy.ai", "www.codebuddy.ai"] {
        assert!(official_models::catalog_urls_for(&json!({ "domain": domain }), WbVariant::Ai)
            .iter()
            .all(|url| !url.contains(&needle)));
    }
}

#[tokio::test]
async fn usage_record_openai_nonstream_and_stream_success() {
    let _home = isolate_home().await;
    let (mock_base, _m, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    // 非流式
    let r = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "fast-model", "stream": false, "messages": [{"role": "user", "content": "你好"}]}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let _ = r.bytes().await.unwrap();
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1);
    let rec = &recs[0];
    assert!(rec.ok);
    assert_eq!(rec.v, 1);
    assert_eq!(rec.protocol, "openai");
    assert!(!rec.stream);
    assert_eq!(rec.requested_model, "fast-model");
    assert_eq!(rec.model, "fast-model");
    assert_eq!(rec.usage_source, "upstream");
    assert_eq!(rec.prompt_tokens, 10);
    assert_eq!(rec.completion_tokens, 4);
    assert_eq!(rec.total_tokens, 14);
    assert_eq!(rec.status, 200);
    assert_eq!(rec.error_code, None);

    // 流式（同一服务，追加第 2 行）
    let r2 = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "auto", "stream": true, "messages": [{"role": "user", "content": "你好"}]}),
    )
    .await;
    assert_eq!(r2.status(), 200);
    let _ = r2.text().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while usage_records(&svc).len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 2);
    let rec2 = &recs[1];
    assert!(rec2.ok);
    assert!(rec2.stream);
    assert_eq!(rec2.requested_model, "auto");
    assert_eq!(rec2.model, "fast-model");
    assert_eq!(rec2.usage_source, "upstream");
    assert_eq!(rec2.prompt_tokens, 10);
    assert_eq!(rec2.completion_tokens, 4);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_captures_upstream_credit_and_bound_account() {
    let _home = isolate_home().await;
    let credit_sse = MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: concat!(
            "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"id\":\"x\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14,\"credit\":0.31}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string(),
        headers: Vec::new(),
        delay_ms: 0,
    };
    let (mock_base, _m, mtx, mh) = start_mock(credit_sse, vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();
    let r = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &token,
        &json!({"model": "fast-model", "stream": true, "messages": [{"role": "user", "content": "你好"}]}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let _ = r.text().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while usage_records(&svc).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1);
    assert!(recs[0].ok);
    assert_eq!(recs[0].prompt_tokens, 10);
    assert_eq!(recs[0].completion_tokens, 4);
    assert_eq!(recs[0].credit, Some(0.31));
    assert_eq!(recs[0].account_id.as_deref(), Some("a1"));
    // 积分要写进落盘 JSONL（供积分统计并入口径）。
    let disk = std::fs::read_to_string(svc.usage_log().path()).unwrap();
    assert!(disk.contains("\"credit\":0.31"), "{disk}");

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_estimated_when_upstream_omits_usage() {
    let _home = isolate_home().await;
    let no_usage = MockReply {
        status: 200,
        content_type: "text/event-stream",
        body: sse_no_usage_body(),
        headers: Vec::new(),
        delay_ms: 0,
    };
    let (mock_base, _m, mtx, mh) = start_mock(no_usage, vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let body = json!({"model": "fast-model", "stream": false, "messages": [{"role": "user", "content": "估算一下"}]});
    let expected = convert::estimate_input_tokens(&body);
    let r = post_json(&client, &format!("{relay}/v1/chat/completions"), &token, &body).await;
    assert_eq!(r.status(), 200);
    let _ = r.bytes().await.unwrap();
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].usage_source, "estimated");
    assert_eq!(recs[0].prompt_tokens, expected);
    assert_eq!(recs[0].completion_tokens, 0);
    assert!(expected > 0);

    let sbody = json!({"model": "fast-model", "stream": true, "messages": [{"role": "user", "content": "估算一下"}]});
    let sexpected = convert::estimate_input_tokens(&sbody);
    let r2 = post_json(&client, &format!("{relay}/v1/chat/completions"), &token, &sbody).await;
    assert_eq!(r2.status(), 200);
    let _ = r2.text().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while usage_records(&svc).len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[1].usage_source, "estimated");
    assert_eq!(recs[1].prompt_tokens, sexpected);
    assert_eq!(recs[1].completion_tokens, 0);
    assert!(recs[1].stream);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_anthropic_stream_protocol_and_model() {
    let _home = isolate_home().await;
    let (mock_base, _m, mtx, mh) = start_mock(sse_success_reply(), vec![]).await;
    let cfg = base_cfg(Some("a1"));
    let token = cfg.token.clone();
    let deps = test_deps(fake_account("a1", "tok", true), Some("v3:dt"));
    let (relay, svc, tx, h) = start_relay(cfg, deps, mock_base).await;
    let client = http_client();

    let r = post_json(
        &client,
        &format!("{relay}/v1/messages"),
        &token,
        &json!({"model": "claude-3", "max_tokens": 16, "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(r.status(), 200);
    let _ = r.text().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while usage_records(&svc).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1);
    assert!(recs[0].ok);
    assert_eq!(recs[0].protocol, "anthropic");
    assert_eq!(recs[0].requested_model, "claude-3");
    assert_eq!(recs[0].model, "fast-model");
    assert!(recs[0].stream);

    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_failures_and_count_tokens_exclusion() {
    let _home = isolate_home().await;
    let client = http_client();

    // 11128 渠道拒绝
    let (mb, _m, mtx, mh) = start_mock(
        json_reply(403, json!({"code": 11128, "msg": "prompt fingerprint blocked"})),
        vec![],
    )
    .await;
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, svc, tx, h) = start_relay(
        cfg,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mb,
    )
    .await;
    let r = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &tok,
        &chat_body(false),
    )
    .await;
    assert_eq!(r.status(), 400);
    let _ = r.bytes().await.unwrap();
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1);
    let rec = &recs[0];
    assert!(!rec.ok);
    assert_eq!(rec.error_code.as_deref(), Some("channel_reject"));
    assert_eq!(rec.status, 400);
    assert_eq!(rec.usage_source, "none");
    assert_eq!(rec.prompt_tokens, 0);
    assert_eq!(rec.completion_tokens, 0);
    assert_eq!(rec.total_tokens, 0);

    // 本地 400（messages 为空）
    let r2 = post_json(
        &client,
        &format!("{relay}/v1/chat/completions"),
        &tok,
        &json!({"model": "auto", "messages": []}),
    )
    .await;
    assert_eq!(r2.status(), 400);
    let _ = r2.bytes().await.unwrap();
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 2);
    assert!(!recs[1].ok);
    assert_eq!(recs[1].error_code.as_deref(), Some("invalid_request_error"));
    assert_eq!(recs[1].status, 400);

    // count_tokens 不写记录
    let before = usage_records(&svc).len();
    let ct = post_json(
        &client,
        &format!("{relay}/v1/messages/count_tokens"),
        &tok,
        &json!({"model": "claude-3", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(ct.status(), 200);
    let _ = ct.bytes().await.unwrap();
    assert_eq!(usage_records(&svc).len(), before);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_local_busy_429() {
    let _home = isolate_home().await;
    let mut delayed = sse_success_reply();
    delayed.delay_ms = 300;
    let (mb, mock, mtx, mh) = start_mock(delayed.clone(), vec![]).await;
    *mock.fallback.lock().unwrap() = delayed;
    let mut cfg = base_cfg(Some("a1"));
    cfg.concurrency = 1;
    let tok = cfg.token.clone();
    let policy = RetryPolicy {
        queue_wait_timeout_ms: 100,
        ..fast_retry()
    };
    let (relay, svc, tx, h) = start_relay_with_policy(
        cfg,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mb,
        policy,
    )
    .await;
    let client = http_client();
    let url = format!("{relay}/v1/chat/completions");
    let c2 = client.clone();
    let u2 = url.clone();
    let t2 = tok.clone();
    let task = tokio::spawn(async move { post_json(&c2, &u2, &t2, &chat_body(false)).await });
    let deadline = Instant::now() + Duration::from_secs(2);
    while mock.hits.load(Ordering::Relaxed) < 1 {
        assert!(Instant::now() < deadline, "mock never received first request");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let busy = post_json(&client, &url, &tok, &chat_body(false)).await;
    assert_eq!(busy.status(), 429);
    assert_eq!(busy.json::<Value>().await.unwrap()["error"]["code"], "local_busy");
    let first = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("first request timed out")
        .unwrap();
    assert_eq!(first.status(), 200);
    let _ = first.bytes().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while usage_records(&svc).len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs.iter().filter(|r| r.ok).count(), 1);
    let busy_rec = recs
        .iter()
        .find(|r| r.error_code.as_deref() == Some("local_busy"))
        .expect("local_busy record");
    assert!(!busy_rec.ok);
    assert_eq!(busy_rec.status, 429);
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn usage_record_client_disconnect_writes_single_aborted_record() {
    let _home = isolate_home().await;
    async fn slow_stream() -> Response {
        let s = futures_util::stream::unfold(0u8, |step| async move {
            match step {
                0 => Some((
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(
                        b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"fast-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"first\"}}]}\n\n",
                    )),
                    1,
                )),
                _ => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    None
                }
            }
        });
        Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from_stream(s))
            .unwrap()
    }
    let app = axum::Router::new().route("/v2/chat/completions", post(slow_stream));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mport = listener.local_addr().unwrap().port();
    let (mtx, mrx) = tokio::sync::oneshot::channel::<()>();
    let mh = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = mrx.await;
            })
            .await;
    });
    let mb = format!("http://127.0.0.1:{mport}");
    let cfg = base_cfg(Some("a1"));
    let tok = cfg.token.clone();
    let (relay, svc, tx, h) = start_relay(
        cfg,
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        mb,
    )
    .await;
    let client = http_client();
    {
        let resp = post_json(
            &client,
            &format!("{relay}/v1/chat/completions"),
            &tok,
            &chat_body(true),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let mut bs = resp.bytes_stream();
        let first = bs.next().await;
        assert!(first.is_some());
        // 丢弃响应流，模拟客户端中途断开。
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while (service_active(&svc) != 0 || usage_records(&svc).is_empty())
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 1, "{recs:?}");
    if !recs[0].ok {
        assert_eq!(recs[0].error_code.as_deref(), Some("aborted"));
        assert_eq!(recs[0].status, 0);
    }
    stop_server(tx, h).await;
    stop_server(mtx, mh).await;
}

#[tokio::test]
async fn fetch_official_models_cn_fallback_and_ai_no_fallback() {
    let client = http_client();
    let cn_account = fake_account("a-cn", "tok-cn", true);
    let ai_account = fake_account("a-ai", "tok-ai", false);
    let expected_platform = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };

    // CN：主 500 → 回退 /v2 一次成功；设备票只在 CN 头发送；新黄金头集生效。
    let (base, mock, tx, h) = start_catalog_mock(&[
        (CATALOG_PRIMARY_PATH, 500, "{}".into()),
        (
            CATALOG_FALLBACK_PATH,
            200,
            catalog_ok_body(&["m-b", "m-a"]),
        ),
    ])
    .await;
    let urls = [
        format!("{base}{CATALOG_PRIMARY_PATH}"),
        format!("{base}{CATALOG_FALLBACK_PATH}"),
    ];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let models = official_models::fetch_official_models_with(
        &client,
        &cn_account,
        WbVariant::Cn,
        &url_refs,
        Some("v3:device-ticket"),
    )
    .await
    .unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m-b", "m-a"]
    );
    assert_eq!(models[0].max_input_tokens, Some(200_000));
    assert_eq!(models[0].max_output_tokens, Some(16_000));
    {
        let hits = mock.hits.lock().unwrap();
        // 多 URL 并发拉取：每个候选各打一次，到达顺序不固定，按集合断言。
        assert_eq!(hits.len(), 2);
        let mut paths: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, vec![CATALOG_FALLBACK_PATH, CATALOG_PRIMARY_PATH]);
        let mut req_ids: Vec<String> = Vec::new();
        for (path, headers) in hits.iter() {
            assert_eq!(
                headers.get("x-device-token").map(String::as_str),
                Some("v3:device-ticket"),
                "{path}"
            );
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer tok-cn"),
                "{path}"
            );
            assert_eq!(
                headers.get("accept").map(String::as_str),
                Some("application/json, text/plain, */*"),
                "{path}"
            );
            assert_eq!(
                headers.get("user-agent").map(String::as_str),
                Some("WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-client-version").map(String::as_str),
                Some("5.13.2"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-client-product").map(String::as_str),
                Some("WorkBuddy"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-client-platform").map(String::as_str),
                Some(expected_platform),
                "{path}"
            );
            assert_eq!(
                headers.get("x-product").map(String::as_str),
                Some("SaaS"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-requested-with").map(String::as_str),
                Some("XMLHttpRequest"),
                "{path}"
            );
            assert_eq!(
                headers.get("connection").map(String::as_str),
                Some("close"),
                "{path}"
            );
            assert_eq!(
                headers.get("accept-encoding").map(String::as_str),
                Some("identity"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-user-id").map(String::as_str),
                Some("uid-a-cn"),
                "{path}"
            );
            assert_eq!(
                headers.get("x-domain").map(String::as_str),
                Some("www.workbuddy.cn"),
                "{path}"
            );
            let req_id = headers.get("x-request-id").expect("X-Request-ID");
            assert_eq!(req_id.len(), 32, "{req_id}");
            assert!(req_id
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
            req_ids.push(req_id.clone());
            for removed in [
                "x-ide-version",
                "x-ide-type",
                "x-ide-name",
                "accept-language",
                "x-private-data",
                "traceparent",
                "b3",
                "x-b3-traceid",
                "x-trace-id",
            ] {
                assert!(!headers.contains_key(removed), "{path} {removed}");
            }
            for banned in ["origin", "referer", "cookie", "x-machine-id", "x-session-id"] {
                assert!(!headers.contains_key(banned), "{path} {banned}");
            }
        }
        // 每次 URL 尝试独立 X-Request-ID。
        assert_ne!(req_ids[0], req_ids[1]);
    }
    stop_server(tx, h).await;

    // CN：主返回空清单 → 也回退一次；无设备票时不发送该头。
    let (base, mock, tx, h) = start_catalog_mock(&[
        (CATALOG_PRIMARY_PATH, 200, catalog_ok_body(&[])),
        (CATALOG_FALLBACK_PATH, 500, "{}".into()),
    ])
    .await;
    let urls = [
        format!("{base}{CATALOG_PRIMARY_PATH}"),
        format!("{base}{CATALOG_FALLBACK_PATH}"),
    ];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let err = official_models::fetch_official_models_with(
        &client,
        &cn_account,
        WbVariant::Cn,
        &url_refs,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err, "官方清单为空");
    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.len(), 2);
        assert!(!hits[0].1.contains_key("x-device-token"));
        assert!(!hits[1].1.contains_key("x-device-token"));
    }
    stop_server(tx, h).await;

    // CN：三个端点都 500 → 按序各尝试一次，返回主错误（共 3 次请求）。
    let (base, mock, tx, h) = start_catalog_mock(&[
        (CATALOG_PRIMARY_PATH, 500, "{}".into()),
        (CATALOG_FALLBACK_PATH, 500, "{}".into()),
    ])
    .await;
    let urls = [
        format!("{base}{CATALOG_PRIMARY_PATH}"),
        format!("{base}/v3/config?mirror=1"),
        format!("{base}{CATALOG_FALLBACK_PATH}"),
    ];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let err = official_models::fetch_official_models_with(
        &client,
        &cn_account,
        WbVariant::Cn,
        &url_refs,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("HTTP 500"), "{err}");
    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.len(), 3);
        let mut paths: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec![
                CATALOG_FALLBACK_PATH,
                CATALOG_PRIMARY_PATH,
                CATALOG_PRIMARY_PATH
            ]
        );
    }
    stop_server(tx, h).await;

    // AI：失败不回退（即便兜底端点可用也不请求）；绝不发送设备头。
    let (base, mock, tx, h) = start_catalog_mock(&[
        (CATALOG_PRIMARY_PATH, 500, "{}".into()),
        (
            CATALOG_FALLBACK_PATH,
            200,
            catalog_ok_body(&["must-not-be-hit"]),
        ),
    ])
    .await;
    let urls = [format!("{base}{CATALOG_PRIMARY_PATH}")];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let err = official_models::fetch_official_models_with(
        &client,
        &ai_account,
        WbVariant::Ai,
        &url_refs,
        Some("v3:must-not-send"),
    )
    .await
    .unwrap_err();
    assert!(err.contains("HTTP 500"), "{err}");
    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, CATALOG_PRIMARY_PATH);
        let headers = &hits[0].1;
        assert!(!headers.contains_key("x-device-token"));
        assert!(!headers.contains_key("x-device-token-error"));
        assert_eq!(
            headers.get("accept").map(String::as_str),
            Some("application/json, text/plain, */*")
        );
        assert_eq!(
            headers.get("user-agent").map(String::as_str),
            Some("WorkBuddy/5.13.4 workbuddy-ai/5.13.4 CLI/2.185.0")
        );
        assert_eq!(
            headers.get("x-client-version").map(String::as_str),
            Some("5.13.4")
        );
        assert_eq!(
            headers.get("x-client-product").map(String::as_str),
            Some("workbuddy-ai")
        );
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer tok-ai")
        );
        assert_eq!(
            headers.get("x-domain").map(String::as_str),
            Some("www.workbuddy.ai")
        );
        let req_id = headers.get("x-request-id").expect("X-Request-ID");
        assert_eq!(req_id.len(), 32, "{req_id}");
        for removed in [
            "accept-language",
            "x-ide-version",
            "x-ide-type",
            "x-private-data",
            "traceparent",
            "b3",
            "origin",
            "referer",
            "cookie",
        ] {
            assert!(!headers.contains_key(removed), "{removed}");
        }
        assert_eq!(
            headers.get("accept-encoding").map(String::as_str),
            Some("identity")
        );
        assert_eq!(
            headers.get("connection").map(String::as_str),
            Some("close")
        );
    }
    stop_server(tx, h).await;

    // AI 成功路径同样只取一份清单。
    let (base, mock, tx, h) = start_catalog_mock(&[(
        CATALOG_PRIMARY_PATH,
        200,
        catalog_ok_body(&["ai-m1"]),
    )])
    .await;
    let urls = [format!("{base}{CATALOG_PRIMARY_PATH}")];
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let models = official_models::fetch_official_models_with(
        &client,
        &ai_account,
        WbVariant::Ai,
        &url_refs,
        None,
    )
    .await
    .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "ai-m1");
    assert_eq!(mock.hits.lock().unwrap().len(), 1);
    stop_server(tx, h).await;
}

#[tokio::test]
async fn official_catalog_reports_none_stale_live_and_cache_without_err() {
    let _home = isolate_home().await;

    // 无绑定账号 → variant null + source none + error，不联网。
    let svc_no_account = RelayService::new_for_test(
        base_cfg(None),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    let no_account = svc_no_account.official_catalog(true).await;
    assert_eq!(no_account["variant"], Value::Null);
    assert_eq!(no_account["source"], "none");
    assert_eq!(no_account["models"].as_array().unwrap().len(), 0);
    assert_eq!(no_account["fetchedAt"], Value::Null);
    assert_eq!(no_account["error"], "请先绑定账号");

    // 官方 500 + 无缓存 → source none + error 非空（业务失败不 Err、不阻塞）。
    let (base, mock, tx, h) = start_catalog_mock(&[
        (CATALOG_PRIMARY_PATH, 500, "{}".into()),
        (CATALOG_FALLBACK_PATH, 500, "{}".into()),
    ])
    .await;
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    svc.set_catalog_urls_for_test(vec![
        format!("{base}{CATALOG_PRIMARY_PATH}"),
        format!("{base}{CATALOG_FALLBACK_PATH}"),
    ]);
    let none = svc.official_catalog(true).await;
    assert_eq!(none["variant"], "cn");
    assert_eq!(none["source"], "none");
    assert_eq!(none["models"].as_array().unwrap().len(), 0);
    assert_eq!(none["fetchedAt"], Value::Null);
    assert!(
        none["error"]
            .as_str()
            .is_some_and(|e| e.contains("HTTP 500")),
        "{none}"
    );
    assert_eq!(mock.hits.lock().unwrap().len(), 2);

    // 官方 500 + 有旧缓存 → source stale，旧列表照常返回，error 非空。
    svc.set_official_models_for_test(WbVariant::Cn, vec![official_model("cached-m1")]);
    let stale = svc.official_catalog(true).await;
    assert_eq!(stale["variant"], "cn");
    assert_eq!(stale["source"], "stale");
    assert_eq!(stale["models"][0]["id"], "cached-m1");
    assert!(stale["fetchedAt"].as_i64().is_some());
    assert!(
        stale["error"]
            .as_str()
            .is_some_and(|e| e.contains("HTTP 500")),
        "{stale}"
    );
    assert_eq!(mock.hits.lock().unwrap().len(), 4);

    // 官方成功 → live；随后 refresh=false 命中内存缓存（cache），不再发请求。
    mock.replies.lock().unwrap().insert(
        CATALOG_PRIMARY_PATH.to_string(),
        (200, catalog_ok_body(&["live-a", "live-b"])),
    );
    let live = svc.official_catalog(true).await;
    assert_eq!(live["variant"], "cn");
    assert_eq!(live["source"], "live");
    assert_eq!(live["error"], Value::Null);
    let ids: Vec<&str> = live["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["live-a", "live-b"]);
    let after_live = mock.hits.lock().unwrap().len();
    // 并发拉取：主 URL 成功时兜底 URL 也已被并发请求过一次（之前串行短路只打 1 次）。
    assert_eq!(after_live, 6);
    assert!(svc.official_names(WbVariant::Cn).contains("live-a"));

    let cached = svc.official_catalog(false).await;
    assert_eq!(cached["source"], "cache");
    assert_eq!(cached["error"], Value::Null);
    assert_eq!(cached["models"][0]["id"], "live-a");
    assert_eq!(mock.hits.lock().unwrap().len(), after_live);

    stop_server(tx, h).await;
}

#[tokio::test]
async fn active_variant_awaits_config_write_lock() {
    let _home = isolate_home().await;
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    svc.set_official_models_for_test(WbVariant::Cn, vec![official_model("m-locked")]);

    let guard = svc.config.write().await;
    let svc_for_task = svc.clone();
    let waiter = tokio::spawn(async move { svc_for_task.active_variant().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !waiter.is_finished(),
        "active_variant 在写锁竞争时必须等待读锁而不是立即返回 None"
    );
    drop(guard);
    let variant = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(variant, Some(WbVariant::Cn));

    let names = active_official_names(&svc).await;
    assert!(names.contains("m-locked"), "{names:?}");
    assert_eq!(svc.active_variant_sync(), Some(WbVariant::Cn));
}

#[tokio::test]
async fn stream_idle_timeout_records_failed_usage_not_fake_ok() {
    let _home = isolate_home().await;
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(1));
    for protocol in [Protocol::OpenAi, Protocol::Anthropic] {
        let guard = UsageGuard::new(
            svc.usage_log().clone(),
            protocol,
            "m-req".to_string(),
            "m-res".to_string(),
            true,
            9,
            Some("a1".to_string()),
        );
        let permit = sem.clone().acquire_owned().await.unwrap();
        let stream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = reqwest::Result<axum::body::Bytes>> + Send>,
        > = Box::pin(futures_util::stream::pending());
        let mut state = BridgeState {
            _permit: permit,
            _in_flight: InFlightGuard(Arc::new(AtomicUsize::new(0))),
            stream,
            buf: SseBuffer::default(),
            anth: None,
            protocol,
            finished: false,
            pending: VecDeque::new(),
            guard: Some(guard),
            usage: None,
        };
        state.finish_timeout();
        assert!(state.finished);
        assert_eq!(state.pending.len(), 1, "超时必须产出错误帧");
        drop(state);
    }
    let recs = usage_records(&svc);
    assert_eq!(recs.len(), 2, "{recs:?}");
    for (rec, protocol) in recs.iter().zip(["openai", "anthropic"]) {
        assert!(!rec.ok);
        assert_eq!(rec.protocol, protocol);
        assert_eq!(rec.status, 200);
        assert_eq!(rec.error_code.as_deref(), Some("upstream_timeout"));
        assert_eq!(rec.usage_source, "none");
        assert_eq!(rec.prompt_tokens, 0);
        assert_eq!(rec.completion_tokens, 0);
        assert_eq!(rec.total_tokens, 0);
    }
}

fn expired_catalog_ts() -> i64 {
    crate::modules::config::now_ms()
        - (official_models::OFFICIAL_MODELS_TTL_SECS + 10) * 1000
}

/// 缓存过期但有旧数据：`refresh=false` 必须立即返回旧数据（source=stale、error=null），
/// 并在后台刷新（不阻塞调用方）；后台成功后内存与磁盘缓存都换成新清单。
#[tokio::test]
async fn official_catalog_stale_cache_returns_old_immediately_and_refreshes_in_background() {
    let _home = isolate_home().await;
    let (base, mock, tx, h) = start_catalog_mock(&[(
        CATALOG_PRIMARY_PATH,
        200,
        catalog_ok_body(&["fresh-a", "fresh-b"]),
    )])
    .await;
    mock.delays
        .lock()
        .unwrap()
        .insert(CATALOG_PRIMARY_PATH.to_string(), 400);
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    svc.set_catalog_urls_for_test(vec![format!("{base}{CATALOG_PRIMARY_PATH}")]);
    let stale_at = expired_catalog_ts();
    svc.set_official_models_fetched_at_for_test(
        WbVariant::Cn,
        vec![official_model("old-m1")],
        stale_at,
    );

    let started = Instant::now();
    let resp = svc.official_catalog(false).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "过期缓存应秒回旧数据，实际耗时 {elapsed:?}: {resp}"
    );
    assert_eq!(resp["source"], "stale", "{resp}");
    assert_eq!(resp["error"], Value::Null, "{resp}");
    assert_eq!(resp["models"][0]["id"], "old-m1", "{resp}");
    assert_eq!(resp["fetchedAt"].as_i64(), Some(stale_at), "{resp}");

    // 后台刷新完成（mock 延迟 400ms）后缓存换成新数据，并落盘。
    let mut refreshed = false;
    for _ in 0..150 {
        if svc.official_names(WbVariant::Cn).contains("fresh-a") {
            refreshed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        refreshed,
        "后台刷新未更新清单: {:?}",
        svc.official_names(WbVariant::Cn)
    );
    let after = svc.official_catalog(false).await;
    assert_eq!(after["source"], "cache", "{after}");
    assert_eq!(after["models"][0]["id"], "fresh-a", "{after}");
    let disk = official_models::load_catalog_cache(&crate::modules::config::store_dir());
    assert!(disk.cn.models.iter().any(|m| m.id == "fresh-a"));
    stop_server(tx, h).await;
}

/// 过期缓存的后台刷新失败：旧缓存原样保留（models / fetchedAt 不变），不丢数据。
#[tokio::test]
async fn official_catalog_stale_background_failure_keeps_old_cache() {
    let _home = isolate_home().await;
    let (base, mock, tx, h) =
        start_catalog_mock(&[(CATALOG_PRIMARY_PATH, 500, "{}".into())]).await;
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    svc.set_catalog_urls_for_test(vec![format!("{base}{CATALOG_PRIMARY_PATH}")]);
    let stale_at = expired_catalog_ts();
    svc.set_official_models_fetched_at_for_test(
        WbVariant::Cn,
        vec![official_model("old-m1")],
        stale_at,
    );

    let resp = svc.official_catalog(false).await;
    assert_eq!(resp["source"], "stale", "{resp}");
    assert_eq!(resp["error"], Value::Null, "{resp}");
    assert_eq!(resp["models"][0]["id"], "old-m1", "{resp}");

    // 等后台刷新真的发出请求并失败结束。
    let mut hit = false;
    for _ in 0..100 {
        if !mock.hits.lock().unwrap().is_empty() {
            hit = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(hit, "过期缓存必须触发后台刷新");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let after = svc.official_catalog(false).await;
    assert_eq!(after["source"], "stale", "{after}");
    assert_eq!(after["error"], Value::Null, "{after}");
    assert_eq!(after["models"][0]["id"], "old-m1", "{after}");
    assert_eq!(
        after["fetchedAt"].as_i64(),
        Some(stale_at),
        "失败的后台刷新不得改写 fetchedAt: {after}"
    );
    assert_eq!(svc.official_names(WbVariant::Cn).len(), 1);
    stop_server(tx, h).await;
}

/// 完全无缓存（冷启动）：`refresh=false` 仍同步等待拉取，直接返回 live。
#[tokio::test]
async fn official_catalog_without_cache_fetches_synchronously() {
    let _home = isolate_home().await;
    let (base, mock, tx, h) = start_catalog_mock(&[(
        CATALOG_PRIMARY_PATH,
        200,
        catalog_ok_body(&["cold-a", "cold-b"]),
    )])
    .await;
    let svc = RelayService::new_for_test(
        base_cfg(Some("a1")),
        test_deps(fake_account("a1", "tok", true), Some("v3:dt")),
        "http://127.0.0.1:1".into(),
        fast_retry(),
    );
    svc.set_catalog_urls_for_test(vec![format!("{base}{CATALOG_PRIMARY_PATH}")]);

    let resp = svc.official_catalog(false).await;
    assert_eq!(resp["source"], "live", "{resp}");
    assert_eq!(resp["error"], Value::Null, "{resp}");
    let ids: Vec<&str> = resp["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["cold-a", "cold-b"]);
    assert!(resp["fetchedAt"].as_i64().is_some());
    assert_eq!(mock.hits.lock().unwrap().len(), 1);

    let cached = svc.official_catalog(false).await;
    assert_eq!(cached["source"], "cache", "{cached}");
    assert_eq!(mock.hits.lock().unwrap().len(), 1);
    stop_server(tx, h).await;
}

#[test]
fn empty_cached_catalog_is_not_treated_as_usable_stale_data() {
    assert!(!super::has_cached_catalog(&[], 1_700_000_000_000));
    assert!(!super::has_cached_catalog(&[], 0));
}
