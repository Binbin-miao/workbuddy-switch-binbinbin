//! 官方模型清单（A）：按绑定账号档位拉取官方当前可用模型、清洗并按档位分槽缓存。
//!
//! `copilot.tencent.com` 域名只允许出现在本文件；聊天上游仍走 `official_chat::chat_base`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::modules::variant::WbVariant;
use crate::modules::{account, official, official_chat};

use super::headers;

pub(crate) const CN_CATALOG_PRIMARY: &str = "https://copilot.tencent.com/v3/config";
pub(crate) const CN_CATALOG_FALLBACK: &str =
    "https://copilot.tencent.com/v2/enterprises/personal/models";
pub(crate) const AI_CATALOG_PRIMARY: &str = "https://www.workbuddy.ai/v3/config";

pub const OFFICIAL_MODELS_CACHE_FILE: &str = "relay_official_models.json";
pub const OFFICIAL_MODELS_TTL_SECS: i64 = 300;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OfficialModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CatalogVariant {
    Cn,
    Ai,
}

impl From<WbVariant> for CatalogVariant {
    fn from(variant: WbVariant) -> Self {
        match variant {
            WbVariant::Cn => CatalogVariant::Cn,
            WbVariant::Ai => CatalogVariant::Ai,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSlot {
    #[serde(default)]
    pub fetched_at: i64,
    #[serde(default)]
    pub models: Vec<OfficialModel>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficialCatalogCache {
    pub version: u32,
    #[serde(default)]
    pub cn: CatalogSlot,
    #[serde(default)]
    pub ai: CatalogSlot,
}

impl Default for OfficialCatalogCache {
    fn default() -> Self {
        Self::empty()
    }
}

impl OfficialCatalogCache {
    pub(crate) fn empty() -> Self {
        Self {
            version: 1,
            cn: CatalogSlot::default(),
            ai: CatalogSlot::default(),
        }
    }

    pub(crate) fn slot(&self, variant: WbVariant) -> &CatalogSlot {
        match CatalogVariant::from(variant) {
            CatalogVariant::Cn => &self.cn,
            CatalogVariant::Ai => &self.ai,
        }
    }

    pub(crate) fn slot_mut(&mut self, variant: WbVariant) -> &mut CatalogSlot {
        match CatalogVariant::from(variant) {
            CatalogVariant::Cn => &mut self.cn,
            CatalogVariant::Ai => &mut self.ai,
        }
    }
}

/// 纯函数：某档位的尝试序列（CN 2 个；AI 1 个），保证不跨档位。
pub(crate) fn catalog_urls(variant: WbVariant) -> Vec<&'static str> {
    match CatalogVariant::from(variant) {
        CatalogVariant::Cn => vec![CN_CATALOG_PRIMARY, CN_CATALOG_FALLBACK],
        CatalogVariant::Ai => vec![AI_CATALOG_PRIMARY],
    }
}

/// 目录接口请求头：与聊天头集同源但独立生成（保留 `X-Requested-With`），按档位分派。
pub(crate) fn catalog_request_headers(
    account: &Value,
    resolved: &Value,
    variant: WbVariant,
    device_token: Option<&str>,
) -> Vec<(String, String)> {
    let mut map = account::build_auth_headers(resolved);
    map.insert("Accept".to_string(), "application/json".to_string());
    map.insert("Content-Type".to_string(), "application/json".to_string());
    map.insert(
        "X-Domain".to_string(),
        official_chat::report_host(account).to_string(),
    );
    if let Some(token) = account::get_str(resolved, "access_token") {
        map.insert("Authorization".to_string(), format!("Bearer {token}"));
    }

    let catalog = CatalogVariant::from(variant);
    let accept_language = match catalog {
        CatalogVariant::Cn => "zh-CN",
        CatalogVariant::Ai => "en-US",
    };
    let pairs = [
        ("User-Agent", official::desktop_user_agent(variant)),
        ("X-IDE-Version", official::desktop_version(variant)),
        ("X-IDE-Type", "WorkBuddy".to_string()),
        ("X-IDE-Name", "WorkBuddy".to_string()),
        ("X-Product", "SaaS".to_string()),
        ("X-Requested-With", "XMLHttpRequest".to_string()),
        ("Accept-Language", accept_language.to_string()),
        (
            "X-Private-Data",
            headers::read_private_data_header().to_string(),
        ),
        ("Accept-Encoding", "identity".to_string()),
    ];
    for (k, v) in pairs {
        map.insert(k.to_string(), v);
    }
    for (k, v) in official::trace_headers() {
        map.insert(k, v);
    }

    if matches!(catalog, CatalogVariant::Cn) {
        if let Some(dt) = device_token.map(str::trim).filter(|s| !s.is_empty()) {
            map.insert("X-Device-Token".to_string(), dt.to_string());
        }
    }
    map.into_iter().collect()
}

/// 唯一网络出口：按绑定账号档位拉取官方当前可用模型清单（每档位只打自己域名）。
pub(crate) async fn fetch_official_models(
    client: &reqwest::Client,
    account: &Value,
    variant: WbVariant,
) -> Result<Vec<OfficialModel>, String> {
    let device_token = match CatalogVariant::from(variant) {
        CatalogVariant::Cn => tokio::time::timeout(
            Duration::from_secs(10),
            crate::modules::device_token::current_with_ttl(Duration::from_secs(120)),
        )
        .await
        .ok()
        .flatten(),
        CatalogVariant::Ai => None,
    };
    let urls = catalog_urls(variant);
    fetch_official_models_with(client, account, variant, &urls, device_token.as_deref()).await
}

/// 可注入 URL 与设备票的拉取实现（仅测试注入用，生产入口仍为 `fetch_official_models`）。
pub(crate) async fn fetch_official_models_with(
    client: &reqwest::Client,
    account: &Value,
    variant: WbVariant,
    urls: &[&str],
    device_token: Option<&str>,
) -> Result<Vec<OfficialModel>, String> {
    let header_pairs = catalog_request_headers(account, account, variant, device_token);
    let mut req_headers = reqwest::header::HeaderMap::new();
    for (k, v) in header_pairs {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(&v),
        ) {
            req_headers.insert(name, value);
        }
    }

    let mut primary_error: Option<String> = None;
    for (idx, url) in urls.iter().copied().enumerate() {
        let outcome = fetch_catalog_once(client, url, &req_headers).await;
        match outcome {
            Ok(models) if !models.is_empty() => return Ok(models),
            Ok(_) => {
                if idx == 0 {
                    primary_error = Some("官方清单为空".to_string());
                }
            }
            Err(err) => {
                if idx == 0 {
                    primary_error = Some(err);
                }
            }
        }
    }
    Err(primary_error.unwrap_or_else(|| "官方清单拉取失败".to_string()))
}

async fn fetch_catalog_once(
    client: &reqwest::Client,
    url: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<OfficialModel>, String> {
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(url).headers(headers.clone()).send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(_)) => return Err("官方清单接口连接失败".to_string()),
        Err(_) => return Err("官方清单接口请求超时".to_string()),
    };
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("官方清单接口返回 HTTP {status}"));
    }
    let text = match tokio::time::timeout(Duration::from_secs(10), resp.text()).await {
        Ok(Ok(text)) => text,
        Ok(Err(_)) => return Err("官方清单接口响应读取失败".to_string()),
        Err(_) => return Err("官方清单接口读取超时".to_string()),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| "官方清单接口返回非 JSON 响应".to_string())?;
    parse_official_catalog(&value)
}

fn code_display(code: &Value) -> String {
    if let Some(n) = code.as_i64() {
        return n.to_string();
    }
    if let Some(s) = code.as_str() {
        return s.trim().to_string();
    }
    if let Some(n) = code.as_f64() {
        return n.to_string();
    }
    "非数值".to_string()
}

fn positive_number(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return (n > 0).then_some(n);
    }
    if let Some(n) = value.as_i64() {
        return (n > 0).then_some(n as u64);
    }
    None
}

fn parse_credits(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let parsed = if let Some(n) = value.as_f64() {
        Some(n)
    } else {
        value.as_str().and_then(|s| s.trim().parse::<f64>().ok())
    };
    parsed.filter(|n| n.is_finite())
}

/// 纯函数：把官方响应体清洗成模型清单（两档位同构）。
pub(crate) fn parse_official_catalog(body: &Value) -> Result<Vec<OfficialModel>, String> {
    match body.get("code") {
        None => return Err("官方接口返回业务错误 code=缺失".to_string()),
        Some(code) if code.as_i64() == Some(0) || code.as_u64() == Some(0) => {}
        Some(code) => {
            return Err(format!(
                "官方接口返回业务错误 code={}",
                code_display(code)
            ));
        }
    }
    let models = body
        .get("data")
        .and_then(|data| data.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| "官方清单结构异常".to_string())?;

    let mut deduped: BTreeMap<String, OfficialModel> = BTreeMap::new();
    for item in models {
        let Some(raw_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let id = raw_id.trim();
        if id.is_empty() {
            continue;
        }
        let lower = id.to_ascii_lowercase();
        if matches!(lower.as_str(), "auto" | "router" | "default-model") {
            continue;
        }
        let Some(max_input_tokens) = positive_number(item.get("maxInputTokens")) else {
            continue;
        };
        let Some(max_output_tokens) = positive_number(item.get("maxOutputTokens")) else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let credits = parse_credits(item.get("credits"));
        deduped.entry(id.to_string()).or_insert_with(|| OfficialModel {
            id: id.to_string(),
            name,
            credits,
            max_input_tokens: Some(max_input_tokens),
            max_output_tokens: Some(max_output_tokens),
        });
    }
    Ok(deduped.into_values().collect())
}

pub(crate) fn catalog_is_fresh(fetched_at_ms: i64, now_ms: i64, ttl_secs: i64) -> bool {
    fetched_at_ms > 0
        && now_ms.saturating_sub(fetched_at_ms) < ttl_secs.saturating_mul(1000)
}

pub(crate) fn cache_file_path(store_dir: &Path) -> PathBuf {
    store_dir.join(OFFICIAL_MODELS_CACHE_FILE)
}

pub(crate) fn load_catalog_cache(store_dir: &Path) -> OfficialCatalogCache {
    let empty = OfficialCatalogCache::empty();
    let Ok(text) = std::fs::read_to_string(cache_file_path(store_dir)) else {
        return empty;
    };
    let Ok(cache) = serde_json::from_str::<OfficialCatalogCache>(&text) else {
        return empty;
    };
    if cache.version != 1 {
        return empty;
    }
    cache
}

pub(crate) fn save_catalog_cache(store_dir: &Path, cache: &OfficialCatalogCache) {
    let mut normalized = cache.clone();
    normalized.version = 1;
    let Ok(text) = serde_json::to_string_pretty(&normalized) else {
        eprintln!("[relay_catalog] 序列化官方清单缓存失败");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(store_dir) {
        eprintln!("[relay_catalog] 创建缓存目录失败: {e}");
        return;
    }
    if let Err(e) = crate::modules::config::atomic_write(&cache_file_path(store_dir), &text) {
        eprintln!("[relay_catalog] 写入官方清单缓存失败: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-relay-catalog-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_official_catalog_filters_and_sorts() {
        let body = json!({
            "code": 0,
            "data": {
                "models": [
                    {"id": " fast-model ", "name": "快速模型", "credits": 1, "maxInputTokens": 128000, "maxOutputTokens": 8192},
                    {"id": "claude-sonnet-4-5", "name": "Claude Sonnet", "credits": "1.5", "maxInputTokens": 200000, "maxOutputTokens": 16000},
                    {"id": "auto", "name": "auto", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "Router", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "DEFAULT-MODEL", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "no-max-out", "maxInputTokens": 100},
                    {"id": "zero-max-in", "maxInputTokens": 0, "maxOutputTokens": 10},
                    {"id": "str-max-in", "maxInputTokens": "100", "maxOutputTokens": 10},
                    {"id": "", "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": 123, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "fast-model", "name": "后到", "credits": 9, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "bad-credits", "credits": "abc", "maxInputTokens": 1000, "maxOutputTokens": 100}
                ],
                "agents": [{"name": "cli", "models": ["fast-model"]}]
            }
        });
        let models = parse_official_catalog(&body).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["bad-credits", "claude-sonnet-4-5", "fast-model"]
        );
        let claude = &models[1];
        assert_eq!(claude.name.as_deref(), Some("Claude Sonnet"));
        assert_eq!(claude.credits, Some(1.5));
        assert_eq!(claude.max_input_tokens, Some(200000));
        assert_eq!(claude.max_output_tokens, Some(16000));
        let fast = &models[2];
        assert_eq!(fast.name.as_deref(), Some("快速模型"));
        assert_eq!(fast.credits, Some(1.0));
        assert_eq!(models[0].credits, None);
        assert_eq!(models[0].name, None);
        // 缺 agents 字段不影响结果。
        let without_agents = json!({
            "code": 0,
            "data": {"models": [{"id": "m1", "maxInputTokens": 10, "maxOutputTokens": 2}]}
        });
        assert_eq!(parse_official_catalog(&without_agents).unwrap().len(), 1);
    }

    #[test]
    fn parse_official_catalog_rejects_bad_envelopes() {
        for body in [
            json!({"data": {"models": []}}),
            json!({"code": 5, "data": {"models": []}}),
            json!({"code": "x", "data": {"models": []}}),
        ] {
            let err = parse_official_catalog(&body).unwrap_err();
            assert!(err.contains("业务错误 code="), "{err}");
        }
        for body in [
            json!({"code": 0}),
            json!({"code": 0, "data": {}}),
            json!({"code": 0, "data": {"models": {}}}),
        ] {
            assert_eq!(
                parse_official_catalog(&body).unwrap_err(),
                "官方清单结构异常"
            );
        }
    }

    #[test]
    fn catalog_urls_are_variant_scoped_and_never_cross_variants() {
        let cn = catalog_urls(WbVariant::Cn);
        assert_eq!(cn, vec![CN_CATALOG_PRIMARY, CN_CATALOG_FALLBACK]);
        let ai = catalog_urls(WbVariant::Ai);
        assert_eq!(ai.len(), 1);
        assert_eq!(ai[0], AI_CATALOG_PRIMARY);
        let cn_host = ["copilot", "tencent", "com"].join(".");
        assert!(ai.iter().all(|url| !url.contains(&cn_host)));
        assert_eq!(CatalogVariant::from(WbVariant::Cn), CatalogVariant::Cn);
        assert_eq!(CatalogVariant::from(WbVariant::Ai), CatalogVariant::Ai);
    }

    #[test]
    fn catalog_request_headers_differ_per_variant() {
        let mut cn_acc = json!({"uid": "u1", "access_token": "secret-at", "variant": "cn", "domain": "www.codebuddy.cn"});
        cn_acc["enterpriseId"] = json!("ent-1");
        let headers = catalog_request_headers(&cn_acc, &cn_acc, WbVariant::Cn, Some("v3:dev"));
        let get = |k: &str| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("Authorization").as_deref(), Some("Bearer secret-at"));
        assert_eq!(get("X-User-Id").as_deref(), Some("u1"));
        assert_eq!(get("X-Enterprise-Id").as_deref(), Some("ent-1"));
        assert_eq!(get("X-Product").as_deref(), Some("SaaS"));
        assert_eq!(get("X-Requested-With").as_deref(), Some("XMLHttpRequest"));
        assert_eq!(get("Accept-Language").as_deref(), Some("zh-CN"));
        assert_eq!(get("X-Device-Token").as_deref(), Some("v3:dev"));
        assert_eq!(get("Accept-Encoding").as_deref(), Some("identity"));
        let cn_ua = get("User-Agent").unwrap();
        assert!(cn_ua.starts_with("WorkBuddy/"), "{cn_ua}");
        assert!(get("traceparent").is_some());
        for banned in ["origin", "referer", "cookie", "x-machine-id", "x-session-id"] {
            assert!(get(banned).is_none(), "{banned}");
        }

        let cn_no_ticket = catalog_request_headers(&cn_acc, &cn_acc, WbVariant::Cn, None);
        assert!(cn_no_ticket
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-device-token")));

        let ai_acc = json!({"uid": "u2", "access_token": "secret-ai", "variant": "ai", "domain": "www.workbuddy.ai"});
        let ai_headers =
            catalog_request_headers(&ai_acc, &ai_acc, WbVariant::Ai, Some("v3:must-not-send"));
        let aget = |k: &str| {
            ai_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(aget("Accept-Language").as_deref(), Some("en-US"));
        assert_eq!(aget("X-Product").as_deref(), Some("SaaS"));
        assert_eq!(aget("X-Requested-With").as_deref(), Some("XMLHttpRequest"));
        assert_eq!(aget("Authorization").as_deref(), Some("Bearer secret-ai"));
        let ai_ua = aget("User-Agent").unwrap();
        assert!(ai_ua.starts_with("workbuddy-ai/"), "{ai_ua}");
        for banned in [
            "x-device-token",
            "x-machine-id",
            "x-session-id",
            "x-device-token-error",
            "origin",
            "referer",
            "cookie",
        ] {
            assert!(aget(banned).is_none(), "{banned}");
        }
    }

    #[test]
    fn catalog_is_fresh_ttl_boundaries() {
        let ttl = 300;
        assert!(catalog_is_fresh(1000, 1000 + ttl * 1000 - 1, ttl));
        assert!(!catalog_is_fresh(1000, 1000 + ttl * 1000, ttl));
        assert!(!catalog_is_fresh(0, 10, ttl));
        assert!(!catalog_is_fresh(0, 0, ttl));
    }

    #[test]
    fn catalog_cache_roundtrip_keeps_slots_separate_and_ignores_corruption() {
        let dir = temp_dir("cache");
        let mut cache = OfficialCatalogCache::empty();
        cache.cn.fetched_at = 111;
        cache.cn.models.push(OfficialModel {
            id: "cn-m1".into(),
            name: Some("国内模型".into()),
            credits: Some(2.0),
            max_input_tokens: Some(100),
            max_output_tokens: Some(10),
        });
        save_catalog_cache(&dir, &cache);
        let mut with_ai = load_catalog_cache(&dir);
        assert_eq!(with_ai.cn.fetched_at, 111);
        assert_eq!(with_ai.cn.models.len(), 1);
        assert!(with_ai.ai.models.is_empty());
        with_ai.ai.fetched_at = 222;
        with_ai.ai.models.push(OfficialModel {
            id: "ai-m1".into(),
            name: None,
            credits: None,
            max_input_tokens: Some(200),
            max_output_tokens: Some(20),
        });
        save_catalog_cache(&dir, &with_ai);
        let loaded = load_catalog_cache(&dir);
        assert_eq!(loaded.cn.fetched_at, 111);
        assert_eq!(loaded.cn.models[0].id, "cn-m1");
        assert_eq!(loaded.ai.fetched_at, 222);
        assert_eq!(loaded.ai.models[0].id, "ai-m1");
        assert_eq!(loaded.version, 1);

        std::fs::write(cache_file_path(&dir), "{broken").unwrap();
        let corrupt = load_catalog_cache(&dir);
        assert!(corrupt.cn.models.is_empty() && corrupt.ai.models.is_empty());

        std::fs::write(cache_file_path(&dir), r#"{"version":2,"cn":{"fetchedAt":1,"models":[{"id":"x"}]}}"#).unwrap();
        let wrong_version = load_catalog_cache(&dir);
        assert!(wrong_version.cn.models.is_empty());
        assert_eq!(wrong_version.version, 1);

        let missing = temp_dir("missing");
        let none = load_catalog_cache(&missing.join("nope"));
        assert!(none.cn.models.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&missing).unwrap();
    }
}
