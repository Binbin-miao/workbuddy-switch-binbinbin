//! 本机回环双协议模型中继：协议转换、渠道指纹清洗与风控策略参考了
//! dsh-connect-workbuddy、WorkBuddy-Switch2api、magpie 等 MIT 开源项目的公开行为设计。
//! 第三方版权声明与许可正文见仓库根 `THIRD_PARTY_NOTICES.md`。

pub mod config;
pub(crate) mod auth;
pub(crate) mod convert;
pub(crate) mod errors;
pub(crate) mod headers;
pub(crate) mod sanitize;
pub(crate) mod sse;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::modules::account;
use crate::modules::official;
use crate::modules::official_chat;
use crate::modules::variant::WbVariant;

pub use config::{generate_relay_token, RelayConfig, RelayConfigPatch};
pub use errors::{classify_upstream, token_fingerprint, CooldownTracker, UpstreamClass};
pub use sse::{aggregate_openai_chunks, AnthropicSseState, SseBuffer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    OpenAi,
    Anthropic,
}

pub type DeviceTokenFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>;

#[derive(Clone)]
pub struct RelayDeps {
    pub account_lookup: Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>,
    pub device_token: Arc<dyn Fn() -> DeviceTokenFuture + Send + Sync>,
}

#[derive(Clone, Debug)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub model_busy_delays_ms: Vec<u64>,
    pub server_retry_delay_ms: u64,
    pub queue_wait_timeout_ms: u64,
}

pub const MAX_UPSTREAM_ATTEMPTS: usize = 4;
pub const LOCAL_BUSY_QUEUE_TIMEOUT_MS: u64 = 60_000;

const BUILTIN_MODELS: &[&str] = &["auto", "fast-model"];

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct RelayService {
    config: Arc<tokio::sync::RwLock<RelayConfig>>,
    client: reqwest::Client,
    deps: RelayDeps,
    retry: RetryPolicy,
    upstream_base_override: Option<String>,
    cooldowns: Mutex<CooldownTracker>,
    stream_sem: Mutex<Arc<tokio::sync::Semaphore>>,
    active_requests: Arc<AtomicUsize>,
    total_requests: AtomicU64,
}

impl RelayService {
    pub fn new(config: RelayConfig) -> Arc<Self> {
        let deps = RelayDeps {
            account_lookup: Arc::new(account::find_account),
            device_token: Arc::new(|| {
                Box::pin(crate::modules::device_token::current_with_ttl(
                    Duration::from_secs(120),
                ))
            }),
        };
        Self::build(
            config,
            deps,
            None,
            RetryPolicy {
                max_attempts: MAX_UPSTREAM_ATTEMPTS,
                model_busy_delays_ms: vec![2000, 5000],
                server_retry_delay_ms: 500,
                queue_wait_timeout_ms: LOCAL_BUSY_QUEUE_TIMEOUT_MS,
            },
        )
    }

    fn build(
        config: RelayConfig,
        deps: RelayDeps,
        upstream_base_override: Option<String>,
        retry: RetryPolicy,
    ) -> Arc<Self> {
        let concurrency = config
            .concurrency
            .clamp(config::MIN_CONCURRENCY, config::MAX_CONCURRENCY)
            as usize;
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("build relay http client");
        Arc::new(Self {
            config: Arc::new(tokio::sync::RwLock::new(config)),
            client,
            deps,
            retry,
            upstream_base_override,
            cooldowns: Mutex::new(CooldownTracker::new()),
            stream_sem: Mutex::new(Arc::new(tokio::sync::Semaphore::new(concurrency))),
            active_requests: Arc::new(AtomicUsize::new(0)),
            total_requests: AtomicU64::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        config: RelayConfig,
        deps: RelayDeps,
        upstream_base: String,
        retry: RetryPolicy,
    ) -> Arc<Self> {
        Self::build(config, deps, Some(upstream_base), retry)
    }

    pub async fn update_config(&self, cfg: RelayConfig) {
        let old_concurrency = self.config.read().await.concurrency;
        *self.config.write().await = cfg.clone();
        if old_concurrency != cfg.concurrency {
            let new_sem = Arc::new(tokio::sync::Semaphore::new(
                cfg.concurrency
                    .clamp(config::MIN_CONCURRENCY, config::MAX_CONCURRENCY)
                    as usize,
            ));
            {
                if let Ok(mut slot) = self.stream_sem.lock() {
                    *slot = new_sem;
                }
            }
        }
    }

    pub async fn config_snapshot(&self) -> RelayConfig {
        self.config.read().await.clone()
    }

    pub fn runtime_stats(&self) -> (usize, u64) {
        (
            self.active_requests.load(Ordering::Relaxed),
            self.total_requests.load(Ordering::Relaxed),
        )
    }

    pub async fn status_json(
        &self,
        running: bool,
        bound_port: Option<u16>,
        last_error: Option<String>,
    ) -> Value {
        let cfg = self.config_snapshot().await;
        let (active, total) = self.runtime_stats();
        json!({
            "running": running,
            "url": if running {
                bound_port.map(|p| format!("http://127.0.0.1:{p}")).map(Value::String).unwrap_or(Value::Null)
            } else {
                Value::Null
            },
            "port": cfg.port,
            "token": cfg.token,
            "accountId": cfg.account_id,
            "autoStart": cfg.auto_start,
            "concurrency": cfg.concurrency,
            "defaultModel": cfg.default_model,
            "modelMap": cfg.model_map,
            "scrub11128": cfg.scrub_11128,
            "retry11128": cfg.retry_11128,
            "activeStreams": active,
            "totalRequests": total,
            "lastError": last_error,
        })
    }

    pub fn router(service: Arc<RelayService>) -> Router {
        Router::new()
            .route("/healthz", get(healthz_handler))
            .route("/v1/models", get(models_list_handler))
            .route("/v1/models/:id", get(models_get_handler))
            .route("/v1/chat/completions", post(chat_completions_handler))
            .route("/v1/messages", post(anthropic_messages_handler))
            .route("/v1/messages/count_tokens", post(count_tokens_handler))
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .layer(axum::middleware::from_fn_with_state(
                service.clone(),
                auth::guard_mw,
            ))
            .with_state(service)
    }

    pub async fn serve_with_listener(
        listener: tokio::net::TcpListener,
        service: Arc<RelayService>,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(), String> {
        axum::serve(listener, Self::router(service))
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(|e| e.to_string())
    }
}

pub async fn serve_with_listener(
    listener: tokio::net::TcpListener,
    service: Arc<RelayService>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    RelayService::serve_with_listener(listener, service, shutdown).await
}

pub fn router(service: Arc<RelayService>) -> Router {
    RelayService::router(service)
}

pub async fn probe_loopback(port: u16, token: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| "本地回环自检客户端初始化失败".to_string())?;
    let base = format!("http://127.0.0.1:{port}");
    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .map_err(|_| "本地回环健康检查失败：无法连接本地接口".to_string())?;
    if health.status() != StatusCode::OK {
        return Err(format!("本地回环健康检查失败：HTTP {}", health.status().as_u16()));
    }
    let health_json: Value = health
        .json()
        .await
        .map_err(|_| "本地回环健康检查失败：响应不是有效 JSON".to_string())?;
    if health_json.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("本地回环健康检查失败：ok 字段不为 true".to_string());
    }

    let models = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| "本地 token 校验失败：请求模型列表未连通".to_string())?;
    if models.status() != StatusCode::OK {
        return Err(format!(
            "本地 token 校验失败：模型列表返回 HTTP {}",
            models.status().as_u16()
        ));
    }
    let models_json: Value = models
        .json()
        .await
        .map_err(|_| "本地 token 校验失败：模型列表不是有效 JSON".to_string())?;
    let count = models_json
        .get("data")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .map(|arr| arr.len())
        .ok_or_else(|| "本地 token 校验失败：模型列表为空".to_string())?;
    Ok(json!({"ok": true, "models": count}))
}

fn known_models(cfg: &RelayConfig) -> BTreeSet<String> {
    let mut set: BTreeSet<String> = BUILTIN_MODELS.iter().map(|s| s.to_string()).collect();
    let def = cfg.default_model.trim();
    if !def.is_empty() {
        set.insert(def.to_string());
    }
    for k in cfg.model_map.keys() {
        if !k.trim().is_empty() {
            set.insert(k.clone());
        }
    }
    set
}

async fn healthz_handler() -> Response {
    Json(json!({"ok": true})).into_response()
}

async fn models_list_handler(State(service): State<Arc<RelayService>>) -> Response {
    let cfg = service.config_snapshot().await;
    let data: Vec<Value> = known_models(&cfg)
        .into_iter()
        .map(|m| json!({"id": m, "object": "model", "created": 1700000000u64, "owned_by": "workbuddy"}))
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn models_get_handler(
    State(service): State<Arc<RelayService>>,
    Path(id): Path<String>,
) -> Response {
    let cfg = service.config_snapshot().await;
    if known_models(&cfg).contains(&id) {
        return Json(json!({"id": id, "object": "model", "created": 1700000000u64, "owned_by": "workbuddy"}))
            .into_response();
    }
    errors::local_error_response(
        Protocol::OpenAi,
        404,
        "model_not_found",
        "invalid_request_error",
        "model not found",
        None,
    )
}

fn parse_json_object_or_400(body: &axum::body::Bytes, protocol: Protocol) -> Result<Value, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(errors::local_error_response(
            protocol,
            400,
            "invalid_request_error",
            "invalid_request_error",
            "请求体必须是合法的 JSON 对象",
            None,
        )),
    }
}

async fn chat_completions_handler(
    State(service): State<Arc<RelayService>>,
    body: axum::body::Bytes,
) -> Response {
    let raw = match parse_json_object_or_400(&body, Protocol::OpenAi) {
        Ok(v) => v,
        Err(r) => return r,
    };
    run_chat(service, raw, Protocol::OpenAi).await
}

async fn anthropic_messages_handler(
    State(service): State<Arc<RelayService>>,
    body: axum::body::Bytes,
) -> Response {
    let raw = match parse_json_object_or_400(&body, Protocol::Anthropic) {
        Ok(v) => v,
        Err(r) => return r,
    };
    run_chat(service, raw, Protocol::Anthropic).await
}

async fn count_tokens_handler(
    State(service): State<Arc<RelayService>>,
    body: axum::body::Bytes,
) -> Response {
    let _ = service;
    let raw = match parse_json_object_or_400(&body, Protocol::Anthropic) {
        Ok(v) => v,
        Err(r) => return r,
    };
    Json(json!({"input_tokens": convert::estimate_input_tokens(&raw)})).into_response()
}

fn class_spec(
    protocol: Protocol,
    class: UpstreamClass,
    fallback_status: u16,
) -> (u16, &'static str, &'static str) {
    match class {
        UpstreamClass::ChannelPrompt
        | UpstreamClass::ChannelConversationId
        | UpstreamClass::ChannelFirstMessage => (400, "channel_reject", "invalid_request_error"),
        UpstreamClass::PolicyReject => (400, "policy_reject", "invalid_request_error"),
        UpstreamClass::AccountRestricted => (429, "account_restricted", "rate_limit_error"),
        UpstreamClass::SoftRate => (429, "rate_limit_error", "rate_limit_error"),
        UpstreamClass::ModelBusy => (
            503,
            "model_busy",
            if protocol == Protocol::OpenAi {
                "server_error"
            } else {
                "overloaded_error"
            },
        ),
        UpstreamClass::SessionDead => (
            401,
            "session_dead",
            if protocol == Protocol::OpenAi {
                "invalid_request_error"
            } else {
                "authentication_error"
            },
        ),
        UpstreamClass::AuthEdge => (
            401,
            "upstream_auth_error",
            if protocol == Protocol::OpenAi {
                "invalid_request_error"
            } else {
                "authentication_error"
            },
        ),
        UpstreamClass::HardCredit => (429, "insufficient_quota", "rate_limit_error"),
        UpstreamClass::ContextTooLong => (400, "context_length_exceeded", "invalid_request_error"),
        UpstreamClass::ModelNotFound => (400, "model_not_found", "invalid_request_error"),
        UpstreamClass::ModelTier => (403, "model_tier_not_allowed", "permission_error"),
        UpstreamClass::Server => (
            if fallback_status >= 500 {
                fallback_status
            } else {
                502
            },
            "upstream_server_error",
            if protocol == Protocol::OpenAi {
                "server_error"
            } else {
                "api_error"
            },
        ),
        UpstreamClass::ClientOther => {
            let st = if (400..=499).contains(&fallback_status) {
                fallback_status
            } else {
                502
            };
            let err_type = if protocol == Protocol::Anthropic && st >= 500 {
                "api_error"
            } else {
                "invalid_request_error"
            };
            (st, "upstream_error", err_type)
        }
    }
}

fn class_message(class: UpstreamClass) -> &'static str {
    match class {
        UpstreamClass::ChannelPrompt
        | UpstreamClass::ChannelConversationId
        | UpstreamClass::ChannelFirstMessage => "上游渠道门禁拒绝了当前提示词或会话形态",
        UpstreamClass::PolicyReject => "上游拒绝了当前请求内容（纯内容策略拒绝，不冷却账号）",
        UpstreamClass::AccountRestricted => "上游检测到账号异常行为，已记录递增冷却",
        UpstreamClass::SoftRate => "上游触发频率或配额限流，请按 Retry-After 稍后重试",
        UpstreamClass::ModelBusy => "上游模型繁忙，自动重试后仍未成功",
        UpstreamClass::SessionDead => "上游会话已失效或吊销，请重新登录账号（不会自动刷新凭据）",
        UpstreamClass::AuthEdge => "上游返回鉴权拒绝（HTTP 401），已短暂冷却防连击",
        UpstreamClass::HardCredit => "账号积分或额度不足",
        UpstreamClass::ContextTooLong => "请求上下文超出模型长度上限",
        UpstreamClass::ModelNotFound => "上游模型不存在或不可用",
        UpstreamClass::ModelTier => "当前账号套餐无权使用该模型",
        UpstreamClass::Server => "上游服务异常（5xx），自动重试后仍未成功",
        UpstreamClass::ClientOther => "上游返回未归类的请求错误",
    }
}

fn map_class_to_local(
    protocol: Protocol,
    class: UpstreamClass,
    fallback_status: u16,
    _upstream_body: &str,
    retry_after_secs: Option<u64>,
) -> Response {
    let (status, code, err_type) = class_spec(protocol, class, fallback_status);
    let retry_after = match class {
        UpstreamClass::ModelBusy => Some(retry_after_secs.unwrap_or(30)),
        UpstreamClass::AuthEdge => Some(retry_after_secs.unwrap_or(60)),
        UpstreamClass::AccountRestricted | UpstreamClass::SoftRate => {
            Some(retry_after_secs.unwrap_or(if class == UpstreamClass::SoftRate { 600 } else { 10800 }))
        }
        _ => None,
    };
    errors::local_error_response(
        protocol,
        status,
        code,
        err_type,
        class_message(class),
        retry_after,
    )
}

struct BridgeState {
    _permit: tokio::sync::OwnedSemaphorePermit,
    _in_flight: InFlightGuard,
    stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<axum::body::Bytes>> + Send>>,
    buf: SseBuffer,
    anth: Option<AnthropicSseState>,
    protocol: Protocol,
    finished: bool,
    pending: VecDeque<Event>,
}

impl BridgeState {
    fn push_error_event(&mut self, code: &str, err_type: &str, message: &str) {
        match self.protocol {
            Protocol::OpenAi => {
                self.pending.push_back(
                    Event::default().data(
                        json!({"error": {"message": message, "type": err_type, "code": code}})
                            .to_string(),
                    ),
                );
            }
            Protocol::Anthropic => {
                self.pending.push_back(
                    Event::default().event("error").data(
                        json!({
                            "type": "error",
                            "error": {"type": err_type, "message": format!("[{code}] {message}")}
                        })
                        .to_string(),
                    ),
                );
            }
        }
    }

    fn handle_payload(&mut self, payload: &str) {
        if payload.trim() == "[DONE]" {
            match self.protocol {
                Protocol::OpenAi => self.pending.push_back(Event::default().data("[DONE]")),
                Protocol::Anthropic => {
                    if let Some(anth) = self.anth.as_mut() {
                        let evs = anth.finish();
                        for (name, val) in evs {
                            self.pending.push_back(
                                Event::default().event(name.as_str()).data(val.to_string()),
                            );
                        }
                    }
                }
            }
            self.finished = true;
            return;
        }

        if self.protocol == Protocol::OpenAi {
            if let Some(c) = errors::business_code(payload).filter(|c| *c != 0) {
                let class = classify_upstream(200, payload);
                let (_, code, err_type) = class_spec(Protocol::OpenAi, class, 502);
                let _ = c;
                self.push_error_event(code, err_type, class_message(class));
                self.finished = true;
                return;
            }
            self.pending
                .push_back(Event::default().data(payload.to_string()));
            return;
        }

        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let json_code = val
            .get("code")
            .and_then(|c| c.as_i64().or_else(|| c.as_str().and_then(|s| s.parse().ok())));
        if let Some(c) = json_code.filter(|c| *c != 0) {
            let class = classify_upstream(200, payload);
            let (_, code, err_type) = class_spec(Protocol::Anthropic, class, 502);
            let _ = c;
            self.push_error_event(code, err_type, class_message(class));
            self.finished = true;
            return;
        }
        if let Some(anth) = self.anth.as_mut() {
            let evs = anth.feed(&val);
            for (name, data) in evs {
                self.pending
                    .push_back(Event::default().event(name.as_str()).data(data.to_string()));
            }
        }
    }

    fn push_transport_error(&mut self) {
        match self.protocol {
            Protocol::OpenAi => self.push_error_event(
                "upstream_stream_interrupted",
                "server_error",
                "upstream stream interrupted",
            ),
            Protocol::Anthropic => {
                self.push_error_event("upstream_stream_interrupted", "api_error", "upstream stream interrupted")
            }
        }
    }

    fn finish_eof(&mut self) {
        let payloads = self.buf.flush();
        for p in payloads {
            self.handle_payload(&p);
            if self.finished {
                break;
            }
        }
        if !self.finished {
            if let Some(anth) = self.anth.as_mut() {
                let evs = anth.finish();
                for (name, data) in evs {
                    self.pending
                        .push_back(Event::default().event(name.as_str()).data(data.to_string()));
                }
            }
            self.finished = true;
        }
    }
}

fn build_sse_response(
    permit: tokio::sync::OwnedSemaphorePermit,
    in_flight: InFlightGuard,
    resp: reqwest::Response,
    protocol: Protocol,
    model: String,
    estimated_input_tokens: u64,
) -> Response {
    let anth = if protocol == Protocol::Anthropic {
        Some(AnthropicSseState::new(model, estimated_input_tokens))
    } else {
        None
    };
    let state = BridgeState {
        _permit: permit,
        _in_flight: in_flight,
        stream: Box::pin(resp.bytes_stream()),
        buf: SseBuffer::default(),
        anth,
        protocol,
        finished: false,
        pending: VecDeque::new(),
    };
    let stream = futures_util::stream::unfold(state, |mut st: BridgeState| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                return Some((Ok::<_, std::convert::Infallible>(ev), st));
            }
            if st.finished {
                return None;
            }
            let fut = st.stream.next();
            let next = tokio::time::timeout(Duration::from_secs(300), fut).await;
            match next {
                Ok(Some(Ok(bytes))) => {
                    let payloads = st.buf.feed(&bytes);
                    for p in payloads {
                        st.handle_payload(&p);
                        if st.finished {
                            break;
                        }
                    }
                }
                Ok(Some(Err(_))) => {
                    st.push_transport_error();
                    st.finished = true;
                }
                Ok(None) | Err(_) => {
                    st.finish_eof();
                }
            }
        }
    });
    Sse::new(stream).into_response()
}

fn record_cooldown_for_class(
    service: &RelayService,
    account_id: &str,
    class: UpstreamClass,
    retry_after_hdr: Option<&str>,
) -> u64 {
    let now = Instant::now();
    match class {
        UpstreamClass::AccountRestricted | UpstreamClass::SoftRate | UpstreamClass::AuthEdge => {
            service
                .cooldowns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record(account_id, class, now, retry_after_hdr)
        }
        UpstreamClass::SessionDead => 0,
        _ => 0,
    }
}

fn process_nonstream_payload(payload: &str, chunks: &mut Vec<Value>) -> Option<UpstreamClass> {
    if payload.trim() == "[DONE]" {
        return None;
    }
    if errors::business_code(payload).is_some_and(|c| c != 0) {
        return Some(classify_upstream(200, payload));
    }
    if let Ok(v) = serde_json::from_str::<Value>(payload) {
        chunks.push(v);
    }
    None
}

async fn run_chat(service: Arc<RelayService>, raw: Value, protocol: Protocol) -> Response {
    service.total_requests.fetch_add(1, Ordering::Relaxed);
    let valid_messages = raw
        .get("messages")
        .and_then(Value::as_array)
        .map(|arr| !arr.is_empty())
        .unwrap_or(false);
    if !raw.is_object() || !valid_messages {
        return errors::local_error_response(
            protocol,
            400,
            "invalid_request_error",
            "invalid_request_error",
            "messages 必须是非空数组",
            None,
        );
    }

    let cfg0 = service.config_snapshot().await;
    let client_req_model = raw
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let resolved_model = config::resolve_model(&client_req_model, &cfg0);
    let client_wants_stream = raw.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let clean_base = if protocol == Protocol::OpenAi {
        raw.clone()
    } else {
        match convert::anthropic_request_to_openai(&raw, &cfg0) {
            Ok(v) => v,
            Err(msg) => {
                return errors::local_error_response(
                    protocol,
                    400,
                    "invalid_request_error",
                    "invalid_request_error",
                    &msg,
                    None,
                );
            }
        }
    };
    let estimated_input_tokens = convert::estimate_input_tokens(&raw);

    let sem: Arc<tokio::sync::Semaphore> = {
        service
            .stream_sem
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    let acquire = tokio::time::timeout(
        Duration::from_millis(service.retry.queue_wait_timeout_ms),
        sem.acquire_owned(),
    )
    .await;
    let server_err_type = if protocol == Protocol::OpenAi {
        "server_error"
    } else {
        "api_error"
    };
    let permit = match acquire {
        Ok(Ok(p)) => p,
        Ok(Err(_)) => {
            return errors::local_error_response(
                protocol,
                503,
                "upstream_error",
                server_err_type,
                "本地并发信号量已关闭",
                None,
            );
        }
        Err(_) => {
            return errors::local_error_response(
                protocol,
                429,
                "local_busy",
                "rate_limit_error",
                "本地接口并发已满（默认上限 1），请稍后重试",
                Some(10),
            );
        }
    };
    service.active_requests.fetch_add(1, Ordering::Relaxed);
    let in_flight = InFlightGuard(service.active_requests.clone());

    let conv_id = {
        let msgs_ref = clean_base.get("messages").unwrap_or(&Value::Null);
        headers::derive_conversation_id(
            &cfg0.account_id.clone().unwrap_or_default(),
            &resolved_model,
            msgs_ref,
        )
    };
    let conv_req_id = headers::derive_conversation_request_id(
        &conv_id,
        clean_base.get("messages").unwrap_or(&Value::Null),
    );

    let mut attempts: usize = 0;
    let mut channel_rung: usize = 0;
    let mut model_busy_retries: usize = 0;
    let mut transient_retries: usize = 0;
    let mut last_class = UpstreamClass::Server;
    let mut last_status: u16 = 502;
    let auth_err_type = if protocol == Protocol::OpenAi {
        "invalid_request_error"
    } else {
        "authentication_error"
    };

    'attempt: loop {
        if attempts >= MAX_UPSTREAM_ATTEMPTS {
            return map_class_to_local(protocol, last_class, last_status, "", None);
        }

        let cfg = service.config_snapshot().await;
        let account_id = match cfg.account_id.clone().filter(|s| !s.trim().is_empty()) {
            Some(a) => a,
            None => {
                return errors::local_error_response(
                    protocol,
                    400,
                    "account_not_configured",
                    "invalid_request_error",
                    "请先在页面选择并保存绑定账号",
                    None,
                );
            }
        };
        let acc = match (service.deps.account_lookup)(&account_id) {
            Some(a) => a,
            None => {
                return errors::local_error_response(
                    protocol,
                    400,
                    "account_not_found",
                    "invalid_request_error",
                    "绑定账号不存在，请重新选择账号",
                    None,
                );
            }
        };
        if acc.get("needs_relogin").and_then(Value::as_bool) == Some(true) {
            return errors::local_error_response(
                protocol,
                401,
                "account_needs_relogin",
                auth_err_type,
                "账号已被标记需重新登录，请先在应用内重新登录该账号",
                None,
            );
        }
        let resolved = crate::modules::at_rest::client_backed_account(&acc)
            .await
            .unwrap_or_else(|| acc.clone());
        if let Some(err_msg) = account::envelope_token_error(&resolved) {
            let short: String = err_msg.chars().take(120).collect();
            return errors::local_error_response(
                protocol,
                401,
                "token_unavailable",
                auth_err_type,
                &short,
                None,
            );
        }
        let access_token = match account::get_str(&resolved, "access_token") {
            Some(t) => t,
            None => {
                return errors::local_error_response(
                    protocol,
                    401,
                    "token_unavailable",
                    auth_err_type,
                    "账号缺少可用凭据，请重新登录该账号",
                    None,
                );
            }
        };
        let token_fp = token_fingerprint(&access_token);
        let cooldown = {
            service
                .cooldowns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .check(&account_id, &token_fp, Instant::now())
        };
        if let Some(block) = cooldown {
            if block.code == "session_dead" {
                return errors::local_error_response(
                    protocol,
                    401,
                    "session_dead",
                    auth_err_type,
                    "上游会话已吊销（本地熔断记忆），请重新登录；不会自动刷新凭据",
                    None,
                );
            }
            return errors::local_error_response(
                protocol,
                429,
                block.code,
                "rate_limit_error",
                "账号处于冷却期，请按 Retry-After 稍后重试",
                Some(block.retry_after_secs),
            );
        }

        let is_cn = account::variant_of(&resolved) != WbVariant::Ai;
        let device_token = if is_cn {
            (service.deps.device_token)().await
        } else {
            None
        };
        if is_cn
            && device_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
        {
            return errors::local_error_response(
                protocol,
                503,
                "device_token_not_ready",
                server_err_type,
                "图灵盾设备票未就绪（已 fail-closed 拦截，未发送上游请求），请确认桌面客户端可正常取设备票后重试",
                None,
            );
        }

        let mut prepared = sanitize::prepare_upstream_body(&clean_base, &resolved_model, cfg.scrub_11128);
        while channel_rung > 0 {
            let next = match channel_rung {
                1 => sanitize::force_system_head(&prepared),
                2 => sanitize::force_neutral_head(&prepared),
                _ => None,
            };
            match next {
                Some(b) => {
                    prepared = b;
                    break;
                }
                None => {
                    channel_rung += 1;
                    if channel_rung > 2 {
                        return errors::local_error_response(
                            protocol,
                            400,
                            "channel_reject",
                            "invalid_request_error",
                            "11128 渠道门禁清洗梯子已无可变换项",
                            None,
                        );
                    }
                }
            }
        }

        let ids = headers::ConversationIds {
            conversation_id: conv_id.clone(),
            conversation_request_id: conv_req_id.clone(),
            message_id: official_chat::new_compact_uuid_v7(),
        };
        let variant = account::variant_of(&resolved);
        let ua = official::desktop_user_agent(variant);
        let ide_ver = official::desktop_version(variant);
        let pdata = headers::read_private_data_header();
        let header_map =
            headers::build_chat_headers(&resolved, &access_token, device_token.as_deref(), pdata, &ua, &ide_ver, &ids);
        let mut req_headers = reqwest::header::HeaderMap::new();
        for (k, v) in header_map {
            if let (Ok(hk), Ok(hv)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(&v),
            ) {
                req_headers.insert(hk, hv);
            }
        }
        let base = service
            .upstream_base_override
            .as_deref()
            .unwrap_or_else(|| official_chat::chat_base(&resolved));
        let url = format!("{base}/v2/chat/completions");
        attempts += 1;
        let send_res = service
            .client
            .post(&url)
            .headers(req_headers)
            .json(&prepared)
            .send()
            .await;

        let resp = match send_res {
            Ok(r) => r,
            Err(e) => {
                if transient_retries < 1 && attempts < MAX_UPSTREAM_ATTEMPTS {
                    transient_retries += 1;
                    tokio::time::sleep(Duration::from_millis(service.retry.server_retry_delay_ms)).await;
                    continue 'attempt;
                }
                eprintln!("[本地接口] 上游连接失败: {}", e.without_url());
                return errors::local_error_response(
                    protocol,
                    502,
                    "upstream_unreachable",
                    server_err_type,
                    "上游连接失败（未泄露凭据），请稍后重试",
                    None,
                );
            }
        };

        let status = resp.status().as_u16();
        let retry_after_hdr = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase().contains("text/event-stream"))
            .unwrap_or(false);

        if status == 200 && is_sse {
            {
                service
                    .cooldowns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success(&account_id);
            }
            if client_wants_stream {
                return build_sse_response(
                    permit,
                    in_flight,
                    resp,
                    protocol,
                    resolved_model.clone(),
                    estimated_input_tokens,
                );
            }
            let mut stream = Box::pin(resp.bytes_stream());
            let mut buf = SseBuffer::default();
            let mut chunks: Vec<Value> = Vec::new();
            let mut saw_done = false;
            let mut stream_broken = false;
            let mut mid_err: Option<UpstreamClass> = None;
            loop {
                match tokio::time::timeout(Duration::from_secs(300), stream.next()).await {
                    Ok(Some(Ok(bytes))) => {
                        for payload in buf.feed(&bytes) {
                            if payload.trim() == "[DONE]" {
                                saw_done = true;
                                break;
                            }
                            if let Some(cls) = process_nonstream_payload(&payload, &mut chunks) {
                                mid_err = Some(cls);
                                break;
                            }
                        }
                        if saw_done || mid_err.is_some() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Ok(Some(Err(_))) | Err(_) => {
                        stream_broken = true;
                        break;
                    }
                }
            }
            if !saw_done && !stream_broken && mid_err.is_none() {
                for payload in buf.flush() {
                    if payload.trim() == "[DONE]" {
                        break;
                    }
                    if let Some(cls) = process_nonstream_payload(&payload, &mut chunks) {
                        mid_err = Some(cls);
                        break;
                    }
                }
            }
            if let Some(cls) = mid_err {
                record_cooldown_for_class(&service, &account_id, cls, retry_after_hdr.as_deref());
                return map_class_to_local(protocol, cls, 200, "", None);
            }
            if stream_broken {
                return errors::local_error_response(
                    protocol,
                    502,
                    "upstream_stream_interrupted",
                    server_err_type,
                    "上游响应流中途断开或超时，未返回不完整结果",
                    None,
                );
            }
            if chunks.is_empty() {
                return errors::local_error_response(
                    protocol,
                    502,
                    "upstream_error",
                    server_err_type,
                    "上游未返回有效内容帧",
                    None,
                );
            }
            let agg = sse::aggregate_openai_chunks(&chunks, &resolved_model);
            return match protocol {
                Protocol::OpenAi => Json(agg).into_response(),
                Protocol::Anthropic => Json(convert::openai_to_anthropic_message(&agg, &client_req_model)).into_response(),
            };
        }

        let text = resp.text().await.unwrap_or_default();
        let sample: String = text.chars().take(32768).collect();
        let class = if status == 200 {
            match errors::business_code(&sample) {
                Some(c) if c != 0 => classify_upstream(200, &sample),
                _ => UpstreamClass::Server,
            }
        } else {
            classify_upstream(status, &sample)
        };
        last_class = class;
        last_status = status;

        match class {
            UpstreamClass::ModelBusy => {
                if model_busy_retries < 2 && attempts < MAX_UPSTREAM_ATTEMPTS {
                    let delays = &service.retry.model_busy_delays_ms;
                    let ms = delays
                        .get(model_busy_retries.min(delays.len().saturating_sub(1)))
                        .copied()
                        .unwrap_or(0);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    model_busy_retries += 1;
                    continue 'attempt;
                }
                return map_class_to_local(protocol, class, status, &sample, Some(30));
            }
            UpstreamClass::Server => {
                if transient_retries < 1 && attempts < MAX_UPSTREAM_ATTEMPTS {
                    transient_retries += 1;
                    tokio::time::sleep(Duration::from_millis(service.retry.server_retry_delay_ms)).await;
                    continue 'attempt;
                }
                return map_class_to_local(protocol, class, status, &sample, None);
            }
            UpstreamClass::ChannelPrompt => {
                if cfg.retry_11128 && channel_rung < 2 && attempts < MAX_UPSTREAM_ATTEMPTS {
                    channel_rung += 1;
                    continue 'attempt;
                }
                return map_class_to_local(protocol, class, status, &sample, None);
            }
            UpstreamClass::ChannelConversationId | UpstreamClass::ChannelFirstMessage => {
                return map_class_to_local(protocol, class, status, &sample, None);
            }
            UpstreamClass::AccountRestricted
            | UpstreamClass::SoftRate
            | UpstreamClass::AuthEdge => {
                let secs = {
                    service
                        .cooldowns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record(&account_id, class, Instant::now(), retry_after_hdr.as_deref())
                };
                return map_class_to_local(protocol, class, status, &sample, Some(secs));
            }
            UpstreamClass::SessionDead => {
                {
                    service
                        .cooldowns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_session_dead(&account_id, &token_fp);
                }
                return map_class_to_local(protocol, class, status, &sample, None);
            }
            _ => return map_class_to_local(protocol, class, status, &sample, None),
        }
    }
}
