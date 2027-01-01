//! 官方模型清单（A）：按绑定账号档位拉取官方当前可用模型、清洗并按档位分槽缓存。
//!
//! `copilot.tencent.com` 域名只允许出现在本文件；聊天上游仍走 `official_chat::chat_base`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::stream::{FuturesOrdered, StreamExt};
use serde_json::Value;

use crate::modules::variant::WbVariant;
use crate::modules::{account, official_chat};

/// CN 档位：先主域 `/v3/config`，再镜像域 `/v3/config`，最后 `/v2/enterprises/personal/models`。
pub(crate) const CN_CATALOG_PRIMARY: &str = "https://www.workbuddy.cn/v3/config";
pub(crate) const CN_CATALOG_MIRROR: &str = "https://copilot.tencent.com/v3/config";
pub(crate) const CN_CATALOG_FALLBACK: &str =
    "https://www.workbuddy.cn/v2/enterprises/personal/models";
/// AI 档位：按账号域名单档单选（不跨档）。
pub(crate) const AI_CATALOG_PRIMARY: &str = "https://www.workbuddy.ai/v3/config";
pub(crate) const AI_CATALOG_CODEBUDDY: &str = "https://www.codebuddy.ai/v3/config";

/// v3/config 黄金头集固定值（按档位分派）。
const CN_USER_AGENT: &str = "WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0";
const AI_USER_AGENT: &str = "WorkBuddy/5.13.4 workbuddy-ai/5.13.4 CLI/2.185.0";
const CN_CLIENT_VERSION: &str = "5.13.2";
const AI_CLIENT_VERSION: &str = "5.13.4";
const CN_CLIENT_PRODUCT: &str = "WorkBuddy";
const AI_CLIENT_PRODUCT: &str = "workbuddy-ai";

pub const OFFICIAL_MODELS_CACHE_FILE: &str = "relay_official_models.json";
pub const OFFICIAL_MODELS_TTL_SECS: i64 = 300;
/// 缓存格式版本：v2 起带倍率（x0.11 字符串形态）与思考档位/能力字段；v3 起带 `contextWindow`
/// （可选上下文长度）；v4 起保留官方目录顺序并把客户端默认 agent 的常用模型置前（v3 及更早
/// 按 id 字母序落盘）。旧版缓存读到即丢弃并重新拉取。
pub const OFFICIAL_MODELS_CACHE_VERSION: u32 = 4;

/// 单 URL 拉取超时（发送 + 读取响应体各自独立计时）。多个目录 URL 并发拉取后，
/// 同步等待的最坏耗时从「串行 3×10s」收敛到「一次 6s」；6s 足够覆盖冷连接 + TLS 握手。
const CATALOG_FETCH_TIMEOUT: Duration = Duration::from_secs(6);

/// 官方 `reasoning` 块（归一化后）：支持的思考档位、默认档位、是否允许关闭思考。
/// 仅有单值 `effort`（无 `supportedEfforts`）的模型在解析时折成「只支持这一档、默认也是这一档」。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OfficialReasoning {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_disable_thinking: Option<bool>,
}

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
    /// 官方 `supportsReasoning`；缺省 = 目录没声明（非对话/旧模型）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    /// 官方 `onlyReasoning`（仅思考模式）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_reasoning: Option<bool>,
    /// 官方 `supportsImages`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    /// 官方 `supportsToolCall`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    /// 官方 `reasoning`（思考档位）；缺省 = 官方未声明思考档位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<OfficialReasoning>,
    /// 官方 `contextWindow`（默认长度 + 可选长度列表）；缺省 = 官方未声明（如 fast-model）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<OfficialContextWindow>,
    /// 是否在官方 `agents[default].models` 列表中（客户端模型选择器可见的常用模型，排序时置前）。
    #[serde(default)]
    pub client_listed: bool,
}

/// 官方 `contextWindow` 块：默认上下文长度与可选长度（升序去重，单位 token）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OfficialContextWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_lengths: Vec<u64>,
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
            version: OFFICIAL_MODELS_CACHE_VERSION,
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

/// 纯函数：某档位的尝试序列（CN 3 个；AI 按账号域名 1 个），保证不跨档位。
pub(crate) fn catalog_urls_for(account: &Value, variant: WbVariant) -> Vec<&'static str> {
    match CatalogVariant::from(variant) {
        CatalogVariant::Cn => vec![CN_CATALOG_PRIMARY, CN_CATALOG_MIRROR, CN_CATALOG_FALLBACK],
        CatalogVariant::Ai => {
            let codebuddy_domain = account::get_str(account, "domain")
                .is_some_and(|domain| domain.to_ascii_lowercase().contains("codebuddy.ai"));
            if codebuddy_domain {
                vec![AI_CATALOG_CODEBUDDY]
            } else {
                vec![AI_CATALOG_PRIMARY]
            }
        }
    }
}

fn client_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// 目录接口请求头（v3/config 黄金集）：`build_auth_headers` 打底，按档位补齐固定头。
/// 每次调用生成新的 `X-Request-ID`（32 位小写 hex uuid v4）；不发 Origin/Referer/Cookie。
pub(crate) fn catalog_request_headers(
    account: &Value,
    resolved: &Value,
    variant: WbVariant,
    device_token: Option<&str>,
) -> Vec<(String, String)> {
    let mut map = account::build_auth_headers(resolved);
    map.insert(
        "Accept".to_string(),
        "application/json, text/plain, */*".to_string(),
    );
    // 沿用 build_auth_headers 的 X-Domain；账号缺 domain 字段时回落档位裸主机名，避免空域。
    if !map.contains_key("X-Domain") {
        map.insert(
            "X-Domain".to_string(),
            official_chat::report_host(account).to_string(),
        );
    }

    let catalog = CatalogVariant::from(variant);
    let (user_agent, client_version, client_product) = match catalog {
        CatalogVariant::Cn => (CN_USER_AGENT, CN_CLIENT_VERSION, CN_CLIENT_PRODUCT),
        CatalogVariant::Ai => (AI_USER_AGENT, AI_CLIENT_VERSION, AI_CLIENT_PRODUCT),
    };
    let pairs = [
        ("User-Agent", user_agent.to_string()),
        ("X-Product", "SaaS".to_string()),
        ("X-Requested-With", "XMLHttpRequest".to_string()),
        ("X-Request-ID", uuid::Uuid::new_v4().simple().to_string()),
        ("X-Client-Version", client_version.to_string()),
        ("X-Client-Platform", client_platform().to_string()),
        ("X-Client-Product", client_product.to_string()),
        ("Connection", "close".to_string()),
        ("Accept-Encoding", "identity".to_string()),
    ];
    for (k, v) in pairs {
        map.insert(k.to_string(), v);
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
    let urls = catalog_urls_for(account, variant);
    fetch_official_models_with(client, account, variant, &urls, device_token.as_deref()).await
}

fn to_header_map(pairs: Vec<(String, String)>) -> reqwest::header::HeaderMap {
    let mut req_headers = reqwest::header::HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(&v),
        ) {
            req_headers.insert(name, value);
        }
    }
    req_headers
}

/// 可注入 URL 与设备票的拉取实现（仅测试注入用，生产入口仍为 `fetch_official_models`）。
/// 每次 URL 尝试都重新生成头（独立 `X-Request-ID`）。
pub(crate) async fn fetch_official_models_with(
    client: &reqwest::Client,
    account: &Value,
    variant: WbVariant,
    urls: &[&str],
    device_token: Option<&str>,
) -> Result<Vec<OfficialModel>, String> {
    // 所有候选 URL 并发拉取（每次尝试独立请求头 / 独立超时），用 FuturesOrdered 按 URL
    // 优先级逐个收割：主 URL 成功即刻返回、不再等慢兜底 URL；主 URL 失败/为空时取后续
    // 第一个非空成功；全部失败时错误仍保留主 URL 的原因，回退语义不变。
    let mut requests: FuturesOrdered<_> = urls
        .iter()
        .copied()
        .map(|url| {
            let req_headers = to_header_map(catalog_request_headers(
                account,
                account,
                variant,
                device_token,
            ));
            async move { fetch_catalog_once(client, url, &req_headers).await }
        })
        .collect();
    let mut index = 0usize;
    let mut primary_error: Option<String> = None;
    while let Some(outcome) = requests.next().await {
        match outcome {
            Ok(models) if !models.is_empty() => return Ok(models),
            Ok(_) => {
                if index == 0 {
                    primary_error = Some("官方清单为空".to_string());
                }
            }
            Err(err) => {
                if index == 0 {
                    primary_error = Some(err);
                }
            }
        }
        index += 1;
    }
    Err(primary_error.unwrap_or_else(|| "官方清单拉取失败".to_string()))
}

async fn fetch_catalog_once(
    client: &reqwest::Client,
    url: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<OfficialModel>, String> {
    let resp = match tokio::time::timeout(
        CATALOG_FETCH_TIMEOUT,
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
    let text = match tokio::time::timeout(CATALOG_FETCH_TIMEOUT, resp.text()).await {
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

fn parse_credits_str(raw: &str) -> Option<f64> {
    // 实测上游写法：`x0.11`、`0.11`、`x0.34 credits`、`x0.00`（也容忍 `X` / `×` 前缀）。
    let token = raw.split_whitespace().next()?;
    let body = token
        .strip_prefix('x')
        .or_else(|| token.strip_prefix('X'))
        .or_else(|| token.strip_prefix('×'))
        .unwrap_or(token);
    if body.is_empty() {
        return None;
    }
    body.parse::<f64>().ok()
}

/// 倍率：官方返回的是 `"x0.11"` / `"x1.33 credits"` 这类字符串（少数旧数据是数字）。
fn parse_credits(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let parsed = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => parse_credits_str(s),
        _ => None,
    };
    parsed.filter(|n| n.is_finite())
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 解析官方 `reasoning` 块（两种形态）：
/// - 形态 A：`{supportedEfforts, defaultEffort, canDisableThinking}`（可多档）；
/// - 形态 B：只有单值 `effort`（如 `{effort:"medium"}`）→ 折成「仅支持这一档、默认这一档」。
fn parse_reasoning(value: Option<&Value>) -> Option<OfficialReasoning> {
    let obj = value?.as_object()?;
    let mut supported_efforts: Vec<String> = Vec::new();
    if let Some(items) = obj.get("supportedEfforts").and_then(Value::as_array) {
        for item in items {
            let Some(level) = non_empty_str(Some(item)) else {
                continue;
            };
            if !supported_efforts.iter().any(|existing| existing == &level) {
                supported_efforts.push(level);
            }
        }
    }
    let default_effort = non_empty_str(obj.get("defaultEffort"));
    let fixed_effort = non_empty_str(obj.get("effort"));
    let can_disable_thinking = obj.get("canDisableThinking").and_then(Value::as_bool);
    // 单档形态：只声明了 effort，没有 supportedEfforts。
    if supported_efforts.is_empty() {
        if let Some(level) = fixed_effort.as_deref() {
            supported_efforts.push(level.to_string());
        }
    }
    let default_effort = default_effort
        .or(fixed_effort)
        .or_else(|| (supported_efforts.len() == 1).then(|| supported_efforts[0].clone()));
    if supported_efforts.is_empty() && default_effort.is_none() && can_disable_thinking.is_none() {
        return None;
    }
    Some(OfficialReasoning {
        supported_efforts,
        default_effort,
        can_disable_thinking,
    })
}

/// 解析官方 `contextWindow` 块：`{defaultLength, supportedLengths}`；全空返回 None。
fn parse_context_window(value: Option<&Value>) -> Option<OfficialContextWindow> {
    let obj = value?.as_object()?;
    let default_length = positive_number(obj.get("defaultLength"));
    let mut supported_lengths: Vec<u64> = obj
        .get("supportedLengths")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|v| positive_number(Some(v))).collect())
        .unwrap_or_default();
    supported_lengths.sort_unstable();
    supported_lengths.dedup();
    if default_length.is_none() && supported_lengths.is_empty() {
        return None;
    }
    Some(OfficialContextWindow {
        default_length,
        supported_lengths,
    })
}

/// 纯函数：把官方响应体清洗成模型清单（两档位同构）。
/// 客户端「常用模型」顺序：取 `data.agents` 中带 `default` 标签的 agent 的 `models` 列表
/// （没有带 default 标签的 agent 时退回第一个带非空 models 的 agent）。顺序即客户端模型选择器顺序。
fn client_model_order(data: &Value) -> Vec<String> {
    let Some(agents) = data.get("agents").and_then(Value::as_array) else {
        return Vec::new();
    };
    let has_default_tag = |agent: &Value| {
        agent
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| tags.iter().any(|t| t.as_str() == Some("default")))
            .unwrap_or(false)
    };
    let mut selected: Vec<&Value> = agents.iter().filter(|a| has_default_tag(a)).collect();
    if selected.is_empty() {
        if let Some(first) = agents.iter().find(|a| {
            a.get("models")
                .and_then(Value::as_array)
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }) {
            selected.push(first);
        }
    }
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for agent in selected {
        let Some(models) = agent.get("models").and_then(Value::as_array) else {
            continue;
        };
        for item in models {
            let Some(raw) = item.as_str() else {
                continue;
            };
            let id = raw.trim();
            if !id.is_empty() && seen.insert(id.to_string()) {
                order.push(id.to_string());
            }
        }
    }
    order
}

/// 常用模型优先：默认 agent 模型列表里的按客户端顺序置前，其余保持官方目录原顺序排在后面，
/// 使客户端可见模型在上、旧模型/实验模型/非对话模型落到列表下方。
fn prioritize_client_models(
    mut models: Vec<OfficialModel>,
    client_order: &[String],
) -> Vec<OfficialModel> {
    if client_order.is_empty() {
        return models;
    }
    let rank: HashMap<&str, usize> = client_order
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    for model in &mut models {
        model.client_listed = rank.contains_key(model.id.as_str());
    }
    let mut listed: Vec<(usize, OfficialModel)> = Vec::new();
    let mut rest: Vec<OfficialModel> = Vec::new();
    for model in models {
        match rank.get(model.id.as_str()) {
            Some(&idx) => listed.push((idx, model)),
            None => rest.push(model),
        }
    }
    listed.sort_by_key(|(idx, _)| *idx);
    let mut ordered: Vec<OfficialModel> = listed.into_iter().map(|(_, m)| m).collect();
    ordered.extend(rest);
    ordered
}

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
    let data = body
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| "官方清单结构异常".to_string())?;
    let models = data
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "官方清单结构异常".to_string())?;

    let mut seen: HashSet<String> = HashSet::new();
    let mut parsed: Vec<OfficialModel> = Vec::new();
    for item in models {
        if item.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let model = match item {
            // 兼容字符串数组形式：仅 id，其余字段 None。
            Value::String(raw_id) => {
                let id = raw_id.trim();
                if id.is_empty() {
                    continue;
                }
                OfficialModel {
                    id: id.to_string(),
                    name: None,
                    credits: None,
                    max_input_tokens: None,
                    max_output_tokens: None,
                    supports_reasoning: None,
                    only_reasoning: None,
                    supports_images: None,
                    supports_tool_call: None,
                    reasoning: None,
                    context_window: None,
                    client_listed: false,
                }
            }
            Value::Object(obj) => {
                let Some(raw_id) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let id = raw_id.trim();
                if id.is_empty() {
                    continue;
                }
                let name = non_empty_str(obj.get("name"));
                let reasoning = parse_reasoning(obj.get("reasoning"));
                OfficialModel {
                    id: id.to_string(),
                    name,
                    credits: parse_credits(obj.get("credits")),
                    // 缺上限不再丢条目：按 None 保留（写入 models.json 时由调用方兜底默认值）。
                    max_input_tokens: positive_number(obj.get("maxInputTokens")),
                    max_output_tokens: positive_number(obj.get("maxOutputTokens")),
                    supports_reasoning: obj.get("supportsReasoning").and_then(Value::as_bool),
                    only_reasoning: obj.get("onlyReasoning").and_then(Value::as_bool),
                    supports_images: obj.get("supportsImages").and_then(Value::as_bool),
                    supports_tool_call: obj.get("supportsToolCall").and_then(Value::as_bool),
                    reasoning,
                    context_window: parse_context_window(obj.get("contextWindow")),
                    client_listed: false,
                }
            }
            _ => continue,
        };
        let lower = model.id.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "auto" | "auto-chat" | "router" | "default-model"
        ) {
            continue;
        }
        // 去重保留首次出现（顺序即官方目录顺序，不再按 id 字母序）。
        if !seen.insert(model.id.clone()) {
            continue;
        }
        parsed.push(model);
    }
    Ok(prioritize_client_models(parsed, &client_model_order(data)))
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
    if cache.version != OFFICIAL_MODELS_CACHE_VERSION {
        return empty;
    }
    cache
}

pub(crate) fn save_catalog_cache(store_dir: &Path, cache: &OfficialCatalogCache) {
    let mut normalized = cache.clone();
    normalized.version = OFFICIAL_MODELS_CACHE_VERSION;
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
    fn parse_official_catalog_filters_and_preserves_order() {
        let body = json!({
            "code": 0,
            "data": {
                "models": [
                    {"id": " fast-model ", "name": "快速模型", "credits": 1, "maxInputTokens": 128000, "maxOutputTokens": 8192},
                    {"id": "claude-sonnet-4-5", "name": "Claude Sonnet", "credits": "1.5", "maxInputTokens": 200000, "maxOutputTokens": 16000},
                    {"id": "auto", "name": "auto", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "Auto-Chat", "credits": 1},
                    {"id": "Router", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "DEFAULT-MODEL", "credits": 1, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "no-max-out", "maxInputTokens": 100},
                    {"id": "no-max-in", "maxOutputTokens": 10},
                    {"id": "zero-max-in", "maxInputTokens": 0, "maxOutputTokens": 10},
                    {"id": "str-max-in", "maxInputTokens": "100", "maxOutputTokens": 10},
                    {"id": "disabled-model", "disabled": true, "maxInputTokens": 100, "maxOutputTokens": 10},
                    {"id": "enabled-model", "disabled": false, "maxInputTokens": 100, "maxOutputTokens": 10},
                    {"id": "", "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": 123, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "fast-model", "name": "后到", "credits": 9, "maxInputTokens": 1, "maxOutputTokens": 1},
                    {"id": "bad-credits", "credits": "abc", "maxInputTokens": 1000, "maxOutputTokens": 100}
                ]
            }
        });
        let models = parse_official_catalog(&body).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        // 保持官方目录原顺序（不再按 id 字母序重排），重复 id 保留首次出现。
        assert_eq!(
            ids,
            vec![
                "fast-model",
                "claude-sonnet-4-5",
                "no-max-out",
                "no-max-in",
                "zero-max-in",
                "str-max-in",
                "enabled-model",
                "bad-credits"
            ]
        );
        let claude = &models[1];
        assert_eq!(claude.name.as_deref(), Some("Claude Sonnet"));
        assert_eq!(claude.credits, Some(1.5));
        assert_eq!(claude.max_input_tokens, Some(200000));
        assert_eq!(claude.max_output_tokens, Some(16000));
        let fast = &models[0];
        assert_eq!(fast.name.as_deref(), Some("快速模型"));
        assert_eq!(fast.credits, Some(1.0));
        assert_eq!(fast.max_input_tokens, Some(128000));
        assert_eq!(fast.max_output_tokens, Some(8192));
        // 缺上限不再丢条目：按 None 保留。
        let no_max_in = &models[3];
        assert_eq!(no_max_in.max_input_tokens, None);
        assert_eq!(no_max_in.max_output_tokens, Some(10));
        let no_max_out = &models[2];
        assert_eq!(no_max_out.max_input_tokens, Some(100));
        assert_eq!(no_max_out.max_output_tokens, None);
        // 非数值上限等同缺失（宽松解析不报错）。
        assert_eq!(models[5].max_input_tokens, None);
        assert_eq!(models[5].max_output_tokens, Some(10));
        assert_eq!(models[7].credits, None);
        assert_eq!(models[7].name, None);
        // 缺 agents 字段不影响结果，且不标记常用。
        let without_agents = json!({
            "code": 0,
            "data": {"models": [{"id": "m1", "maxInputTokens": 10, "maxOutputTokens": 2}]}
        });
        let parsed_without_agents = parse_official_catalog(&without_agents).unwrap();
        assert_eq!(parsed_without_agents.len(), 1);
        assert!(!parsed_without_agents[0].client_listed);
    }

    #[test]
    fn parse_official_catalog_prioritizes_default_agent_models_in_client_order() {
        let body = json!({
            "code": 0,
            "data": {
                "models": [
                    {"id": "old-a", "name": "旧 A"},
                    {"id": "client-b", "name": "常用 B"},
                    {"id": "old-c", "name": "旧 C"},
                    {"id": "client-a", "name": "常用 A"},
                    {"id": "client-d", "name": "常用 D"}
                ],
                "agents": [
                    {"name": "other", "tags": ["cli"], "models": ["old-c", "old-a"]},
                    {"name": "cli", "tags": ["cli", "default"], "models": ["client-d", " client-a ", "missing", "client-a", 42]},
                    {"name": "extra", "tags": ["default"], "models": ["client-b"]}
                ]
            }
        });
        let models = parse_official_catalog(&body).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        // 默认 agent 列出的模型按客户端顺序置前（多 default agent 依次拼接、去重、忽略未知 id），
        // 其余保持官方目录原顺序排在下面。
        assert_eq!(ids, vec!["client-d", "client-a", "client-b", "old-a", "old-c"]);
        let flags: Vec<bool> = models.iter().map(|m| m.client_listed).collect();
        assert_eq!(flags, vec![true, true, true, false, false]);
    }

    #[test]
    fn parse_official_catalog_client_order_falls_back_to_first_agent_with_models() {
        let body = json!({
            "code": 0,
            "data": {
                "models": [
                    {"id": "a"},
                    {"id": "b"},
                    {"id": "c"}
                ],
                "agents": [
                    {"name": "empty", "tags": ["cli"], "models": []},
                    {"name": "cli", "tags": ["cli"], "models": ["c"]},
                    {"name": "second", "tags": ["cli"], "models": ["a"]}
                ]
            }
        });
        let models = parse_official_catalog(&body).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["c", "a", "b"]);
        let flags: Vec<bool> = models.iter().map(|m| m.client_listed).collect();
        assert_eq!(flags, vec![true, false, false]);
    }

    #[test]
    fn parse_official_catalog_accepts_string_model_list() {
        let body = json!({
            "code": 0,
            "data": {"models": ["m2", " m1 ", "", "auto", "m1", 42]}
        });
        let models = parse_official_catalog(&body).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m2", "m1"]
        );
        for m in &models {
            assert_eq!(m.name, None);
            assert_eq!(m.credits, None);
            assert_eq!(m.max_input_tokens, None);
            assert_eq!(m.max_output_tokens, None);
        }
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
        let cn_acc = json!({"domain": "www.workbuddy.cn"});
        let cn = catalog_urls_for(&cn_acc, WbVariant::Cn);
        assert_eq!(
            cn,
            vec![CN_CATALOG_PRIMARY, CN_CATALOG_MIRROR, CN_CATALOG_FALLBACK]
        );
        assert_eq!(CN_CATALOG_PRIMARY, "https://www.workbuddy.cn/v3/config");
        assert_eq!(CN_CATALOG_MIRROR, "https://copilot.tencent.com/v3/config");
        assert_eq!(
            CN_CATALOG_FALLBACK,
            "https://www.workbuddy.cn/v2/enterprises/personal/models"
        );
        // CN 不受账号域名影响：即使误带 ai 域名也不跨档。
        assert_eq!(
            catalog_urls_for(&json!({"domain": "www.workbuddy.ai"}), WbVariant::Cn),
            cn
        );

        // AI 只打自己域名；domain 含 codebuddy.ai 走 codebuddy，否则 workbuddy.ai。
        assert_eq!(
            catalog_urls_for(&json!({"domain": "www.workbuddy.ai"}), WbVariant::Ai),
            vec![AI_CATALOG_PRIMARY]
        );
        assert_eq!(
            catalog_urls_for(&json!({}), WbVariant::Ai),
            vec![AI_CATALOG_PRIMARY]
        );
        assert_eq!(AI_CATALOG_PRIMARY, "https://www.workbuddy.ai/v3/config");
        for domain in ["www.codebuddy.ai", "CodeBuddy.AI", "codebuddy.ai"] {
            assert_eq!(
                catalog_urls_for(&json!({"domain": domain}), WbVariant::Ai),
                vec![AI_CATALOG_CODEBUDDY],
                "{domain}"
            );
        }
        assert_eq!(
            AI_CATALOG_CODEBUDDY,
            "https://www.codebuddy.ai/v3/config"
        );

        let cn_host = ["copilot", "tencent", "com"].join(".");
        for url in catalog_urls_for(&json!({"domain": "www.workbuddy.ai"}), WbVariant::Ai)
            .into_iter()
            .chain(catalog_urls_for(&json!({"domain": "www.codebuddy.ai"}), WbVariant::Ai))
        {
            assert!(!url.contains(&cn_host), "{url}");
            assert!(url.contains("workbuddy.ai") || url.contains("codebuddy.ai"), "{url}");
        }
        for url in &cn {
            assert!(!url.contains("workbuddy.ai"), "{url}");
            assert!(!url.contains("codebuddy.ai"), "{url}");
        }
        assert_eq!(CatalogVariant::from(WbVariant::Cn), CatalogVariant::Cn);
        assert_eq!(CatalogVariant::from(WbVariant::Ai), CatalogVariant::Ai);
    }

    #[test]
    fn catalog_request_headers_follow_golden_set_per_variant() {
        let mut cn_acc = json!({"uid": "u1", "access_token": "secret-at", "variant": "cn", "domain": "www.workbuddy.cn"});
        cn_acc["enterpriseId"] = json!("ent-1");
        let headers = catalog_request_headers(&cn_acc, &cn_acc, WbVariant::Cn, Some("v3:dev"));
        let get = |k: &str| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        let expected_platform = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        assert_eq!(get("Authorization").as_deref(), Some("Bearer secret-at"));
        assert_eq!(
            get("Accept").as_deref(),
            Some("application/json, text/plain, */*")
        );
        assert_eq!(
            get("User-Agent").as_deref(),
            Some("WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0")
        );
        assert_eq!(get("X-User-Id").as_deref(), Some("u1"));
        assert_eq!(get("X-Domain").as_deref(), Some("www.workbuddy.cn"));
        assert_eq!(get("X-Enterprise-Id").as_deref(), Some("ent-1"));
        assert_eq!(get("X-Tenant-Id").as_deref(), Some("ent-1"));
        assert_eq!(get("X-Product").as_deref(), Some("SaaS"));
        assert_eq!(get("X-Requested-With").as_deref(), Some("XMLHttpRequest"));
        assert_eq!(get("X-Client-Version").as_deref(), Some("5.13.2"));
        assert_eq!(get("X-Client-Platform").as_deref(), Some(expected_platform));
        assert_eq!(get("X-Client-Product").as_deref(), Some("WorkBuddy"));
        assert_eq!(get("Connection").as_deref(), Some("close"));
        assert_eq!(get("Accept-Encoding").as_deref(), Some("identity"));
        assert_eq!(get("X-Device-Token").as_deref(), Some("v3:dev"));
        let req_id = get("X-Request-ID").unwrap();
        assert_eq!(req_id.len(), 32, "{req_id}");
        assert!(req_id
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        for removed in [
            "x-ide-version",
            "x-ide-type",
            "x-ide-name",
            "accept-language",
            "x-private-data",
            "traceparent",
            "b3",
            "x-b3-traceid",
            "x-b3-spanid",
            "x-b3-sampled",
            "x-trace-id",
        ] {
            assert!(get(removed).is_none(), "{removed}");
        }
        for banned in [
            "origin",
            "referer",
            "cookie",
            "x-machine-id",
            "x-session-id",
            "x-agent-id",
        ] {
            assert!(get(banned).is_none(), "{banned}");
        }

        // 每次调用独立 X-Request-ID；无设备票/空白设备票都不带 X-Device-Token。
        let again = catalog_request_headers(&cn_acc, &cn_acc, WbVariant::Cn, None);
        let req_id2 = again
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_ne!(req_id, req_id2);
        for device in [None, Some("  ")] {
            let no_ticket = catalog_request_headers(&cn_acc, &cn_acc, WbVariant::Cn, device);
            assert!(no_ticket
                .iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("x-device-token")));
        }
        // 账号缺 domain 字段时 X-Domain 回落档位裸主机名。
        let no_domain = json!({"uid": "u3", "access_token": "t3", "variant": "cn"});
        let nd = catalog_request_headers(&no_domain, &no_domain, WbVariant::Cn, None);
        assert_eq!(
            nd.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-domain"))
                .map(|(_, v)| v.as_str()),
            Some("www.workbuddy.cn")
        );

        let ai_acc = json!({"uid": "u2", "access_token": "secret-ai", "variant": "ai", "domain": "www.workbuddy.ai"});
        let ai_headers =
            catalog_request_headers(&ai_acc, &ai_acc, WbVariant::Ai, Some("v3:must-not-send"));
        let aget = |k: &str| {
            ai_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            aget("User-Agent").as_deref(),
            Some("WorkBuddy/5.13.4 workbuddy-ai/5.13.4 CLI/2.185.0")
        );
        assert_eq!(aget("X-Client-Version").as_deref(), Some("5.13.4"));
        assert_eq!(aget("X-Client-Product").as_deref(), Some("workbuddy-ai"));
        assert_eq!(aget("X-Product").as_deref(), Some("SaaS"));
        assert_eq!(aget("X-Requested-With").as_deref(), Some("XMLHttpRequest"));
        assert_eq!(aget("Authorization").as_deref(), Some("Bearer secret-ai"));
        assert_eq!(
            aget("Accept").as_deref(),
            Some("application/json, text/plain, */*")
        );
        assert_eq!(aget("Accept-Encoding").as_deref(), Some("identity"));
        assert_eq!(aget("Connection").as_deref(), Some("close"));
        let ai_req_id = aget("X-Request-ID").unwrap();
        assert_eq!(ai_req_id.len(), 32, "{ai_req_id}");
        for banned in [
            "x-device-token",
            "x-device-token-error",
            "x-machine-id",
            "x-session-id",
            "x-ide-version",
            "x-ide-type",
            "x-ide-name",
            "accept-language",
            "x-private-data",
            "traceparent",
            "b3",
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
    fn parse_credits_accepts_official_string_forms() {
        for (raw, expected) in [
            ("x0.11", Some(0.11)),
            ("x0.00", Some(0.0)),
            ("x1.33 credits", Some(1.33)),
            ("  x0.34 credits ", Some(0.34)),
            ("X0.5", Some(0.5)),
            ("×0.7", Some(0.7)),
            ("1.5", Some(1.5)),
            ("0", Some(0.0)),
            ("", None),
            ("x", None),
            ("x credits", None),
            ("abc", None),
            ("xNaN", None),
            ("xinf", None),
        ] {
            let got = parse_credits(Some(&Value::String(raw.to_string())));
            assert_eq!(got, expected, "{raw:?}");
        }
        assert_eq!(parse_credits(Some(&json!(2))), Some(2.0));
        assert_eq!(parse_credits(Some(&json!(0.25))), Some(0.25));
        assert_eq!(parse_credits(Some(&json!(true))), None);
        assert_eq!(parse_credits(None), None);
    }

    #[test]
    fn parse_official_catalog_keeps_capabilities_and_reasoning() {
        let body = json!({
            "code": 0,
            "data": {
                "models": [
                    {
                        "id": "deepseek-v4.1-flash-sg",
                        "name": "DeepSeek-V4.1-Flash",
                        "credits": "x0.11",
                        "maxInputTokens": 1000000,
                        "maxOutputTokens": 128000,
                        "supportsReasoning": true,
                        "onlyReasoning": true,
                        "supportsImages": true,
                        "supportsToolCall": true,
                        "contextWindow": {"defaultLength": 300000, "supportedLengths": [300000, 1000000, 300000]},
                        "reasoning": {
                            "defaultEffort": "high",
                            "summary": "auto",
                            "supportedEfforts": ["low", "high", "max"],
                            "canDisableThinking": false
                        }
                    },
                    {
                        "id": "kimi-k2.8-preview",
                        "credits": "x0.77",
                        "supportsReasoning": true,
                        "onlyReasoning": true,
                        "supportsImages": true,
                        "supportsToolCall": true,
                        "reasoning": {
                            "defaultEffort": "high",
                            "supportedEfforts": ["low", "high", "max"],
                            "canDisableThinking": true
                        }
                    },
                    {
                        "id": "fast-model",
                        "credits": "x0.15",
                        "maxInputTokens": 300000,
                        "maxOutputTokens": 48000,
                        "supportsReasoning": true,
                        "onlyReasoning": true,
                        "supportsImages": true,
                        "supportsToolCall": true,
                        "reasoning": {"effort": "medium", "summary": "auto"}
                    },
                    {
                        "id": "plain-chat",
                        "supportsImages": true,
                        "supportsToolCall": true,
                        "reasoning": {"supportedEfforts": ["bogus", " low ", "low", "", 7], "defaultEffort": " "}
                    },
                    {
                        "id": "no-capabilities",
                        "maxInputTokens": 1000
                    }
                ]
            }
        });
        let models = parse_official_catalog(&body).unwrap();
        let by_id = |id: &str| models.iter().find(|m| m.id == id).unwrap();

        let sg = by_id("deepseek-v4.1-flash-sg");
        assert_eq!(sg.credits, Some(0.11));
        assert_eq!(sg.supports_reasoning, Some(true));
        assert_eq!(sg.only_reasoning, Some(true));
        assert_eq!(sg.supports_images, Some(true));
        assert_eq!(sg.supports_tool_call, Some(true));
        assert_eq!(
            sg.reasoning,
            Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: Some(false),
            })
        );
        // contextWindow：默认长度保留、可选长度升序去重；未声明时 None。
        assert_eq!(
            sg.context_window,
            Some(OfficialContextWindow {
                default_length: Some(300000),
                supported_lengths: vec![300000, 1000000],
            })
        );

        // 多档 + canDisableThinking: true 原样保留。
        let kimi = by_id("kimi-k2.8-preview");
        let kr = kimi.reasoning.as_ref().unwrap();
        assert_eq!(kr.can_disable_thinking, Some(true));
        assert_eq!(kr.supported_efforts, vec!["low", "high", "max"]);
        assert_eq!(kr.default_effort.as_deref(), Some("high"));

        // 单档形态（只有 effort）折成「仅支持这一档、默认这一档」。
        let fast = by_id("fast-model");
        assert_eq!(
            fast.reasoning,
            Some(OfficialReasoning {
                supported_efforts: vec!["medium".into()],
                default_effort: Some("medium".into()),
                can_disable_thinking: None,
            })
        );
        assert_eq!(fast.credits, Some(0.15));
        assert_eq!(fast.context_window, None);

        // 未声明 defaultEffort 但只有一档 → 默认回落该档；非法/空白档位被丢弃。
        let plain = by_id("plain-chat");
        assert_eq!(plain.credits, None);
        assert_eq!(plain.supports_reasoning, None);
        assert_eq!(plain.only_reasoning, None);
        assert_eq!(
            plain.reasoning,
            Some(OfficialReasoning {
                supported_efforts: vec!["bogus".into(), "low".into()],
                default_effort: None,
                can_disable_thinking: None,
            })
        );

        let bare = by_id("no-capabilities");
        assert_eq!(bare.reasoning, None);
        assert_eq!(bare.supports_images, None);
        assert_eq!(bare.supports_tool_call, None);
    }

    #[test]
    fn catalog_cache_roundtrip_keeps_slots_separate_and_ignores_corruption() {
        let dir = temp_dir("cache");
        let mut cache = OfficialCatalogCache::empty();
        assert_eq!(cache.version, OFFICIAL_MODELS_CACHE_VERSION);
        assert_eq!(OFFICIAL_MODELS_CACHE_VERSION, 4);
        cache.cn.fetched_at = 111;
        cache.cn.models.push(OfficialModel {
            id: "cn-m1".into(),
            name: Some("国内模型".into()),
            credits: Some(2.0),
            max_input_tokens: Some(100),
            max_output_tokens: Some(10),
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            supports_images: Some(true),
            supports_tool_call: Some(true),
            reasoning: Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: Some(false),
            }),
            context_window: Some(OfficialContextWindow {
                default_length: Some(300000),
                supported_lengths: vec![300000, 1000000],
            }),
            client_listed: false,
        });
        save_catalog_cache(&dir, &cache);
        let mut with_ai = load_catalog_cache(&dir);
        assert_eq!(with_ai.cn.fetched_at, 111);
        assert_eq!(with_ai.cn.models.len(), 1);
        assert_eq!(with_ai.cn.models[0].reasoning, cache.cn.models[0].reasoning);
        assert_eq!(with_ai.cn.models[0].context_window, cache.cn.models[0].context_window);
        assert_eq!(with_ai.cn.models[0].credits, Some(2.0));
        assert!(with_ai.ai.models.is_empty());
        with_ai.ai.fetched_at = 222;
        with_ai.ai.models.push(OfficialModel {
            id: "ai-m1".into(),
            name: None,
            credits: None,
            max_input_tokens: Some(200),
            max_output_tokens: Some(20),
            supports_reasoning: None,
            only_reasoning: None,
            supports_images: None,
            supports_tool_call: None,
            reasoning: None,
            context_window: None,
            client_listed: false,
        });
        save_catalog_cache(&dir, &with_ai);
        let loaded = load_catalog_cache(&dir);
        assert_eq!(loaded.cn.fetched_at, 111);
        assert_eq!(loaded.cn.models[0].id, "cn-m1");
        assert_eq!(loaded.ai.fetched_at, 222);
        assert_eq!(loaded.ai.models[0].id, "ai-m1");
        assert_eq!(loaded.version, 4);
        // 旧 v3 缓存（按 id 字母序、缺常用模型置前）整份丢弃，触发重新拉取。
        std::fs::write(
            cache_file_path(&dir),
            r#"{"version":3,"cn":{"fetchedAt":1,"models":[{"id":"x","credits":0.11}]}}"#,
        )
        .unwrap();
        let old_version = load_catalog_cache(&dir);
        assert!(old_version.cn.models.is_empty());
        assert_eq!(old_version.version, OFFICIAL_MODELS_CACHE_VERSION);

        std::fs::write(cache_file_path(&dir), "{broken").unwrap();
        let corrupt = load_catalog_cache(&dir);
        assert!(corrupt.cn.models.is_empty() && corrupt.ai.models.is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
        let missing = temp_dir("missing");
        let none = load_catalog_cache(&missing.join("nope"));
        assert!(none.cn.models.is_empty());
        std::fs::remove_dir_all(&missing).unwrap();
    }

    #[test]
    fn catalog_fetch_timeout_is_tightened_to_at_most_6s() {
        assert!(CATALOG_FETCH_TIMEOUT <= Duration::from_secs(6));
        assert!(CATALOG_FETCH_TIMEOUT >= Duration::from_secs(3));
    }

    #[tokio::test]
    async fn fetch_official_models_with_requests_urls_concurrently_and_keeps_priority() {
        struct Gate {
            barrier: std::sync::Arc<tokio::sync::Barrier>,
        }
        async fn handler(
            axum::extract::State(st): axum::extract::State<std::sync::Arc<Gate>>,
            uri: axum::http::Uri,
        ) -> axum::response::Response {
            // 两个 URL 的请求必须同时在途才能过闸；串行实现会各自等到超时后失败。
            if tokio::time::timeout(Duration::from_millis(800), st.barrier.wait())
                .await
                .is_err()
            {
                return axum::response::Response::builder()
                    .status(500)
                    .body(axum::body::Body::from("{}"))
                    .unwrap();
            }
            // 后一个 URL 先返回、主 URL 晚返回：结果仍须按 URL 优先级取主 URL。
            let primary = uri.path() == "/slow-primary";
            if primary {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let id = if primary {
                "from-primary"
            } else {
                "from-fallback"
            };
            let body = json!({"code": 0, "data": {"models": [{"id": id}]}}).to_string();
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap()
        }

        let gate = std::sync::Arc::new(Gate {
            barrier: std::sync::Arc::new(tokio::sync::Barrier::new(2)),
        });
        let app = axum::Router::new()
            .route("/slow-primary", axum::routing::get(handler))
            .route("/fallback", axum::routing::get(handler))
            .with_state(gate);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let urls = [
            format!("{base}/slow-primary"),
            format!("{base}/fallback"),
        ];
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let account = json!({
            "uid": "u1",
            "access_token": "tok",
            "variant": "cn",
            "domain": "www.workbuddy.cn"
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let started = std::time::Instant::now();
        let models = fetch_official_models_with(&client, &account, WbVariant::Cn, &refs, None)
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "from-primary");
        assert!(
            elapsed < Duration::from_millis(500),
            "多 URL 未并发拉取: {elapsed:?}"
        );
        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
    #[tokio::test]
    async fn fetch_official_models_with_returns_early_when_primary_fast_and_fallback_hangs() {
        async fn fast_primary() -> axum::response::Response {
            let body = json!({"code": 0, "data": {"models": [{"id": "from-primary"}]}}).to_string();
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap()
        }
        async fn slow_fallback() -> axum::response::Response {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("{}"))
                .unwrap()
        }
        let app = axum::Router::new()
            .route("/primary", axum::routing::get(fast_primary))
            .route("/fallback", axum::routing::get(slow_fallback));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        let base = format!("http://127.0.0.1:{port}");
        let urls = [format!("{base}/primary"), format!("{base}/fallback")];
        let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
        let account = json!({
            "uid": "u1",
            "access_token": "tok",
            "variant": "cn",
            "domain": "www.workbuddy.cn"
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let started = std::time::Instant::now();
        let models = fetch_official_models_with(&client, &account, WbVariant::Cn, &refs, None)
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "from-primary");
        assert!(
            elapsed < Duration::from_millis(600),
            "主 URL 快速成功时不应等待慢兜底 URL: {elapsed:?}"
        );
        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

}
