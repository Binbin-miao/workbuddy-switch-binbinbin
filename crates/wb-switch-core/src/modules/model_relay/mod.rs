//! 本机回环双协议模型中继：协议转换、渠道指纹清洗与风控策略参考了
//! dsh-connect-workbuddy、WorkBuddy-Switch2api、magpie 等 MIT 开源项目的公开行为设计。
//! 第三方版权声明与许可正文见仓库根 `THIRD_PARTY_NOTICES.md`。

pub mod config;
pub(crate) mod auth;
pub(crate) mod convert;
pub(crate) mod errors;
pub(crate) mod headers;
pub(crate) mod models_json;
pub(crate) mod official_models;
pub(crate) mod sanitize;
pub(crate) mod sse;
pub(crate) mod usage_log;
#[cfg(test)]
mod tests;

// 供 src-tauri（独立 crate）使用的公开入口：models_json 模块本身保持 crate 私有。
pub use models_json::{
    add_relay_model, backup_models_file, build_relay_entry, detect_shape, inspect_models_file,
    models_json_path, remove_models_file_entry, remove_relay_model, update_models_file_entry,
    AddOutcome, EntryReasoningPatch, EntrySettingsPatch, FileShape, ModelsFileEntry,
    ModelsFileOverview, RelayModelDraft, RemoveOutcome, UpdateOutcome,
};
pub use official_models::OfficialModel;

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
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

/// 槽位里是否已有可展示的旧数据（用于区分 `stale` 与 `none`）。
/// 空清单不算可用旧数据：否则官方返回空/全过滤后过期，会永远返回 models=[]、error=null
/// 的 stale 且后台刷新失败无任何错误提示。
fn has_cached_catalog(models: &[OfficialModel], _fetched_at: i64) -> bool {
    !models.is_empty()
}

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
    usage_log: Arc<usage_log::RelayUsageLog>,
    catalog: Mutex<official_models::OfficialCatalogCache>,
    catalog_fetch_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    catalog_urls_for_test: Mutex<Option<Vec<String>>>,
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
        let store_dir = crate::modules::config::store_dir();
        let usage_log = usage_log::RelayUsageLog::new(&store_dir);
        let catalog = official_models::load_catalog_cache(&store_dir);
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
            usage_log,
            catalog,
        )
    }

    fn build(
        config: RelayConfig,
        deps: RelayDeps,
        upstream_base_override: Option<String>,
        retry: RetryPolicy,
        usage_log: Arc<usage_log::RelayUsageLog>,
        catalog: official_models::OfficialCatalogCache,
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
            usage_log,
            catalog: Mutex::new(catalog),
            catalog_fetch_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            catalog_urls_for_test: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        config: RelayConfig,
        deps: RelayDeps,
        upstream_base: String,
        retry: RetryPolicy,
    ) -> Arc<Self> {
        let log_dir = std::env::temp_dir().join(format!(
            "wb-switch-relay-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let usage_log = usage_log::RelayUsageLog::new(&log_dir);
        Self::build(
            config,
            deps,
            Some(upstream_base),
            retry,
            usage_log,
            official_models::OfficialCatalogCache::empty(),
        )
    }

    #[cfg(test)]
    pub(crate) fn usage_log(&self) -> &Arc<usage_log::RelayUsageLog> {
        &self.usage_log
    }

    #[cfg(test)]
    pub(crate) fn set_official_models_for_test(
        &self,
        variant: WbVariant,
        models: Vec<OfficialModel>,
    ) {
        if let Ok(mut cache) = self.catalog.lock() {
            let slot = cache.slot_mut(variant);
            slot.models = models;
            slot.fetched_at = crate::modules::config::now_ms();
        }
    }

    /// 测试专用：写入指定 `fetched_at` 的槽位，用于构造「已过期但有旧数据」的缓存。
    #[cfg(test)]
    pub(crate) fn set_official_models_fetched_at_for_test(
        &self,
        variant: WbVariant,
        models: Vec<OfficialModel>,
        fetched_at: i64,
    ) {
        if let Ok(mut cache) = self.catalog.lock() {
            let slot = cache.slot_mut(variant);
            slot.models = models;
            slot.fetched_at = fetched_at;
        }
    }

    /// 该档位槽位的模型名集合（只读内存，永不联网）。
    pub fn official_names(&self, variant: WbVariant) -> BTreeSet<String> {
        let cache = self
            .catalog
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache
            .slot(variant)
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_urls_for_test(&self, urls: Vec<String>) {
        *self
            .catalog_urls_for_test
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(urls);
    }

    fn variant_from_account_id(&self, account_id: &str) -> Option<WbVariant> {
        if account_id.trim().is_empty() {
            return None;
        }
        let account = (self.deps.account_lookup)(account_id)?;
        Some(account::variant_of(&account))
    }

    /// 当前绑定账号的档位（异步入口：请求路径 / `/v1/models` / 官方清单刷新）。
    /// 等待配置读锁，避免与 `update_config` 写锁短暂竞争时误判为无档位而丢官方清单。
    pub async fn active_variant(&self) -> Option<WbVariant> {
        let account_id = {
            let cfg = self.config.read().await;
            cfg.account_id.clone()?
        };
        self.variant_from_account_id(&account_id)
    }

    /// 同步上下文专用变体：仅当配置读锁立即可取时返回档位；锁被写占用时返回 None。
    /// 唯一调用方是同步的 `official_model_meta`（Tauri 命令取 models.json 导入的 token 上限，
    /// 取不到时回落默认上限，不影响请求路由；请求路径必须用 `active_variant().await`）。
    pub fn active_variant_sync(&self) -> Option<WbVariant> {
        let account_id = {
            let cfg = self.config.try_read().ok()?;
            cfg.account_id.clone()?
        };
        self.variant_from_account_id(&account_id)
    }

    /// 当前档位内存清单里按 id 查官方条目（供 models.json 导入取上限；同步上下文，见 `active_variant_sync`）。
    pub fn official_model_meta(&self, id: &str) -> Option<OfficialModel> {
        let variant = self.active_variant_sync()?;
        let cache = self
            .catalog
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        cache
            .slot(variant)
            .models
            .iter()
            .find(|model| model.id == id)
            .cloned()
    }

    /// UI 命令用：只操作当前绑定账号档位的槽，业务失败不返回 Err。
    ///
    /// 缓存策略（stale-while-revalidate）：
    /// - `refresh=false` 且缓存新鲜 → 立即返回 `cache`；
    /// - `refresh=false` 且缓存过期但有旧数据 → 立即返回旧数据（`stale`、error=null），
    ///   同时后台异步刷新（`catalog_fetch_lock` 防重），不阻塞页面；
    /// - `refresh=false` 且完全无缓存，或 `refresh=true`（手动强制刷新）→ 同步拉取，
    ///   成功返回 `live`，失败按有无旧数据返回 `stale` / `none` + error。
    pub async fn official_catalog(self: &Arc<Self>, refresh: bool) -> Value {
        let ttl = official_models::OFFICIAL_MODELS_TTL_SECS;
        let cfg = self.config_snapshot().await;
        let account_id = match cfg.account_id.clone().filter(|s| !s.trim().is_empty()) {
            Some(id) => id,
            None => {
                return json!({
                    "variant": Value::Null,
                    "models": [],
                    "fetchedAt": Value::Null,
                    "source": "none",
                    "error": "请先绑定账号",
                    "ttlSeconds": ttl,
                });
            }
        };
        let account = match (self.deps.account_lookup)(&account_id) {
            Some(account) => account,
            None => {
                return json!({
                    "variant": Value::Null,
                    "models": [],
                    "fetchedAt": Value::Null,
                    "source": "none",
                    "error": "绑定账号不存在，请重新选择账号",
                    "ttlSeconds": ttl,
                });
            }
        };
        let variant = account::variant_of(&account);
        let variant_str = variant.as_str();

        let cached_snapshot = || {
            let cache = self
                .catalog
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let slot = cache.slot(variant);
            (slot.models.clone(), slot.fetched_at)
        };
        let cache_payload = |source: &str, error: Option<&str>| {
            let (models, fetched_at) = cached_snapshot();
            json!({
                "variant": variant_str,
                "models": models,
                "fetchedAt": if fetched_at > 0 { json!(fetched_at) } else { Value::Null },
                "source": source,
                "error": error.map(|e| Value::String(e.to_string())).unwrap_or(Value::Null),
                "ttlSeconds": ttl,
            })
        };

        let now = crate::modules::config::now_ms();
        {
            let (models, fetched_at) = cached_snapshot();
            if !refresh {
                if official_models::catalog_is_fresh(fetched_at, now, ttl) {
                    return json!({
                        "variant": variant_str,
                        "models": models,
                        "fetchedAt": fetched_at,
                        "source": "cache",
                        "error": Value::Null,
                        "ttlSeconds": ttl,
                    });
                }
                if has_cached_catalog(&models, fetched_at) {
                    // 过期但有旧数据：先回旧数据并交给后台刷新，避免卡住页面。
                    self.spawn_catalog_refresh(variant, account.clone());
                    return json!({
                        "variant": variant_str,
                        "models": models,
                        "fetchedAt": if fetched_at > 0 { json!(fetched_at) } else { Value::Null },
                        "source": "stale",
                        "error": Value::Null,
                        "ttlSeconds": ttl,
                    });
                }
            }
        }

        let _guard = self.catalog_fetch_lock.lock().await;
        let now = crate::modules::config::now_ms();
        {
            let (models, fetched_at) = cached_snapshot();
            if !refresh && official_models::catalog_is_fresh(fetched_at, now, ttl) {
                return json!({
                    "variant": variant_str,
                    "models": models,
                    "fetchedAt": fetched_at,
                    "source": "cache",
                    "error": Value::Null,
                    "ttlSeconds": ttl,
                });
            }
        }

        let fetch_result = self.fetch_catalog_for_account(&account, variant).await;

        match fetch_result {
            Ok(models) => {
                let fetched_at = self.commit_catalog(variant, &models);
                json!({
                    "variant": variant_str,
                    "models": models,
                    "fetchedAt": fetched_at,
                    "source": "live",
                    "error": Value::Null,
                    "ttlSeconds": ttl,
                })
            }
            Err(err) => {
                let (models, fetched_at) = cached_snapshot();
                let source = if has_cached_catalog(&models, fetched_at) {
                    "stale"
                } else {
                    "none"
                };
                cache_payload(source, Some(err.as_str()))
            }
        }
    }

    /// 按凭据解析链（与 run_chat 相同，只读副本，不落盘、不进日志）拉取官方清单。
    async fn fetch_catalog_for_account(
        &self,
        account: &Value,
        variant: WbVariant,
    ) -> Result<Vec<OfficialModel>, String> {
        if account.get("needs_relogin").and_then(Value::as_bool) == Some(true) {
            return Err("账号已被标记需重新登录，请先在应用内重新登录该账号".to_string());
        }
        let resolved = crate::modules::at_rest::client_backed_account(account)
            .await
            .unwrap_or_else(|| account.clone());
        if let Some(err_msg) = account::envelope_token_error(&resolved) {
            let short: String = err_msg.chars().take(120).collect();
            return Err(short);
        }
        if account::get_str(&resolved, "access_token").is_none() {
            return Err("账号缺少可用凭据，请重新登录该账号".to_string());
        }
        #[cfg(test)]
        {
            let injected = self
                .catalog_urls_for_test
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            if let Some(urls) = injected {
                let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
                return official_models::fetch_official_models_with(
                    &self.client,
                    &resolved,
                    variant,
                    &refs,
                    None,
                )
                .await;
            }
        }
        official_models::fetch_official_models(&self.client, &resolved, variant).await
    }

    /// 把成功拉取的新清单写入当前档位槽并落盘，返回本次 `fetched_at`。
    fn commit_catalog(&self, variant: WbVariant, models: &[OfficialModel]) -> i64 {
        let fetched_at = crate::modules::config::now_ms();
        let snapshot = {
            let mut cache = self
                .catalog
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let slot = cache.slot_mut(variant);
            slot.models = models.to_vec();
            slot.fetched_at = fetched_at;
            cache.clone()
        };
        official_models::save_catalog_cache(&crate::modules::config::store_dir(), &snapshot);
        fetched_at
    }

    /// 后台刷新（stale-while-revalidate）：不阻塞调用方；已有刷新在跑时直接跳过。
    /// 失败只记日志，旧缓存保持原样。
    fn spawn_catalog_refresh(self: &Arc<Self>, variant: WbVariant, account: Value) {
        let service = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = service.catalog_fetch_lock.try_lock() else {
                return;
            };
            let fresh = {
                let cache = service
                    .catalog
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let slot = cache.slot(variant);
                official_models::catalog_is_fresh(
                    slot.fetched_at,
                    crate::modules::config::now_ms(),
                    official_models::OFFICIAL_MODELS_TTL_SECS,
                )
            };
            if fresh {
                return;
            }
            match service.fetch_catalog_for_account(&account, variant).await {
                Ok(models) => {
                    service.commit_catalog(variant, &models);
                }
                Err(err) => {
                    eprintln!("[relay_catalog] 后台刷新官方清单失败（保留旧缓存）: {err}");
                }
            }
        });
    }

    /// 启动预热：异步拉一次（不 await），无绑定账号直接返回。
    pub fn refresh_official_catalog_bg(self: &Arc<Self>) {
        let service = self.clone();
        tokio::spawn(async move {
            if service.active_variant().await.is_none() {
                return;
            }
            let _ = service.official_catalog(false).await;
        });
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

fn known_models(cfg: &RelayConfig, official: &BTreeSet<String>) -> BTreeSet<String> {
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
    for id in official {
        if !id.trim().is_empty() {
            set.insert(id.clone());
        }
    }
    set
}

async fn active_official_names(service: &RelayService) -> BTreeSet<String> {
    match service.active_variant().await {
        Some(variant) => service.official_names(variant),
        None => BTreeSet::new(),
    }
}

async fn healthz_handler() -> Response {
    Json(json!({"ok": true})).into_response()
}

async fn models_list_handler(State(service): State<Arc<RelayService>>) -> Response {
    let cfg = service.config_snapshot().await;
    let official = active_official_names(&service).await;
    let data: Vec<Value> = known_models(&cfg, &official)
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
    let official = active_official_names(&service).await;
    if known_models(&cfg, &official).contains(&id) {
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

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAi => "openai",
        Protocol::Anthropic => "anthropic",
    }
}

const USAGE_PENDING: u8 = 0;
const USAGE_HANDED_OFF: u8 = 1;
const USAGE_WRITTEN: u8 = 2;

/// 每个中继请求恰好写 1 行 `relay_usage.jsonl`（成功/失败/中断），幂等。
struct UsageGuard {
    log: Arc<usage_log::RelayUsageLog>,
    started: Instant,
    protocol: Protocol,
    requested_model: String,
    resolved_model: String,
    stream: bool,
    estimated_input: u64,
    account_id: Option<String>,
    state: AtomicU8,
}

impl UsageGuard {
    fn new(
        log: Arc<usage_log::RelayUsageLog>,
        protocol: Protocol,
        requested_model: String,
        resolved_model: String,
        stream: bool,
        estimated_input: u64,
        account_id: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            log,
            started: Instant::now(),
            protocol,
            requested_model,
            resolved_model,
            stream,
            estimated_input,
            account_id,
            state: AtomicU8::new(USAGE_PENDING),
        })
    }

    fn is_pending(&self) -> bool {
        self.state.load(Ordering::SeqCst) == USAGE_PENDING
    }

    /// Pending → HandedOff；返回 true 表示本次交接成功。
    fn hand_off(&self) -> bool {
        self.state
            .compare_exchange(
                USAGE_PENDING,
                USAGE_HANDED_OFF,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// 任意非 Written 状态 → Written；已写过返回 false（幂等）。
    fn mark_written(&self) -> bool {
        loop {
            let current = self.state.load(Ordering::SeqCst);
            if current == USAGE_WRITTEN {
                return false;
            }
            if self
                .state
                .compare_exchange(
                    current,
                    USAGE_WRITTEN,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                return true;
            }
        }
    }

    fn finish_ok(&self, usage: Option<usage_log::UpstreamUsage>) {
        if !self.mark_written() {
            return;
        }
        let (prompt, completion, cache_read, cache_write, credit, usage_source) = match usage {
            Some(u) => (
                u.prompt,
                u.completion,
                u.cache_read,
                u.cache_write,
                u.credit,
                "upstream",
            ),
            None => (self.estimated_input, 0, 0, 0, None, "estimated"),
        };
        let record = usage_log::RelayUsageRecord {
            v: 1,
            ts: crate::modules::config::now_ms(),
            ok: true,
            protocol: protocol_name(self.protocol).to_string(),
            stream: self.stream,
            requested_model: self.requested_model.clone(),
            model: self.resolved_model.clone(),
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt.saturating_add(completion),
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            usage_source: usage_source.to_string(),
            duration_ms: elapsed_ms(self.started),
            status: 200,
            error_code: None,
            credit,
            account_id: self.account_id.clone(),
        };
        self.log.record(&record);
    }

    fn finish_err(&self, status: u16, code: &str) {
        if !self.mark_written() {
            return;
        }
        let record = usage_log::RelayUsageRecord {
            v: 1,
            ts: crate::modules::config::now_ms(),
            ok: false,
            protocol: protocol_name(self.protocol).to_string(),
            stream: self.stream,
            requested_model: self.requested_model.clone(),
            model: self.resolved_model.clone(),
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            usage_source: "none".to_string(),
            duration_ms: elapsed_ms(self.started),
            status,
            error_code: Some(code.to_string()),
            credit: None,
            account_id: self.account_id.clone(),
        };
        self.log.record(&record);
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

impl Drop for UsageGuard {
    fn drop(&mut self) {
        if self.state.load(Ordering::SeqCst) == USAGE_PENDING {
            self.finish_err(0, "aborted");
        }
    }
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
    guard: Option<Arc<UsageGuard>>,
    usage: Option<usage_log::UpstreamUsage>,
}

impl Drop for BridgeState {
    fn drop(&mut self) {
        if let Some(guard) = &self.guard {
            guard.finish_err(0, "aborted");
        }
    }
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
            if let Some(guard) = &self.guard {
                guard.finish_ok(self.usage);
            }
            self.finished = true;
            return;
        }

        if self.protocol == Protocol::OpenAi {
            if let Some(c) = errors::business_code(payload).filter(|c| *c != 0) {
                let class = classify_upstream(200, payload);
                let (_, code, err_type) = class_spec(Protocol::OpenAi, class, 502);
                let _ = c;
                if let Some(guard) = &self.guard {
                    guard.finish_err(200, code);
                }
                self.push_error_event(code, err_type, class_message(class));
                self.finished = true;
                return;
            }
            if payload.contains("\"usage\"") {
                if let Ok(value) = serde_json::from_str::<Value>(payload) {
                    if let Some(usage) = usage_log::parse_openai_usage(&value) {
                        self.usage = Some(usage_log::merge_upstream_usage(self.usage, usage));
                    }
                }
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
            if let Some(guard) = &self.guard {
                guard.finish_err(200, code);
            }
            self.push_error_event(code, err_type, class_message(class));
            self.finished = true;
            return;
        }
        if let Some(usage) = usage_log::parse_openai_usage(&val) {
            self.usage = Some(usage_log::merge_upstream_usage(self.usage, usage));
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
        if let Some(guard) = &self.guard {
            guard.finish_err(200, "upstream_stream_interrupted");
        }
    }

    /// 上游空闲超时：流已以 200 建立但未正常结束，按失败记录（不伪造 ok/200）。
    fn finish_timeout(&mut self) {
        match self.protocol {
            Protocol::OpenAi => self.push_error_event(
                "upstream_timeout",
                "server_error",
                "upstream stream idle timeout",
            ),
            Protocol::Anthropic => {
                self.push_error_event(
                    "upstream_timeout",
                    "api_error",
                    "upstream stream idle timeout",
                )
            }
        }
        if let Some(guard) = &self.guard {
            guard.finish_err(200, "upstream_timeout");
        }
        self.finished = true;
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
        if let Some(guard) = &self.guard {
            guard.finish_ok(self.usage);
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
    guard: Option<Arc<UsageGuard>>,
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
        guard,
        usage: None,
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
                Ok(None) => {
                    st.finish_eof();
                }
                Err(_) => {
                    st.finish_timeout();
                }
            }
        }
    });
    Sse::new(stream).into_response()
}

fn record_cooldown_for_class(
    service: &RelayService,
    account_id: &str,
    model: &str,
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
                .record(account_id, model, class, now, retry_after_hdr)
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
    let requested_model = raw
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream = raw.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let estimated_input = convert::estimate_input_tokens(&raw);
    let cfg0 = service.config_snapshot().await;
    let official = active_official_names(&service).await;
    let resolved_model = config::resolve_model_with(&requested_model, &cfg0, &official);
    let guard = UsageGuard::new(
        service.usage_log.clone(),
        protocol,
        requested_model,
        resolved_model.clone(),
        stream,
        estimated_input,
        cfg0.account_id.clone(),
    );
    let resp = run_chat_inner(&service, raw, protocol, &cfg0, &resolved_model, &guard).await;
    if guard.is_pending() {
        let status = resp.status().as_u16();
        let code = resp
            .extensions()
            .get::<errors::LocalErrorCode>()
            .map(|c| c.0.clone())
            .unwrap_or_else(|| "error".to_string());
        guard.finish_err(status, &code);
    }
    resp
}

async fn run_chat_inner(
    service: &Arc<RelayService>,
    raw: Value,
    protocol: Protocol,
    cfg0: &RelayConfig,
    resolved_model: &str,
    guard: &Arc<UsageGuard>,
) -> Response {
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

    let client_req_model = raw
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let client_wants_stream = raw.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let clean_base = if protocol == Protocol::OpenAi {
        raw.clone()
    } else {
        match convert::anthropic_request_to_openai(&raw, cfg0) {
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
            resolved_model,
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
                .check(&account_id, resolved_model, &token_fp, Instant::now())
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
            let cooldown_message = if block.model_scoped {
                format!(
                    "模型 {resolved_model} 处于限流冷却期，请按 Retry-After 稍后重试（其它模型不受影响）"
                )
            } else {
                "账号处于冷却期，请按 Retry-After 稍后重试".to_string()
            };
            return errors::local_error_response(
                protocol,
                429,
                block.code,
                "rate_limit_error",
                &cooldown_message,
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

        let mut prepared = sanitize::prepare_upstream_body(&clean_base, resolved_model, cfg.scrub_11128);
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
                let sse_guard = if guard.hand_off() {
                    Some(guard.clone())
                } else {
                    None
                };
                return build_sse_response(
                    permit,
                    in_flight,
                    resp,
                    protocol,
                    resolved_model.to_string(),
                    estimated_input_tokens,
                    sse_guard,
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
                record_cooldown_for_class(
                    &service,
                    &account_id,
                    resolved_model,
                    cls,
                    retry_after_hdr.as_deref(),
                );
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
            let agg = sse::aggregate_openai_chunks(&chunks, resolved_model);
            let usage = usage_log::parse_openai_usage(&agg);
            guard.finish_ok(usage);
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
                        .record(
                            &account_id,
                            resolved_model,
                            class,
                            Instant::now(),
                            retry_after_hdr.as_deref(),
                        )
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
