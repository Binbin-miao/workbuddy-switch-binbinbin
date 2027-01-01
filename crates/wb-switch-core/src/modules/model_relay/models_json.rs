//! WorkBuddy 自定义模型文件（`%USERPROFILE%\.workbuddy\models.json`）的本机条目读写。
//!
//! 写入类操作（新增/更新、改设置、删除）一律先备份、保留其它条目与未知字段、按原文件形状写回；
//! overview 不返回任何 apiKey 值（只返回形态枚举）。`add_relay_model` 只允许覆盖/写入指向本机回环的条目；
//! 管理模块的「改设置 / 删除」可显式作用于任一条目，但只改白名单字段（名称、上限、能力与思考档位），
//! 且删除外部条目必须带 `allow_external=true`。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::official_models::{OfficialModel, OfficialReasoning};

pub const DEFAULT_MAX_INPUT_TOKENS: u64 = 128_000;
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8_192;
/// 上下文/输出上限允许写入的最大值（远大于当前任一官方模型，同时防止误填天文数字）。
pub const MAX_TOKEN_LIMIT: u64 = 100_000_000;

const CONFLICT_EXTERNAL_ERR: &str = "同名模型条目已存在且不指向本机接口，未做任何修改";
const UNKNOWN_SHAPE_ERR: &str = "models.json 结构无法识别，未做任何修改";
const INVALID_JSON_ERR: &str = "models.json 不是有效 JSON，未做任何修改";
const NOT_FOUND_ERR: &str = "未找到该模型条目（可能已被外部修改），请刷新后重试";
const EXTERNAL_REFUSE_ERR: &str = "该条目指向外部网关，已拒绝删除";
const CHANGED_URL_ERR: &str = "条目地址已变化，未删除，请刷新后重试";
const CHANGED_URL_UPDATE_ERR: &str = "条目地址已变化，未修改，请刷新后重试";
const INVALID_LIMIT_ERR: &str = "上下文或输出上限不合法（需为 0 或不超过 100000000 的整数）";
const INVALID_EFFORT_ERR: &str = "思考档位不合法（最多 16 个、每个不超过 32 个字符且不含控制字符）";

const OBJECT_ARRAY_KEYS: [&str; 3] = ["models", "customModels", "items"];

pub fn models_json_path() -> PathBuf {
    crate::modules::config::wb_data_root().join("models.json")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileShape {
    Array,
    ObjectArray,
    ObjectMap,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct RelayModelDraft {
    pub id: String,
    pub name: Option<String>,
    pub include_api_key: bool,
    /// 覆盖官方/默认上下文上限（None = 按官方上限，缺失时回落默认值）。
    pub max_input_tokens: Option<u64>,
    /// 覆盖官方/默认输出上限（None = 按官方上限，缺失时回落默认值）。
    pub max_output_tokens: Option<u64>,
}

/// 管理模块「编辑条目」可改的字段白名单（不传 = 不改；上限传 0 = 移除该键）。
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntrySettingsPatch {
    pub id: String,
    #[serde(default)]
    pub expected_url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub supports_tool_call: Option<bool>,
    #[serde(default)]
    pub supports_images: Option<bool>,
    #[serde(default)]
    pub supports_reasoning: Option<bool>,
    #[serde(default)]
    pub only_reasoning: Option<bool>,
    #[serde(default)]
    pub reasoning: Option<EntryReasoningPatch>,
}

#[derive(Clone, Debug, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EntryReasoningPatch {
    #[serde(default)]
    pub supported_efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub can_disable_thinking: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct UpdateOutcome {
    pub backup_path: Option<PathBuf>,
    pub id: String,
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct AddOutcome {
    pub backup_path: Option<PathBuf>,
    pub id: String,
    pub url: String,
    pub api_key_format: &'static str,
    pub action: &'static str,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub supports_reasoning: bool,
    pub only_reasoning: bool,
    pub supports_images: bool,
    pub supports_tool_call: bool,
    pub reasoning_efforts: Vec<String>,
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RemoveOutcome {
    pub backup_path: Option<PathBuf>,
    pub id: String,
    pub url: String,
}

/// 单条模型摘要（不含 apiKey 值）。`entries` 只返回回环条目；`all_entries` 返回全部带 id 的条目。
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsFileEntry {
    pub id: String,
    pub name: Option<String>,
    pub url: String,
    pub managed: bool,
    pub loopback: bool,
    pub api_key_format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only_reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_call: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<OfficialReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_custom_protocol: Option<bool>,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsFileOverview {
    pub path: String,
    pub exists: bool,
    pub shape: String,
    pub error: Option<String>,
    pub total_entries: usize,
    /// 回环条目（指向本机 127.0.0.1/localhost/[::1]），兼容既有页面分组。
    pub entries: Vec<ModelsFileEntry>,
    /// 全部带 id 的条目（含外部网关与不自带 url 的自定义条目），供 models.json 管理模块展示。
    pub all_entries: Vec<ModelsFileEntry>,
    /// 未被 `entries` 收录的条目数（外部网关条目 + 缺 id/非对象的条目）。
    pub external_count: usize,
    pub relay_port: u16,
}

impl ModelsFileOverview {
    fn empty(path: String, exists: bool, shape: &str, relay_port: u16) -> Self {
        Self {
            path,
            exists,
            shape: shape.to_string(),
            error: None,
            total_entries: 0,
            entries: Vec::new(),
            all_entries: Vec::new(),
            external_count: 0,
            relay_port,
        }
    }

    fn invalid(path: String, error: String, relay_port: u16) -> Self {
        let mut overview = Self::empty(path, true, "invalid", relay_port);
        overview.error = Some(error);
        overview
    }
}

struct ParsedUrl<'a> {
    host: &'a str,
    port: Option<u16>,
    path: &'a str,
}

fn parse_http_url(url: &str) -> Option<ParsedUrl<'_>> {
    let trimmed = url.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    match scheme_raw.to_ascii_lowercase().as_str() {
        "http" | "https" => {}
        _ => return None,
    }
    let authority_end = rest.find(|c| matches!(c, '/' | '?' | '#')).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if authority.starts_with('[') {
        // IPv6 字面量不可能是 127.0.0.1 / localhost。
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port_raw)) => {
            if port_raw.is_empty()
                || port_raw.len() > 5
                || !port_raw.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let port = port_raw.parse::<u16>().ok()?;
            (host, Some(port))
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    let after_authority = &rest[authority_end..];
    let path_end = after_authority
        .find(|c| matches!(c, '?' | '#'))
        .unwrap_or(after_authority.len());
    let path = &after_authority[..path_end];
    Some(ParsedUrl { host, port, path })
}

/// URL 是否指向本机回环：scheme ∈ {http, https}，host 精确等于 `127.0.0.1` 或 `localhost`（大小写不敏感）。
/// 不用前缀匹配；`userinfo@` 出现即不是本机。
pub(crate) fn is_loopback_url(url: &str) -> bool {
    let Some(parts) = parse_http_url(url) else {
        return false;
    };
    parts.host.eq_ignore_ascii_case("127.0.0.1") || parts.host.eq_ignore_ascii_case("localhost")
}

/// 回环主机判断（供 token_stats 剔除重复计数用）：scheme ∈ {http, https}，
/// 主机精确为 `127.0.0.1` / `localhost` / `[::1]`，端口与路径不限；`userinfo@` 或前后缀伪装均不算。
fn is_loopback_authority(url: &str) -> bool {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(|c| matches!(c, '/' | '?' | '#')).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let valid_port = |port: &str| {
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
    };
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, tail)) = stripped.split_once(']') else {
            return false;
        };
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return false;
            };
            if !valid_port(port) {
                return false;
            }
        }
        host
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if !valid_port(port) {
                    return false;
                }
                host
            }
            None => authority,
        }
    };
    host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
}

fn entry_is_loopback(entry: &Value) -> bool {
    entry
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(is_loopback_authority)
}

fn collect_loopback_entry_ids(items: &[Value], ids: &mut HashSet<String>) {
    for item in items {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if let Some(id) = id {
            if entry_is_loopback(item) {
                ids.insert(id.to_string());
            }
        }
    }
}

/// 只读：从 `models.json` 文本解析「指向本机回环」的自定义模型 id 集合。
/// 兼容裸数组 / 对象内数组（`models|customModels|items`）/ 对象映射；
/// 坏 JSON 或未知结构返回空集（统计绝不因读失败而中断）。
pub(crate) fn loopback_model_ids_from_text(text: &str) -> HashSet<String> {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return HashSet::new();
    };
    let mut ids = HashSet::new();
    match &root {
        Value::Array(items) => collect_loopback_entry_ids(items, &mut ids),
        Value::Object(map) => {
            if let Some(items) = object_array_key(&root)
                .and_then(|key| map.get(key))
                .and_then(Value::as_array)
            {
                collect_loopback_entry_ids(items, &mut ids);
            } else if detect_shape(&root) == FileShape::ObjectMap {
                for (key, entry) in map {
                    let id = key.trim();
                    if !id.is_empty() && entry_is_loopback(entry) {
                        ids.insert(id.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    ids
}

/// 只读：从 `models.json` 文件读取回环模型 id 集合；文件缺失 / 不可读 / 非 UTF-8 返回空集。
pub(crate) fn loopback_model_ids(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .map(|text| loopback_model_ids_from_text(&text))
        .unwrap_or_default()
}

/// 是否由当前接口转换实例管理：本机回环 + 端口等于 relay_port + 路径以 `/v1` 开头。
pub(crate) fn is_managed_relay_url(url: &str, relay_port: u16) -> bool {
    let Some(parts) = parse_http_url(url) else {
        return false;
    };
    let loopback =
        parts.host.eq_ignore_ascii_case("127.0.0.1") || parts.host.eq_ignore_ascii_case("localhost");
    loopback && parts.port == Some(relay_port) && parts.path.starts_with("/v1")
}

pub(crate) fn relay_entry_matches(entry: &Value, id: &str) -> bool {
    entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|entry_id| entry_id == id.trim())
}

/// apiKey 字段形态：`encrypted`（`$wbEncrypted` 信封）/ `plaintext`（非空字符串）/ `missing`。
pub(crate) fn entry_api_key_format(entry: &Value) -> &'static str {
    match entry.get("apiKey") {
        Some(Value::String(s)) if !s.trim().is_empty() => "plaintext",
        Some(Value::Object(map)) if map.contains_key("$wbEncrypted") => "encrypted",
        _ => "missing",
    }
}

/// 形状检测：根数组 / 对象内数组（`models|customModels|items`）/ 对象映射 / 未知。
pub fn detect_shape(root: &Value) -> FileShape {
    match root {
        Value::Array(_) => FileShape::Array,
        Value::Object(map) => {
            for key in OBJECT_ARRAY_KEYS {
                if map.get(key).is_some_and(Value::is_array) {
                    return FileShape::ObjectArray;
                }
            }
            if map.is_empty() {
                return FileShape::ObjectMap;
            }
            let all_objects = map.values().all(Value::is_object);
            let has_model_fields = map.values().any(|value| {
                value.get("url").is_some_and(Value::is_string)
                    || value.get("id").is_some_and(Value::is_string)
            });
            if all_objects && has_model_fields {
                FileShape::ObjectMap
            } else {
                FileShape::Unknown
            }
        }
        _ => FileShape::Unknown,
    }
}

/// 按实测文件字段构建接口转换条目；`include_api_key=false` 时整键省略 `apiKey`。
pub fn build_relay_entry(
    draft: &RelayModelDraft,
    relay_port: u16,
    relay_token: &str,
    meta: Option<&OfficialModel>,
) -> Value {
    let id = draft.id.trim().to_string();
    let name = draft
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());
    // 上下文/输出上限优先级：调用方显式选择 > 官方目录 > 默认值。
    let max_input_tokens = draft
        .max_input_tokens
        .filter(|n| *n > 0)
        .or_else(|| meta.and_then(|m| m.max_input_tokens).filter(|n| *n > 0))
        .unwrap_or(DEFAULT_MAX_INPUT_TOKENS);
    let max_output_tokens = draft
        .max_output_tokens
        .filter(|n| *n > 0)
        .or_else(|| meta.and_then(|m| m.max_output_tokens).filter(|n| *n > 0))
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    // 能力与思考档位按官方目录如实写入（WorkBuddy「编辑模型」据此显示勾选项）：
    // 无官方元数据（手写 id）时保持保守默认：工具开、图片关、思考关。
    let supports_reasoning = meta
        .map(|m| m.supports_reasoning.unwrap_or(false) || m.reasoning.is_some())
        .unwrap_or(false);
    let only_reasoning = supports_reasoning && meta.and_then(|m| m.only_reasoning).unwrap_or(false);
    let supports_images = meta.and_then(|m| m.supports_images).unwrap_or(false);
    let supports_tool_call = meta.and_then(|m| m.supports_tool_call).unwrap_or(true);
    let mut entry = serde_json::json!({
        "id": id,
        "name": name,
        "vendor": "Custom",
        "url": format!("http://127.0.0.1:{relay_port}/v1/chat/completions"),
        "supportsToolCall": supports_tool_call,
        "supportsImages": supports_images,
        "supportsReasoning": supports_reasoning,
        "useCustomProtocol": true,
        "maxInputTokens": max_input_tokens,
        "maxOutputTokens": max_output_tokens,
    });
    if only_reasoning {
        entry["onlyReasoning"] = Value::Bool(true);
    }
    if supports_reasoning {
        if let Some(r) = meta.and_then(|m| m.reasoning.as_ref()) {
            let mut reasoning = serde_json::Map::new();
            let default_effort = r
                .default_effort
                .clone()
                .or_else(|| (r.supported_efforts.len() == 1).then(|| r.supported_efforts[0].clone()));
            if let Some(effort) = default_effort {
                reasoning.insert("defaultEffort".to_string(), Value::String(effort));
            }
            if !r.supported_efforts.is_empty() {
                reasoning.insert(
                    "supportedEfforts".to_string(),
                    serde_json::json!(r.supported_efforts),
                );
            }
            // 与 WorkBuddy 自身写回格式一致：只有「不允许关闭思考」才显式写 false。
            if r.can_disable_thinking == Some(false) {
                reasoning.insert("canDisableThinking".to_string(), Value::Bool(false));
            }
            if !reasoning.is_empty() {
                entry["reasoning"] = Value::Object(reasoning);
            }
        }
    }
    if draft.include_api_key {
        entry["apiKey"] = Value::String(relay_token.to_string());
    }
    entry
}

/// 写前备份原文件字节；同毫秒冲突追加 `-01..-99`，`create_new` 抢占。
pub fn backup_models_file(backup_dir: &Path, original_bytes: &[u8]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(backup_dir).map_err(|e| e.to_string())?;
    let stamp = chrono::Local::now()
        .format("%Y%m%d-%H%M%S-%3f")
        .to_string();
    for attempt in 0..100u32 {
        let name = if attempt == 0 {
            format!("models.json.bak-{stamp}")
        } else {
            format!("models.json.bak-{stamp}-{attempt:02}")
        };
        let candidate = backup_dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(e) = file.write_all(original_bytes).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(e.to_string());
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("备份文件名冲突过多".to_string())
}

fn read_json_file(path: &Path) -> Result<Option<(Value, Vec<u8>)>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            if path.is_dir() {
                return Err(
                    "写入 models.json 失败（文件可能被 WorkBuddy 占用，请关闭 WorkBuddy 后重试）：目标路径是目录"
                        .to_string(),
                );
            }
            return Err(format!("读取 models.json 失败：{e}"));
        }
    };
    let text = String::from_utf8(bytes.clone()).map_err(|_| INVALID_JSON_ERR.to_string())?;
    let root: Value =
        serde_json::from_str(&text).map_err(|_| INVALID_JSON_ERR.to_string())?;
    Ok(Some((root, bytes)))
}

fn object_array_key(root: &Value) -> Option<&'static str> {
    let map = root.as_object()?;
    OBJECT_ARRAY_KEYS
        .into_iter()
        .find(|key| map.get(*key).is_some_and(Value::is_array))
}

fn map_object_array<'a>(root: &'a mut Value) -> Option<&'a mut Vec<Value>> {
    let key = object_array_key(root)?;
    root.as_object_mut()?.get_mut(key)?.as_array_mut()
}

fn write_models_root(path: &Path, root: &Value) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(root).map_err(|e| {
        format!(
            "写入 models.json 失败（文件可能被 WorkBuddy 占用，请关闭 WorkBuddy 后重试）：{e}"
        )
    })?;
    text.push('\n');
    crate::modules::config::atomic_write(path, &text).map_err(|e| {
        format!(
            "写入 models.json 失败（文件可能被 WorkBuddy 占用，请关闭 WorkBuddy 后重试）：{e}"
        )
    })
}

fn backup_before_write(
    backup_dir: &Path,
    original_bytes: Option<&[u8]>,
) -> Result<Option<PathBuf>, String> {
    match original_bytes {
        Some(bytes) => backup_models_file(backup_dir, bytes)
            .map(Some)
            .map_err(|e| format!("备份 models.json 失败，未做任何修改：{e}")),
        None => Ok(None),
    }
}

fn validate_removable_with(
    entry: &Value,
    expected_url: &str,
    allow_external: bool,
) -> Result<String, String> {
    if !allow_external {
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            return Err(EXTERNAL_REFUSE_ERR.to_string());
        };
        if !is_loopback_url(url) {
            return Err(EXTERNAL_REFUSE_ERR.to_string());
        }
        if url != expected_url {
            return Err(CHANGED_URL_ERR.to_string());
        }
        return Ok(url.to_string());
    }
    // 显式允许删除外部条目：仍要求 expected_url 与文件当前值一致，防并发修改误删。
    match entry.get("url").and_then(Value::as_str) {
        Some(url) if url == expected_url => Ok(url.to_string()),
        Some(_) => Err(CHANGED_URL_ERR.to_string()),
        None if expected_url.is_empty() => Ok(String::new()),
        None => Err(CHANGED_URL_ERR.to_string()),
    }
}

/// 新增/更新指向本机接口的条目；同 id 的本机旧条目视为更新，外部同 id 条目拒绝覆盖。
pub fn add_relay_model(
    path: &Path,
    backup_dir: &Path,
    draft: &RelayModelDraft,
    relay_port: u16,
    relay_token: &str,
    meta: Option<&OfficialModel>,
) -> Result<AddOutcome, String> {
    let id = draft.id.trim().to_string();
    if id.is_empty() {
        return Err("模型名不能为空".to_string());
    }
    if id.chars().count() > 128 || id.chars().any(char::is_control) {
        return Err("模型名不合法".to_string());
    }
    if [draft.max_input_tokens, draft.max_output_tokens]
        .into_iter()
        .flatten()
        .any(|n| n > MAX_TOKEN_LIMIT)
    {
        return Err(INVALID_LIMIT_ERR.to_string());
    }

    let (mut root, original_bytes) = match read_json_file(path)? {
        Some((root, bytes)) => (root, Some(bytes)),
        None => (Value::Array(Vec::new()), None),
    };
    let shape = detect_shape(&root);
    if shape == FileShape::Unknown {
        return Err(UNKNOWN_SHAPE_ERR.to_string());
    }

    // 更新同 id 的本机旧条目时，未显式指定上限则沿用条目里已有的上限
    // （保留用户之前在管理模块里手动选过的上下文长度，不被官方默认值覆盖）。
    let mut effective_draft = draft.clone();
    let existing_entry = match shape {
        FileShape::Array => root
            .as_array()
            .and_then(|array| array.iter().find(|item| relay_entry_matches(item, &id))),
        FileShape::ObjectArray => object_array_key(&root)
            .and_then(|key| root.as_object().and_then(|map| map.get(key)))
            .and_then(Value::as_array)
            .and_then(|array| array.iter().find(|item| relay_entry_matches(item, &id))),
        FileShape::ObjectMap => root.as_object().and_then(|map| map.get(&id)),
        FileShape::Unknown => None,
    };
    if let Some(existing) = existing_entry {
        if existing
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(is_loopback_url)
        {
            if effective_draft.max_input_tokens.is_none() {
                effective_draft.max_input_tokens = existing
                    .get("maxInputTokens")
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0);
            }
            if effective_draft.max_output_tokens.is_none() {
                effective_draft.max_output_tokens = existing
                    .get("maxOutputTokens")
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0);
            }
        }
    }
    let entry = build_relay_entry(&effective_draft, relay_port, relay_token, meta);
    let url = entry
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let max_input_tokens = entry
        .get("maxInputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_INPUT_TOKENS);
    let max_output_tokens = entry
        .get("maxOutputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);

    let action: &'static str = match shape {
        FileShape::Array => {
            let array = root.as_array_mut().expect("array shape");
            if let Some(index) = array.iter().position(|item| relay_entry_matches(item, &id)) {
                let existing_url = array[index].get("url").and_then(Value::as_str);
                if !existing_url.is_some_and(is_loopback_url) {
                    return Err(CONFLICT_EXTERNAL_ERR.to_string());
                }
                array[index] = entry.clone();
                "updated"
            } else {
                array.push(entry.clone());
                "inserted"
            }
        }
        FileShape::ObjectArray => {
            let array = map_object_array(&mut root).expect("object-array shape");
            if let Some(index) = array.iter().position(|item| relay_entry_matches(item, &id)) {
                let existing_url = array[index].get("url").and_then(Value::as_str);
                if !existing_url.is_some_and(is_loopback_url) {
                    return Err(CONFLICT_EXTERNAL_ERR.to_string());
                }
                array[index] = entry.clone();
                "updated"
            } else {
                array.push(entry.clone());
                "inserted"
            }
        }
        FileShape::ObjectMap => {
            let map = root.as_object_mut().expect("object-map shape");
            if let Some(existing) = map.get(&id) {
                let existing_url = existing.get("url").and_then(Value::as_str);
                if !existing_url.is_some_and(is_loopback_url) {
                    return Err(CONFLICT_EXTERNAL_ERR.to_string());
                }
                map.insert(id.clone(), entry.clone());
                "updated"
            } else {
                map.insert(id.clone(), entry.clone());
                "inserted"
            }
        }
        FileShape::Unknown => return Err(UNKNOWN_SHAPE_ERR.to_string()),
    };

    if original_bytes.is_none() {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "写入 models.json 失败（文件可能被 WorkBuddy 占用或目录无权限，请关闭 WorkBuddy 后重试）：{e}"
                )
            })?;
        }
    }
    let backup_path = backup_before_write(backup_dir, original_bytes.as_deref())?;
    write_models_root(path, &root)?;
    Ok(AddOutcome {
        backup_path,
        id,
        url,
        api_key_format: if draft.include_api_key {
            "plaintext"
        } else {
            "omitted"
        },
        action,
        max_input_tokens,
        max_output_tokens,
        supports_reasoning: entry
            .get("supportsReasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        only_reasoning: entry
            .get("onlyReasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_images: entry
            .get("supportsImages")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_tool_call: entry
            .get("supportsToolCall")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        reasoning_efforts: entry
            .pointer("/reasoning/supportedEfforts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        default_effort: entry
            .pointer("/reasoning/defaultEffort")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// 移除本机条目：三重安全闸（url 是字符串 && 本机回环 && 等于 expected_url）。
pub fn remove_relay_model(
    path: &Path,
    backup_dir: &Path,
    id: &str,
    expected_url: &str,
) -> Result<RemoveOutcome, String> {
    remove_entry_inner(path, backup_dir, id, expected_url, false)
}

/// 管理模块删除入口：`allow_external=true` 时允许删除指向外部网关的条目
/// （仍要求 expected_url 与文件当前值一致，写前备份，不碰其它条目）。
pub fn remove_models_file_entry(
    path: &Path,
    backup_dir: &Path,
    id: &str,
    expected_url: &str,
    allow_external: bool,
) -> Result<RemoveOutcome, String> {
    remove_entry_inner(path, backup_dir, id, expected_url, allow_external)
}

fn remove_entry_inner(
    path: &Path,
    backup_dir: &Path,
    id: &str,
    expected_url: &str,
    allow_external: bool,
) -> Result<RemoveOutcome, String> {
    let id = id.trim();
    let (mut root, raw_bytes) = match read_json_file(path) {
        Ok(Some((root, bytes))) => (root, bytes),
        Ok(None) => return Err("未找到 models.json".to_string()),
        Err(e) => return Err(e),
    };
    let shape = detect_shape(&root);
    if shape == FileShape::Unknown {
        return Err(UNKNOWN_SHAPE_ERR.to_string());
    }

    enum RemoveTarget {
        ArrayIndex(usize),
        ObjectArrayIndex(usize),
        MapKey(String),
    }
    let (target, url) = match shape {
        FileShape::Array => {
            let array = root.as_array().expect("array shape");
            let Some(index) = array.iter().position(|item| relay_entry_matches(item, id)) else {
                return Err(NOT_FOUND_ERR.to_string());
            };
            let url = validate_removable_with(&array[index], expected_url, allow_external)?;
            (RemoveTarget::ArrayIndex(index), url)
        }
        FileShape::ObjectArray => {
            let key = object_array_key(&root).expect("object-array key");
            let array = root
                .as_object()
                .and_then(|map| map.get(key))
                .and_then(Value::as_array)
                .expect("object-array shape");
            let Some(index) = array.iter().position(|item| relay_entry_matches(item, id)) else {
                return Err(NOT_FOUND_ERR.to_string());
            };
            let url = validate_removable_with(&array[index], expected_url, allow_external)?;
            (RemoveTarget::ObjectArrayIndex(index), url)
        }
        FileShape::ObjectMap => {
            let map = root.as_object().expect("object-map shape");
            let Some(entry) = map.get(id) else {
                return Err(NOT_FOUND_ERR.to_string());
            };
            let url = validate_removable_with(entry, expected_url, allow_external)?;
            (RemoveTarget::MapKey(id.to_string()), url)
        }
        FileShape::Unknown => return Err(UNKNOWN_SHAPE_ERR.to_string()),
    };

    let backup_path = Some(
        backup_models_file(backup_dir, &raw_bytes)
            .map_err(|e| format!("备份 models.json 失败，未做任何修改：{e}"))?,
    );
    match target {
        RemoveTarget::ArrayIndex(index) => {
            root.as_array_mut().expect("array shape").remove(index);
        }
        RemoveTarget::ObjectArrayIndex(index) => {
            map_object_array(&mut root).expect("object-array shape").remove(index);
        }
        RemoveTarget::MapKey(key) => {
            root.as_object_mut().expect("object-map shape").remove(&key);
        }
    }
    write_models_root(path, &root)?;
    Ok(RemoveOutcome {
        backup_path,
        id: id.to_string(),
        url,
    })
}

enum EntryTarget {
    ArrayIndex(usize),
    ObjectArrayIndex(usize),
    MapKey(String),
}

fn locate_entry_target(root: &Value, shape: FileShape, id: &str) -> Result<EntryTarget, String> {
    match shape {
        FileShape::Array => {
            let array = root
                .as_array()
                .ok_or_else(|| UNKNOWN_SHAPE_ERR.to_string())?;
            let index = array
                .iter()
                .position(|item| relay_entry_matches(item, id))
                .ok_or_else(|| NOT_FOUND_ERR.to_string())?;
            Ok(EntryTarget::ArrayIndex(index))
        }
        FileShape::ObjectArray => {
            let key = object_array_key(root).ok_or_else(|| UNKNOWN_SHAPE_ERR.to_string())?;
            let array = root
                .as_object()
                .and_then(|map| map.get(key))
                .and_then(Value::as_array)
                .ok_or_else(|| UNKNOWN_SHAPE_ERR.to_string())?;
            let index = array
                .iter()
                .position(|item| relay_entry_matches(item, id))
                .ok_or_else(|| NOT_FOUND_ERR.to_string())?;
            Ok(EntryTarget::ObjectArrayIndex(index))
        }
        FileShape::ObjectMap => {
            let map = root
                .as_object()
                .ok_or_else(|| UNKNOWN_SHAPE_ERR.to_string())?;
            if !map.contains_key(id) {
                return Err(NOT_FOUND_ERR.to_string());
            }
            Ok(EntryTarget::MapKey(id.to_string()))
        }
        FileShape::Unknown => Err(UNKNOWN_SHAPE_ERR.to_string()),
    }
}

fn entry_target_ref<'a>(
    root: &'a Value,
    shape: FileShape,
    target: &EntryTarget,
) -> Option<&'a Value> {
    match (shape, target) {
        (FileShape::Array, EntryTarget::ArrayIndex(index)) => root.as_array()?.get(*index),
        (FileShape::ObjectArray, EntryTarget::ObjectArrayIndex(index)) => object_array_key(root)
            .and_then(|key| root.as_object()?.get(key))
            .and_then(Value::as_array)?
            .get(*index),
        (FileShape::ObjectMap, EntryTarget::MapKey(key)) => root.as_object()?.get(key),
        _ => None,
    }
}

fn entry_target_mut<'a>(
    root: &'a mut Value,
    shape: FileShape,
    target: &EntryTarget,
) -> Option<&'a mut Value> {
    match (shape, target) {
        (FileShape::Array, EntryTarget::ArrayIndex(index)) => root.as_array_mut()?.get_mut(*index),
        (FileShape::ObjectArray, EntryTarget::ObjectArrayIndex(index)) => {
            let key = object_array_key(root)?;
            root.as_object_mut()?
                .get_mut(key)?
                .as_array_mut()?
                .get_mut(*index)
        }
        (FileShape::ObjectMap, EntryTarget::MapKey(key)) => {
            root.as_object_mut()?.get_mut(key)
        }
        _ => None,
    }
}

fn apply_limit_patch(
    obj: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<u64>,
) -> Result<(), String> {
    match value {
        None => {}
        Some(0) => {
            obj.remove(key);
        }
        Some(n) if n <= MAX_TOKEN_LIMIT => {
            obj.insert(key.to_string(), Value::Number(n.into()));
        }
        Some(_) => return Err(INVALID_LIMIT_ERR.to_string()),
    }
    Ok(())
}

fn normalize_efforts(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let text = item.trim();
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > 32 || text.chars().any(char::is_control) {
            return Err(INVALID_EFFORT_ERR.to_string());
        }
        if !out.iter().any(|existing| existing == text) {
            out.push(text.to_string());
        }
    }
    if out.len() > 16 {
        return Err(INVALID_EFFORT_ERR.to_string());
    }
    Ok(out)
}

/// 管理模块「编辑条目」：仅改白名单字段（名称、上下文/输出上限、能力开关与思考档位），
/// apiKey/url/其它未知字段原样保留；写前备份，改后按原形状写回。
pub fn update_models_file_entry(
    path: &Path,
    backup_dir: &Path,
    patch: &EntrySettingsPatch,
) -> Result<UpdateOutcome, String> {
    let id = patch.id.trim().to_string();
    if id.is_empty() {
        return Err("模型名不能为空".to_string());
    }
    let (mut root, raw_bytes) = match read_json_file(path)? {
        Some((root, bytes)) => (root, bytes),
        None => return Err("未找到 models.json".to_string()),
    };
    let shape = detect_shape(&root);
    if shape == FileShape::Unknown {
        return Err(UNKNOWN_SHAPE_ERR.to_string());
    }
    let target = locate_entry_target(&root, shape, &id)?;
    let (existing_url, is_object) = {
        let existing =
            entry_target_ref(&root, shape, &target).ok_or_else(|| NOT_FOUND_ERR.to_string())?;
        (
            existing
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            existing.is_object(),
        )
    };
    if existing_url != patch.expected_url {
        return Err(CHANGED_URL_UPDATE_ERR.to_string());
    }
    if !is_object {
        return Err("该条目不是对象，无法编辑".to_string());
    }

    let entry = entry_target_mut(&mut root, shape, &target)
        .ok_or_else(|| NOT_FOUND_ERR.to_string())?;
    let obj = entry
        .as_object_mut()
        .ok_or_else(|| "该条目不是对象，无法编辑".to_string())?;
    if let Some(raw_name) = &patch.name {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            obj.remove("name");
        } else {
            if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
                return Err("显示名称不合法".to_string());
            }
            obj.insert("name".to_string(), Value::String(trimmed.to_string()));
        }
    }
    apply_limit_patch(obj, "maxInputTokens", patch.max_input_tokens)?;
    apply_limit_patch(obj, "maxOutputTokens", patch.max_output_tokens)?;
    if let Some(b) = patch.supports_tool_call {
        obj.insert("supportsToolCall".to_string(), Value::Bool(b));
    }
    if let Some(b) = patch.supports_images {
        obj.insert("supportsImages".to_string(), Value::Bool(b));
    }
    if let Some(b) = patch.supports_reasoning {
        obj.insert("supportsReasoning".to_string(), Value::Bool(b));
    }
    let final_supports_reasoning = patch
        .supports_reasoning
        .or_else(|| obj.get("supportsReasoning").and_then(Value::as_bool))
        .unwrap_or(false);
    if !final_supports_reasoning {
        // 关闭思考时同步移除仅思考与档位块，避免客户端看到互相矛盾的配置。
        obj.remove("onlyReasoning");
        obj.remove("reasoning");
    } else {
        if let Some(b) = patch.only_reasoning {
            if b {
                obj.insert("onlyReasoning".to_string(), Value::Bool(true));
            } else {
                obj.remove("onlyReasoning");
            }
        }
        if let Some(r) = &patch.reasoning {
            let efforts = normalize_efforts(&r.supported_efforts)?;
            let default_effort = r
                .default_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(d) = default_effort {
                if d.chars().count() > 32 || d.chars().any(char::is_control) {
                    return Err(INVALID_EFFORT_ERR.to_string());
                }
                if !efforts.iter().any(|e| e == d) {
                    return Err("默认思考档位必须属于支持的思考档位".to_string());
                }
            }
            let mut block = serde_json::Map::new();
            if let Some(d) = default_effort {
                block.insert("defaultEffort".to_string(), Value::String(d.to_string()));
            }
            if !efforts.is_empty() {
                block.insert("supportedEfforts".to_string(), serde_json::json!(efforts));
            }
            if r.can_disable_thinking == Some(false) {
                block.insert("canDisableThinking".to_string(), Value::Bool(false));
            }
            if block.is_empty() {
                obj.remove("reasoning");
            } else {
                obj.insert("reasoning".to_string(), Value::Object(block));
            }
        }
    }

    let backup_path = Some(
        backup_models_file(backup_dir, &raw_bytes)
            .map_err(|e| format!("备份 models.json 失败，未做任何修改：{e}"))?,
    );
    write_models_root(path, &root)?;
    Ok(UpdateOutcome {
        backup_path,
        id,
        url: existing_url,
    })
}

fn entry_limit(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    let n = value
        .as_u64()
        .or_else(|| value.as_f64().filter(|f| f.is_finite() && *f > 0.0 && f.fract() == 0.0).map(|f| f as u64))?;
    (n > 0).then_some(n)
}

fn parse_entry_reasoning(value: Option<&Value>) -> Option<OfficialReasoning> {
    let obj = value?.as_object()?;
    let mut supported: Vec<String> = Vec::new();
    if let Some(items) = obj.get("supportedEfforts").and_then(Value::as_array) {
        for item in items {
            let Some(level) = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !supported.iter().any(|existing| existing == level) {
                supported.push(level.to_string());
            }
        }
    }
    let default_effort = obj
        .get("defaultEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let fixed_effort = obj
        .get("effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if supported.is_empty() {
        if let Some(level) = fixed_effort.as_deref() {
            supported.push(level.to_string());
        }
    }
    let default_effort = default_effort
        .or(fixed_effort)
        .or_else(|| (supported.len() == 1).then(|| supported[0].clone()));
    let can_disable_thinking = obj.get("canDisableThinking").and_then(Value::as_bool);
    if supported.is_empty() && default_effort.is_none() && can_disable_thinking.is_none() {
        return None;
    }
    Some(OfficialReasoning {
        supported_efforts: supported,
        default_effort,
        can_disable_thinking,
    })
}

fn classify_entry(entry: &Value, id: &str, relay_port: u16) -> Option<ModelsFileEntry> {
    let obj = entry.as_object()?;
    let url = obj.get("url").and_then(Value::as_str).unwrap_or("");
    let managed = is_managed_relay_url(url, relay_port);
    let loopback = is_loopback_url(url);
    Some(ModelsFileEntry {
        id: id.to_string(),
        name: obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        url: url.to_string(),
        managed,
        loopback,
        api_key_format: entry_api_key_format(entry).to_string(),
        vendor: obj
            .get("vendor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        max_input_tokens: entry_limit(obj.get("maxInputTokens")),
        max_output_tokens: entry_limit(obj.get("maxOutputTokens")),
        supports_reasoning: obj.get("supportsReasoning").and_then(Value::as_bool),
        only_reasoning: obj.get("onlyReasoning").and_then(Value::as_bool),
        supports_images: obj.get("supportsImages").and_then(Value::as_bool),
        supports_tool_call: obj.get("supportsToolCall").and_then(Value::as_bool),
        reasoning: parse_entry_reasoning(obj.get("reasoning")),
        use_custom_protocol: obj.get("useCustomProtocol").and_then(Value::as_bool),
    })
}

fn collect_array_entries(array: &[Value], relay_port: u16, entries: &mut Vec<ModelsFileEntry>) {
    for item in array {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(id) = id else {
            continue;
        };
        if let Some(entry) = classify_entry(item, id, relay_port) {
            entries.push(entry);
        }
    }
}

/// 只读总览：无效 JSON / 未知结构不报 Err（UI 用状态条与 Alert 展示并禁用写入）。
pub fn inspect_models_file(path: &Path, relay_port: u16) -> Result<ModelsFileOverview, String> {
    let path_str = path.to_string_lossy().to_string();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ModelsFileOverview::empty(
                path_str, false, "missing", relay_port,
            ));
        }
        Err(e) => return Err(format!("读取 models.json 失败：{e}")),
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Ok(ModelsFileOverview::invalid(
                path_str,
                "第 1 行第 1 列：文件不是有效的 UTF-8 文本".to_string(),
                relay_port,
            ));
        }
    };
    let root: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(e) => {
            return Ok(ModelsFileOverview::invalid(
                path_str,
                format!("第 {} 行第 {} 列：{}", e.line(), e.column(), e),
                relay_port,
            ));
        }
    };

    let shape = detect_shape(&root);
    let mut all_entries = Vec::new();
    let total_entries = match shape {
        FileShape::Array => {
            let array = root.as_array().map(Vec::as_slice).unwrap_or(&[]);
            collect_array_entries(array, relay_port, &mut all_entries);
            array.len()
        }
        FileShape::ObjectArray => {
            let array = object_array_key(&root)
                .and_then(|key| root.as_object().and_then(|map| map.get(key)))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            collect_array_entries(array, relay_port, &mut all_entries);
            array.len()
        }
        FileShape::ObjectMap => {
            let map = root.as_object().expect("object-map shape");
            for (key, item) in map {
                let id = key.trim();
                if id.is_empty() {
                    continue;
                }
                if let Some(entry) = classify_entry(item, id, relay_port) {
                    all_entries.push(entry);
                }
            }
            map.len()
        }
        FileShape::Unknown => 0,
    };
    let entries: Vec<ModelsFileEntry> = all_entries
        .iter()
        .filter(|entry| entry.loopback)
        .cloned()
        .collect();
    let external_count = total_entries.saturating_sub(entries.len());
    let shape_str = match shape {
        FileShape::Array => "array",
        FileShape::ObjectArray => "object-array",
        FileShape::ObjectMap => "object-map",
        FileShape::Unknown => "unknown",
    };
    Ok(ModelsFileOverview {
        path: path_str,
        exists: true,
        shape: shape_str.to_string(),
        error: None,
        total_entries,
        entries,
        all_entries,
        external_count,
        relay_port,
    })
}

#[cfg(test)]
mod tests {
    use super::super::official_models::OfficialReasoning;
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-relay-models-json-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn draft(id: &str, name: Option<&str>, include_api_key: bool) -> RelayModelDraft {
        RelayModelDraft {
            id: id.to_string(),
            name: name.map(str::to_string),
            include_api_key,
            max_input_tokens: None,
            max_output_tokens: None,
        }
    }

    fn external_entry(id: &str, key: &str) -> Value {
        json!({
            "id": id,
            "name": id,
            "vendor": "Custom",
            "url": format!("https://ext.example.com/{id}/v1/chat/completions"),
            "apiKey": {"$wbEncrypted": 1, "envelope": key},
            "supportsToolCall": true,
            "x-custom": {"a": [1, 2]}
        })
    }

    #[test]
    fn loopback_and_managed_url_matching() {
        assert!(is_loopback_url("http://127.0.0.1:17891/v1/chat/completions"));
        assert!(is_loopback_url("http://localhost:80/x"));
        assert!(is_loopback_url("https://127.0.0.1/v1"));
        assert!(is_loopback_url("http://LOCALHOST:9999/v1"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.com/v1"));
        assert!(!is_loopback_url("https://example.com/v1"));
        assert!(!is_loopback_url("http://user@127.0.0.1/v1"));
        assert!(!is_loopback_url("ftp://127.0.0.1/v1"));
        assert!(!is_loopback_url(""));
        assert!(!is_loopback_url("not a url"));
        assert!(!is_loopback_url("http://127.0.0.1:notaport/v1"));
        assert!(is_managed_relay_url(
            "http://127.0.0.1:17891/v1/chat/completions",
            17891
        ));
        assert!(is_managed_relay_url("http://localhost:17891/v1", 17891));
        assert!(!is_managed_relay_url(
            "http://127.0.0.1:17892/v1/chat/completions",
            17891
        ));
        assert!(!is_managed_relay_url("http://127.0.0.1:17891/v2/x", 17891));
        assert!(!is_managed_relay_url("http://127.0.0.1:17891/other", 17891));
        assert!(!is_managed_relay_url("https://ext.example.com/v1", 17891));
    }

    #[test]
    fn loopback_model_ids_only_collects_local_entries_in_all_shapes() {
        let array = json!([
            {"id": "relay-a", "url": "http://127.0.0.1:17891/v1/chat/completions"},
            {"id": "relay-b", "url": "http://localhost:9999/v1"},
            {"id": "relay-v6", "url": "http://[::1]:17891/v1/chat/completions"},
            {"id": "relay-nopath", "url": "https://127.0.0.1"},
            {"id": "ext-1", "url": "https://ext.example.com/v1/chat/completions"},
            {"id": "ext-2", "url": "http://127.0.0.1.evil.com/v1"},
            {"id": "ext-3", "url": "http://user@127.0.0.1:17891/v1"},
            {"id": "ext-4"},
            {"name": "no-id", "url": "http://127.0.0.1:17891/v1"}
        ]);
        let ids = loopback_model_ids_from_text(&array.to_string());
        let mut list: Vec<_> = ids.into_iter().collect();
        list.sort();
        assert_eq!(list, ["relay-a", "relay-b", "relay-nopath", "relay-v6"]);

        let object_array = json!({
            "theme": "dark",
            "models": [
                {"id": "relay-oa", "url": "http://127.0.0.1:18000/v1/chat/completions"},
                {"id": "ext-oa", "url": "https://api.example.com/v1/chat/completions"}
            ]
        });
        let ids = loopback_model_ids_from_text(&object_array.to_string());
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["relay-oa"]);

        let object_map = json!({
            "relay-map": {"id": "relay-map", "url": "http://localhost:17891/v1"},
            "ext-map": {"id": "ext-map", "url": "https://api.example.com/v1"}
        });
        let ids = loopback_model_ids_from_text(&object_map.to_string());
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["relay-map"]);

        // 空数组 / 坏 JSON / 未知形状 → 空集，不报错。
        assert!(loopback_model_ids_from_text("[]").is_empty());
        assert!(loopback_model_ids_from_text("{not-json").is_empty());
        assert!(loopback_model_ids_from_text(r#"{"a":1}"#).is_empty());
        assert!(loopback_model_ids_from_text("\"str\"").is_empty());

        assert!(is_loopback_authority("http://[::1]/v1"));
        assert!(!is_loopback_authority("http://[::2]:80/v1"));
        assert!(!is_loopback_authority("http://[::1/v1"));
        assert!(!is_loopback_authority("http://127.0.0.1:notaport/v1"));
    }

    #[test]
    fn loopback_model_ids_returns_empty_for_missing_or_corrupt_path() {
        let dir = temp_dir("loopback-ids");
        let missing = dir.join("missing.json");
        assert!(loopback_model_ids(&missing).is_empty());

        let corrupt = dir.join("corrupt.json");
        std::fs::write(&corrupt, "{not-json").unwrap();
        assert!(loopback_model_ids(&corrupt).is_empty());

        let non_utf8 = dir.join("non-utf8.json");
        std::fs::write(&non_utf8, [0xff, 0xfe, 0x00]).unwrap();
        assert!(loopback_model_ids(&non_utf8).is_empty());

        let valid = dir.join("models.json");
        std::fs::write(
            &valid,
            json!([
                {"id": "m-local", "url": "http://127.0.0.1:17891/v1/chat/completions"},
                {"id": "m-ext", "url": "https://ext.example.com/v1"}
            ])
            .to_string(),
        )
        .unwrap();
        let ids = loopback_model_ids(&valid);
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["m-local"]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detect_shape_and_api_key_format() {
        assert_eq!(detect_shape(&json!([])), FileShape::Array);
        assert_eq!(
            detect_shape(&json!({"models": [], "theme": "dark"})),
            FileShape::ObjectArray
        );
        assert_eq!(
            detect_shape(&json!({"customModels": []})),
            FileShape::ObjectArray
        );
        assert_eq!(detect_shape(&json!({"items": []})), FileShape::ObjectArray);
        assert_eq!(detect_shape(&json!({})), FileShape::ObjectMap);
        assert_eq!(
            detect_shape(&json!({"m1": {"url": "https://x"}, "m2": {"id": "m2"}})),
            FileShape::ObjectMap
        );
        assert_eq!(detect_shape(&json!({"a": 1})), FileShape::Unknown);
        assert_eq!(
            detect_shape(&json!({"a": {"x": 1}, "b": 2})),
            FileShape::Unknown
        );
        assert_eq!(detect_shape(&json!("str")), FileShape::Unknown);

        assert_eq!(entry_api_key_format(&json!({"apiKey": {"$wbEncrypted": 1, "envelope": "x"}})), "encrypted");
        assert_eq!(entry_api_key_format(&json!({"apiKey": "plain"})), "plaintext");
        assert_eq!(entry_api_key_format(&json!({})), "missing");
        assert_eq!(entry_api_key_format(&json!({"apiKey": ""})), "missing");
        assert_eq!(entry_api_key_format(&json!({"apiKey": 123})), "missing");
    }

    #[test]
    fn build_relay_entry_respects_meta_and_api_key_switch() {
        let meta = OfficialModel {
            id: "x".into(),
            name: None,
            credits: None,
            max_input_tokens: Some(200_000),
            max_output_tokens: Some(16_000),
            supports_reasoning: None,
            only_reasoning: None,
            supports_images: None,
            supports_tool_call: None,
            reasoning: None,
            context_window: None,
        
            client_listed: false,
        };
        let with_meta = build_relay_entry(&draft("x", None, true), 17891, "SENTINEL-KEY", Some(&meta));
        assert_eq!(with_meta["id"], "x");
        assert_eq!(with_meta["name"], "x");
        assert_eq!(with_meta["vendor"], "Custom");
        assert_eq!(
            with_meta["url"],
            "http://127.0.0.1:17891/v1/chat/completions"
        );
        assert_eq!(with_meta["supportsToolCall"], true);
        assert_eq!(with_meta["supportsImages"], false);
        assert_eq!(with_meta["supportsReasoning"], false);
        assert!(with_meta.get("onlyReasoning").is_none());
        assert!(with_meta.get("reasoning").is_none());
        assert_eq!(with_meta["useCustomProtocol"], true);
        assert_eq!(with_meta["maxInputTokens"], 200_000);
        assert_eq!(with_meta["maxOutputTokens"], 16_000);
        assert_eq!(with_meta["apiKey"], "SENTINEL-KEY");

        let no_meta = build_relay_entry(&draft("x", Some("展示名"), false), 17891, "SENTINEL-KEY", None);
        assert_eq!(no_meta["name"], "展示名");
        assert_eq!(no_meta["maxInputTokens"], 128_000);
        assert_eq!(no_meta["maxOutputTokens"], 8_192);
        assert!(no_meta.get("apiKey").is_none());
    }

    #[test]
    fn build_relay_entry_writes_official_capabilities_and_reasoning() {
        let sg = OfficialModel {
            id: "deepseek-v4.1-flash-sg".into(),
            name: Some("DeepSeek-V4.1-Flash".into()),
            credits: Some(0.11),
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(128_000),
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            supports_images: Some(true),
            supports_tool_call: Some(true),
            reasoning: Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: None,
            }),
            context_window: None,
        
            client_listed: false,
        };
        let entry = build_relay_entry(&draft("deepseek-v4.1-flash-sg", Some("DeepSeek-V4.1-Flash"), true), 17891, "SENTINEL-KEY", Some(&sg));
        assert_eq!(entry["supportsToolCall"], true);
        assert_eq!(entry["supportsImages"], true);
        assert_eq!(entry["supportsReasoning"], true);
        assert_eq!(entry["onlyReasoning"], true);
        assert_eq!(
            entry["reasoning"],
            json!({"defaultEffort": "high", "supportedEfforts": ["low", "high", "max"]})
        );
        assert_eq!(entry["maxInputTokens"], 1_000_000);
        assert_eq!(entry["maxOutputTokens"], 128_000);
        // 官方未给 canDisableThinking 时不写该键（WorkBuddy 默认允许关闭思考）。

        // 官方明确 canDisableThinking=false → 显式写 false；onlyReasoning=false / supportsImages=false / supportsToolCall=false 照写。
        let locked = OfficialModel {
            supports_reasoning: Some(true),
            only_reasoning: Some(false),
            supports_images: Some(false),
            supports_tool_call: Some(false),
            reasoning: Some(OfficialReasoning {
                supported_efforts: vec!["low".into()],
                default_effort: Some("low".into()),
                can_disable_thinking: Some(false),
            }),
            ..sg.clone()
        };
        let entry = build_relay_entry(&draft("m", None, false), 17891, "SENTINEL-KEY", Some(&locked));
        assert_eq!(entry["supportsToolCall"], false);
        assert_eq!(entry["supportsImages"], false);
        assert_eq!(entry["supportsReasoning"], true);
        assert!(entry.get("onlyReasoning").is_none());
        assert_eq!(
            entry["reasoning"],
            json!({"defaultEffort": "low", "supportedEfforts": ["low"], "canDisableThinking": false})
        );

        // 官方 supportsReasoning=true 但没给 reasoning 块：只写 supportsReasoning，不凭空造档位。
        let bare = OfficialModel {
            id: "default-1.1".into(),
            name: None,
            credits: None,
            max_input_tokens: Some(200_000),
            max_output_tokens: None,
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            supports_images: Some(true),
            supports_tool_call: Some(true),
            reasoning: None,
            context_window: None,
        
            client_listed: false,
        };
        let entry = build_relay_entry(&draft("default-1.1", None, false), 17891, "SENTINEL-KEY", Some(&bare));
        assert_eq!(entry["supportsReasoning"], true);
        assert_eq!(entry["onlyReasoning"], true);
        assert!(entry.get("reasoning").is_none());
        assert_eq!(entry["maxOutputTokens"], 8_192);

        // 无官方元数据：保守默认（工具开、图片关、思考关、无 reasoning）。
        let entry = build_relay_entry(&draft("unknown", None, false), 17891, "SENTINEL-KEY", None);
        assert_eq!(entry["supportsToolCall"], true);
        assert_eq!(entry["supportsImages"], false);
        assert_eq!(entry["supportsReasoning"], false);
        assert!(entry.get("onlyReasoning").is_none());
        assert!(entry.get("reasoning").is_none());
    }

    #[test]
    fn bare_array_add_preserves_external_entries_and_backs_up() {
        let dir = temp_dir("bare-array");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let ext1 = external_entry("ext-1", "SENTINEL-KEY-123");
        let ext2 = external_entry("ext-2", "SENTINEL-KEY-456");
        let original = serde_json::to_string_pretty(&json!([ext1.clone(), ext2.clone()])).unwrap() + "\n";
        std::fs::write(&path, &original).unwrap();

        let outcome = add_relay_model(
            &path,
            &backup_dir,
            &draft("fast-model", None, true),
            17891,
            "relay-token-sentinel",
            None,
        )
        .unwrap();
        assert_eq!(outcome.action, "inserted");
        assert_eq!(outcome.api_key_format, "plaintext");
        assert_eq!(outcome.id, "fast-model");
        assert_eq!(outcome.url, "http://127.0.0.1:17891/v1/chat/completions");
        let backup = outcome.backup_path.clone().expect("backup path");
        assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());

        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let arr = saved.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0], ext1);
        assert_eq!(arr[1], ext2);
        assert_eq!(arr[2]["id"], "fast-model");
        assert_eq!(arr[2]["apiKey"], "relay-token-sentinel");
        assert_eq!(arr[2]["url"], "http://127.0.0.1:17891/v1/chat/completions");

        let overview = inspect_models_file(&path, 17891).unwrap();
        assert_eq!(overview.shape, "array");
        assert_eq!(overview.total_entries, 3);
        assert_eq!(overview.external_count, 2);
        assert_eq!(overview.entries.len(), 1);
        assert!(overview.entries[0].managed);
        assert_eq!(overview.entries[0].api_key_format, "plaintext");
        let overview_json = serde_json::to_string(&overview).unwrap();
        assert!(!overview_json.contains("SENTINEL-KEY-123"));
        assert!(!overview_json.contains("SENTINEL-KEY-456"));
        assert!(!overview_json.contains("relay-token-sentinel"));

        // 幂等：同 id 同端口再 add 仍 1 条。
        let again = add_relay_model(
            &path,
            &backup_dir,
            &draft("fast-model", None, false),
            17891,
            "relay-token-sentinel",
            None,
        )
        .unwrap();
        assert_eq!(again.action, "updated");
        let saved2: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved2.as_array().unwrap().len(), 3);
        assert!(saved2.as_array().unwrap()[2].get("apiKey").is_none());

        // 同 id 本机旧条目但端口不同 → 更新而非重复。
        let updated = add_relay_model(
            &path,
            &backup_dir,
            &draft("fast-model", None, true),
            18000,
            "tok2",
            None,
        )
        .unwrap();
        assert_eq!(updated.action, "updated");
        let saved3: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved3.as_array().unwrap().len(), 3);
        assert_eq!(saved3.as_array().unwrap()[2]["url"], "http://127.0.0.1:18000/v1/chat/completions");
        assert_eq!(saved3.as_array().unwrap()[0], ext1);
        assert_eq!(saved3.as_array().unwrap()[1], ext2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn add_refuses_same_id_external_and_keeps_file_untouched() {
        let dir = temp_dir("conflict");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let original = serde_json::to_string_pretty(&json!([external_entry("fast-model", "SECRET")])).unwrap();
        std::fs::write(&path, &original).unwrap();
        let err = add_relay_model(
            &path,
            &backup_dir,
            &draft("fast-model", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap_err();
        assert!(err.contains("同名模型条目已存在且不指向本机接口"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!backup_dir.exists());

        let missing_dir = temp_dir("missing-file");
        let missing_path = missing_dir.join("models.json");
        let overview = inspect_models_file(&missing_path, 17891).unwrap();
        assert!(!overview.exists);
        assert_eq!(overview.shape, "missing");
        let created = add_relay_model(
            &missing_path,
            &backup_dir,
            &draft("fast-model", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap();
        assert_eq!(created.action, "inserted");
        assert!(created.backup_path.is_none());
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&missing_path).unwrap()).unwrap();
        assert_eq!(saved.as_array().unwrap().len(), 1);
        assert_eq!(saved.as_array().unwrap()[0]["id"], "fast-model");

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&missing_dir).unwrap();
    }

    #[test]
    fn add_creates_missing_parent_directories_and_reports_create_failure() {
        let dir = temp_dir("nested-parent");
        let backup_dir = dir.join("backups");
        let nested_path = dir.join("a").join("b").join("models.json");
        assert!(!nested_path.parent().unwrap().exists());

        let outcome = add_relay_model(
            &nested_path,
            &backup_dir,
            &draft("fresh-model", None, true),
            17891,
            "SENTINEL-TOKEN",
            None,
        )
        .unwrap();
        assert_eq!(outcome.action, "inserted");
        assert!(outcome.backup_path.is_none());
        assert!(nested_path.parent().unwrap().is_dir());
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&nested_path).unwrap()).unwrap();
        let arr = saved.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "fresh-model");
        assert_eq!(arr[0]["url"], "http://127.0.0.1:17891/v1/chat/completions");

        // 父路径被同名普通文件占用 → 建目录失败，返回中文错误且不产生备份。
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let blocked_path = blocker.join("models.json");
        let err = add_relay_model(
            &blocked_path,
            &backup_dir,
            &draft("fresh-model", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap_err();
        assert!(err.contains("写入 models.json 失败"), "{err}");
        assert!(err.contains("WorkBuddy"), "{err}");
        assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "not a dir");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_enforces_safety_gates_and_preserves_others() {
        let dir = temp_dir("remove");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let relay_url = "http://127.0.0.1:17891/v1/chat/completions";
        let ext = external_entry("ext", "SECRET");
        let managed = json!({"id": "m1", "name": "m1", "url": relay_url, "x-keep": {"k": [1]}});
        let other_local = json!({"id": "m2", "url": "http://127.0.0.1:9999/v1/x"});
        let original = serde_json::to_string_pretty(&json!([ext.clone(), managed.clone(), other_local.clone()])).unwrap();
        std::fs::write(&path, &original).unwrap();

        let err = remove_relay_model(&path, &backup_dir, "m1", "http://127.0.0.1:17891/v2/other").unwrap_err();
        assert_eq!(err, "条目地址已变化，未删除，请刷新后重试");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let err = remove_relay_model(&path, &backup_dir, "ext", "https://ext.example.com/ext/v1/chat/completions").unwrap_err();
        assert_eq!(err, "该条目指向外部网关，已拒绝删除");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let err = remove_relay_model(&path, &backup_dir, "nope", relay_url).unwrap_err();
        assert_eq!(err, "未找到该模型条目（可能已被外部修改），请刷新后重试");

        let outcome = remove_relay_model(&path, &backup_dir, "m1", relay_url).unwrap();
        assert_eq!(outcome.id, "m1");
        assert_eq!(outcome.url, relay_url);
        let backup = outcome.backup_path.expect("backup");
        assert_eq!(std::fs::read(&backup).unwrap(), original.as_bytes());

        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let arr = saved.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0], ext);
        assert_eq!(arr[1], other_local);

        // 其它本机端口条目可被移除，但必须 expected_url 精确匹配。
        let outcome2 = remove_relay_model(&path, &backup_dir, "m2", "http://127.0.0.1:9999/v1/x").unwrap();
        assert_eq!(outcome2.id, "m2");
        let saved2: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved2.as_array().unwrap(), &vec![ext]);

        let err = remove_relay_model(&dir.join("missing.json"), &backup_dir, "m1", relay_url).unwrap_err();
        assert_eq!(err, "未找到 models.json");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn object_shapes_preserve_top_level_keys_and_validation_errors() {
        let dir = temp_dir("shapes");
        let backup_dir = dir.join("backups");

        // object-array
        let oa_path = dir.join("oa.json");
        let oa = json!({"theme": "dark", "models": [external_entry("ext", "SECRET")]});
        std::fs::write(&oa_path, serde_json::to_string_pretty(&oa).unwrap()).unwrap();
        let outcome = add_relay_model(
            &oa_path,
            &backup_dir,
            &draft("m1", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap();
        assert_eq!(outcome.action, "inserted");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&oa_path).unwrap()).unwrap();
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["models"].as_array().unwrap().len(), 2);
        let overview = inspect_models_file(&oa_path, 17891).unwrap();
        assert_eq!(overview.shape, "object-array");
        assert_eq!(overview.external_count, 1);
        assert_eq!(overview.entries.len(), 1);
        assert!(overview.entries[0].managed);
        remove_relay_model(
            &oa_path,
            &backup_dir,
            "m1",
            "http://127.0.0.1:17891/v1/chat/completions",
        )
        .unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&oa_path).unwrap()).unwrap();
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["models"].as_array().unwrap().len(), 1);

        // object-map
        let om_path = dir.join("om.json");
        let om = json!({
            "ext": external_entry("ext", "SECRET"),
            "m2": {"id": "m2", "url": "http://127.0.0.1:1/x"}
        });
        std::fs::write(&om_path, serde_json::to_string_pretty(&om).unwrap()).unwrap();
        let outcome = add_relay_model(
            &om_path,
            &backup_dir,
            &draft("m1", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap();
        assert_eq!(outcome.action, "inserted");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&om_path).unwrap()).unwrap();
        assert_eq!(saved.as_object().unwrap().len(), 3);
        assert_eq!(saved["ext"], om["ext"]);
        assert_eq!(saved["m2"], om["m2"]);
        assert_eq!(saved["m1"]["url"], "http://127.0.0.1:17891/v1/chat/completions");
        remove_relay_model(&om_path, &backup_dir, "m2", "http://127.0.0.1:1/x").unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&om_path).unwrap()).unwrap();
        assert!(saved.get("m2").is_none());
        assert!(saved.get("m1").is_some());
        assert_eq!(saved["ext"], om["ext"]);

        // unknown
        let unknown_path = dir.join("unknown.json");
        std::fs::write(&unknown_path, r#"{"a":1}"#).unwrap();
        let err = add_relay_model(
            &unknown_path,
            &backup_dir,
            &draft("m1", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap_err();
        assert_eq!(err, "models.json 结构无法识别，未做任何修改");
        assert_eq!(std::fs::read_to_string(&unknown_path).unwrap(), r#"{"a":1}"#);
        let overview = inspect_models_file(&unknown_path, 17891).unwrap();
        assert_eq!(overview.shape, "unknown");

        // invalid
        let invalid_path = dir.join("invalid.json");
        std::fs::write(&invalid_path, "[").unwrap();
        let err = add_relay_model(
            &invalid_path,
            &backup_dir,
            &draft("m1", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap_err();
        assert_eq!(err, "models.json 不是有效 JSON，未做任何修改");
        assert_eq!(std::fs::read_to_string(&invalid_path).unwrap(), "[");
        let overview = inspect_models_file(&invalid_path, 17891).unwrap();
        assert_eq!(overview.shape, "invalid");
        assert!(overview.error.unwrap().contains("第 1 行"));

        // 非法模型名
        let missing_path = dir.join("fresh.json");
        assert_eq!(
            add_relay_model(&missing_path, &backup_dir, &draft("  ", None, true), 17891, "tok", None).unwrap_err(),
            "模型名不能为空"
        );
        assert_eq!(
            add_relay_model(&missing_path, &backup_dir, &draft("bad\nname", None, true), 17891, "tok", None).unwrap_err(),
            "模型名不合法"
        );
        assert_eq!(
            add_relay_model(
                &missing_path,
                &backup_dir,
                &draft(&"a".repeat(129), None, true),
                17891,
                "tok",
                None
            )
            .unwrap_err(),
            "模型名不合法"
        );

        // 写入失败（目标路径是目录）→ 文案含「写入 models.json 失败」且原目录完好
        let dir_target = dir.join("as-dir");
        std::fs::create_dir_all(&dir_target).unwrap();
        let err = add_relay_model(
            &dir_target,
            &backup_dir,
            &draft("m1", None, true),
            17891,
            "tok",
            None,
        )
        .unwrap_err();
        assert!(err.contains("写入 models.json 失败"), "{err}");
        assert!(dir_target.is_dir());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overview_does_not_leak_api_key_and_formats_are_reported() {
        let dir = temp_dir("overview");
        let path = dir.join("models.json");
        let relay_url = "http://127.0.0.1:17891/v1/chat/completions";
        let data = json!([
            {"id": "m-enc", "url": relay_url, "apiKey": {"$wbEncrypted": 1, "envelope": "SENTINEL-KEY-ENC"}},
            {"id": "m-plain", "url": relay_url, "apiKey": "SENTINEL-KEY-PLAIN"},
            {"id": "m-none", "url": relay_url},
            {"id": "m-num", "url": relay_url, "apiKey": 42},
            {"id": "m-other-local", "name": "本机", "url": "http://127.0.0.1:19999/custom", "apiKey": "SENTINEL-KEY-LOCAL"},
            {"id": "m-ext", "url": "https://ext.example.com/v1", "apiKey": "SENTINEL-KEY-EXT"},
            {"name": "no-id", "url": relay_url},
            {"id": "m-nourl", "apiKey": "SENTINEL-KEY-NOURL"}
        ]);
        std::fs::write(&path, serde_json::to_string_pretty(&data).unwrap()).unwrap();
        let overview = inspect_models_file(&path, 17891).unwrap();
        assert_eq!(overview.shape, "array");
        assert_eq!(overview.total_entries, 8);
        assert_eq!(overview.external_count, 3);
        assert_eq!(overview.entries.len(), 5);
        let by_id = |id: &str| overview.entries.iter().find(|e| e.id == id).unwrap();
        assert_eq!(by_id("m-enc").api_key_format, "encrypted");
        assert_eq!(by_id("m-plain").api_key_format, "plaintext");
        assert_eq!(by_id("m-none").api_key_format, "missing");
        assert_eq!(by_id("m-num").api_key_format, "missing");
        assert!(by_id("m-plain").managed);
        assert!(by_id("m-plain").loopback);
        assert!(!by_id("m-other-local").managed);
        assert!(by_id("m-other-local").loopback);
        assert_eq!(by_id("m-other-local").name.as_deref(), Some("本机"));
        let text = serde_json::to_string(&overview).unwrap();
        assert!(!text.contains("SENTINEL-KEY"), "{text}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn add_then_rewrite_with_official_meta_upgrades_loopback_entry_in_place() {
        let dir = temp_dir("meta-upgrade");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let meta = OfficialModel {
            id: "deepseek-v4.1-flash-sg".into(),
            name: Some("DeepSeek-V4.1-Flash".into()),
            credits: Some(0.11),
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(128_000),
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            supports_images: Some(true),
            supports_tool_call: Some(true),
            reasoning: Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: None,
            }),
            context_window: None,
        
            client_listed: false,
        };
        // 旧版（0.2.7）写出的条目：没有思考/图片/仅思考字段。
        let old = json!({
            "id": "deepseek-v4.1-flash-sg",
            "name": "DeepSeek-V4.1-Flash",
            "vendor": "Custom",
            "url": "http://127.0.0.1:17891/v1/chat/completions",
            "supportsToolCall": true,
            "supportsImages": false,
            "supportsReasoning": false,
            "useCustomProtocol": true,
            "maxInputTokens": 1000000,
            "maxOutputTokens": 128000
        });
        std::fs::write(&path, serde_json::to_string_pretty(&json!([old])).unwrap() + "\n").unwrap();

        let outcome = add_relay_model(
            &path,
            &backup_dir,
            &draft("deepseek-v4.1-flash-sg", Some("DeepSeek-V4.1-Flash"), false),
            17891,
            "tok",
            Some(&meta),
        )
        .unwrap();
        assert_eq!(outcome.action, "updated");
        assert!(outcome.supports_reasoning);
        assert!(outcome.only_reasoning);
        assert!(outcome.supports_images);
        assert!(outcome.supports_tool_call);
        assert_eq!(outcome.reasoning_efforts, vec!["low", "high", "max"]);
        assert_eq!(outcome.default_effort.as_deref(), Some("high"));
        assert!(outcome.backup_path.is_some());

        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let items = root.as_array().unwrap();
        assert_eq!(items.len(), 1, "同 id 回环条目应原位更新而不是追加");
        let entry = &items[0];
        assert_eq!(entry["supportsReasoning"], true);
        assert_eq!(entry["onlyReasoning"], true);
        assert_eq!(entry["supportsImages"], true);
        assert_eq!(
            entry["reasoning"],
            json!({"defaultEffort": "high", "supportedEfforts": ["low", "high", "max"]})
        );
        assert!(entry.get("apiKey").is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn empty_patch(id: &str, expected_url: &str) -> EntrySettingsPatch {
        EntrySettingsPatch {
            id: id.to_string(),
            expected_url: expected_url.to_string(),
            name: None,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_tool_call: None,
            supports_images: None,
            supports_reasoning: None,
            only_reasoning: None,
            reasoning: None,
        }
    }

    #[test]
    fn add_draft_limit_override_and_preserve_on_rewrite() {
        let dir = temp_dir("limit-override");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let meta = OfficialModel {
            id: "deepseek-v4.1-flash-sg".into(),
            name: Some("DeepSeek-V4.1-Flash".into()),
            credits: Some(0.11),
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(128_000),
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            supports_images: Some(true),
            supports_tool_call: Some(true),
            reasoning: Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: None,
            }),
            context_window: None,
        
            client_listed: false,
        };
        // 首次写入显式选择 300K 上下文：覆盖官方 1M，输出上限仍取官方 128K。
        let chosen = RelayModelDraft {
            max_input_tokens: Some(300_000),
            ..draft("deepseek-v4.1-flash-sg", None, true)
        };
        let outcome = add_relay_model(&path, &backup_dir, &chosen, 17891, "tok", Some(&meta)).unwrap();
        assert_eq!(outcome.action, "inserted");
        assert_eq!(outcome.max_input_tokens, 300_000);
        assert_eq!(outcome.max_output_tokens, 128_000);

        // 更新配置（不传上限）时沿用已有 300K，不被官方 1M 覆盖。
        let outcome = add_relay_model(
            &path,
            &backup_dir,
            &draft("deepseek-v4.1-flash-sg", None, true),
            17891,
            "tok",
            Some(&meta),
        )
        .unwrap();
        assert_eq!(outcome.action, "updated");
        assert_eq!(outcome.max_input_tokens, 300_000);
        assert_eq!(outcome.max_output_tokens, 128_000);

        // 显式改选 1M 时覆盖。
        let bigger = RelayModelDraft {
            max_input_tokens: Some(1_000_000),
            ..draft("deepseek-v4.1-flash-sg", None, true)
        };
        let outcome = add_relay_model(&path, &backup_dir, &bigger, 17891, "tok", Some(&meta)).unwrap();
        assert_eq!(outcome.max_input_tokens, 1_000_000);

        // 非法值（0 / 超上限）被忽略或拒绝：0 视为未指定 → 回落官方上限；超上限走 update 才拒绝，这里 clamp 到官方。
        let zero = RelayModelDraft {
            max_input_tokens: Some(0),
            ..draft("fresh", None, false)
        };
        let outcome = add_relay_model(&path, &backup_dir, &zero, 17891, "tok", None).unwrap();
        assert_eq!(outcome.max_input_tokens, DEFAULT_MAX_INPUT_TOKENS);
        // 超上限直接拒绝，不写文件。
        let before = std::fs::read_to_string(&path).unwrap();
        let too_big = RelayModelDraft {
            max_input_tokens: Some(MAX_TOKEN_LIMIT + 1),
            ..draft("too-big", None, false)
        };
        assert!(add_relay_model(&path, &backup_dir, &too_big, 17891, "tok", None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn update_entry_patches_whitelist_fields_and_preserves_secrets() {
        let dir = temp_dir("update-entry");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let ext = external_entry("ext-1", "SENTINEL-KEY-999");
        let original = serde_json::to_string_pretty(&json!([
            ext.clone(),
            {"id": "relay-1", "name": "旧名", "vendor": "Custom", "url": "http://127.0.0.1:17891/v1/chat/completions", "supportsToolCall": true, "supportsImages": false, "supportsReasoning": false, "maxInputTokens": 1000000, "maxOutputTokens": 128000, "x-extra": "keep"}
        ]))
        .unwrap()
            + "\n";
        std::fs::write(&path, &original).unwrap();

        // 外部条目改能力/上限/思考档位：apiKey、x-custom、url 原样保留。
        let patch = EntrySettingsPatch {
            name: Some("新名字".into()),
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(64_000),
            supports_tool_call: Some(false),
            supports_images: Some(true),
            supports_reasoning: Some(true),
            only_reasoning: Some(true),
            reasoning: Some(EntryReasoningPatch {
                supported_efforts: vec![" low ".into(), "high".into(), "high".into(), "".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: Some(false),
            }),
            ..empty_patch("ext-1", "https://ext.example.com/ext-1/v1/chat/completions")
        };
        let outcome = update_models_file_entry(&path, &backup_dir, &patch).unwrap();
        assert!(outcome.backup_path.is_some());
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let updated = &root.as_array().unwrap()[0];
        assert_eq!(updated["name"], "新名字");
        assert_eq!(updated["maxInputTokens"], 1_000_000);
        assert_eq!(updated["maxOutputTokens"], 64_000);
        assert_eq!(updated["supportsToolCall"], false);
        assert_eq!(updated["supportsImages"], true);
        assert_eq!(updated["supportsReasoning"], true);
        assert_eq!(updated["onlyReasoning"], true);
        assert_eq!(
            updated["reasoning"],
            json!({"defaultEffort": "high", "supportedEfforts": ["low", "high"], "canDisableThinking": false})
        );
        // 关键：外部条目的敏感字段与未知字段完全没动。
        assert_eq!(updated["apiKey"], ext["apiKey"]);
        assert_eq!(updated["x-custom"], ext["x-custom"]);
        assert_eq!(updated["url"], ext["url"]);
        // 另一条条目未被波及。
        assert_eq!(root.as_array().unwrap()[1]["name"], "旧名");

        // 回环条目：上限传 0 删除键；关思考清掉 onlyReasoning/reasoning；名称传空删除。
        let patch = EntrySettingsPatch {
            name: Some("  ".into()),
            max_input_tokens: Some(0),
            max_output_tokens: Some(8_192),
            supports_reasoning: Some(false),
            only_reasoning: Some(true),
            reasoning: Some(EntryReasoningPatch {
                supported_efforts: vec!["low".into()],
                default_effort: Some("low".into()),
                can_disable_thinking: None,
            }),
            ..empty_patch("relay-1", "http://127.0.0.1:17891/v1/chat/completions")
        };
        update_models_file_entry(&path, &backup_dir, &patch).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let relay = &root.as_array().unwrap()[1];
        assert!(relay.get("name").is_none());
        assert!(relay.get("maxInputTokens").is_none());
        assert_eq!(relay["maxOutputTokens"], 8_192);
        assert_eq!(relay["supportsReasoning"], false);
        assert!(relay.get("onlyReasoning").is_none());
        assert!(relay.get("reasoning").is_none());
        assert_eq!(relay["x-extra"], "keep");

        // 错误路径均不落盘：url 变化、默认档不在支持列表、上限超界、未找到。
        let before = std::fs::read_to_string(&path).unwrap();
        let err = update_models_file_entry(
            &path,
            &backup_dir,
            &empty_patch("ext-1", "https://other.example.com/v1"),
        )
        .unwrap_err();
        assert!(err.contains("地址已变化"), "{err}");
        let err = update_models_file_entry(
            &path,
            &backup_dir,
            &EntrySettingsPatch {
                supports_reasoning: Some(true),
                reasoning: Some(EntryReasoningPatch {
                    supported_efforts: vec!["low".into()],
                    default_effort: Some("max".into()),
                    can_disable_thinking: None,
                }),
                ..empty_patch("ext-1", "https://ext.example.com/ext-1/v1/chat/completions")
            },
        )
        .unwrap_err();
        assert!(err.contains("默认思考档位"), "{err}");
        let err = update_models_file_entry(
            &path,
            &backup_dir,
            &EntrySettingsPatch {
                max_input_tokens: Some(MAX_TOKEN_LIMIT + 1),
                ..empty_patch("ext-1", "https://ext.example.com/ext-1/v1/chat/completions")
            },
        )
        .unwrap_err();
        assert!(err.contains("不合法"), "{err}");
        assert!(update_models_file_entry(&path, &backup_dir, &empty_patch("no-such", "")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delete_external_requires_allow_external_and_backs_up() {
        let dir = temp_dir("delete-entry");
        let path = dir.join("models.json");
        let backup_dir = dir.join("backups");
        let original = serde_json::to_string_pretty(&json!([
            external_entry("ext-1", "SENTINEL-KEY-999"),
            {"id": "relay-1", "url": "http://127.0.0.1:17891/v1/chat/completions"},
            {"id": "no-url", "name": "缺地址"}
        ]))
        .unwrap()
            + "\n";
        std::fs::write(&path, &original).unwrap();

        // 旧入口与 allow_external=false 都拒绝删外部条目。
        let err = remove_relay_model(&path, &backup_dir, "ext-1", "https://ext.example.com/ext-1/v1/chat/completions").unwrap_err();
        assert!(err.contains("外部网关"), "{err}");
        let err = remove_models_file_entry(&path, &backup_dir, "ext-1", "https://ext.example.com/ext-1/v1/chat/completions", false).unwrap_err();
        assert!(err.contains("外部网关"), "{err}");
        // allow_external=true 但 expected_url 不一致 → 拒绝且不写。
        let err = remove_models_file_entry(&path, &backup_dir, "ext-1", "https://other.example.com/v1", true).unwrap_err();
        assert!(err.contains("地址已变化"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // 允许后删除外部条目：备份 + 其它条目与未知字段保留。
        let outcome = remove_models_file_entry(&path, &backup_dir, "ext-1", "https://ext.example.com/ext-1/v1/chat/completions", true).unwrap();
        assert!(outcome.backup_path.is_some());
        assert_eq!(outcome.url, "https://ext.example.com/ext-1/v1/chat/completions");
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ids: Vec<&str> = root.as_array().unwrap().iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, ["relay-1", "no-url"]);

        // 缺 url 的条目：必须 allow_external=true 且 expected_url=""。
        assert!(remove_relay_model(&path, &backup_dir, "no-url", "").is_err());
        remove_models_file_entry(&path, &backup_dir, "no-url", "", true).unwrap();
        // 回环条目仍可走严格模式删除。
        remove_relay_model(&path, &backup_dir, "relay-1", "http://127.0.0.1:17891/v1/chat/completions").unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root.as_array().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overview_all_entries_covers_external_and_exposes_settings_without_api_key() {
        let dir = temp_dir("all-entries");
        let path = dir.join("models.json");
        let doc = json!([
            {
                "id": "ext-1",
                "name": "外部",
                "vendor": "Custom",
                "url": "https://ext.example.com/v1/chat/completions",
                "apiKey": "SENTINEL-KEY-PLAIN",
                "maxInputTokens": 200000,
                "maxOutputTokens": 16000,
                "supportsReasoning": true,
                "onlyReasoning": false,
                "supportsImages": true,
                "supportsToolCall": true,
                "reasoning": {"supportedEfforts": ["low", "high"], "defaultEffort": "high", "canDisableThinking": false}
            },
            {
                "id": "relay-1",
                "url": "http://127.0.0.1:17891/v1/chat/completions",
                "apiKey": "SENTINEL-RELAY-TOKEN",
                "maxInputTokens": 300000,
                "supportsReasoning": true,
                "reasoning": {"effort": "medium"}
            },
            {"name": "没有 id 的条目"}
        ]);
        std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let overview = inspect_models_file(&path, 17891).unwrap();
        assert_eq!(overview.total_entries, 3);
        assert_eq!(overview.entries.len(), 1);
        assert_eq!(overview.entries[0].id, "relay-1");
        assert_eq!(overview.external_count, 2);
        assert_eq!(overview.all_entries.len(), 2);
        let ext = overview.all_entries.iter().find(|e| e.id == "ext-1").unwrap();
        assert!(!ext.managed && !ext.loopback);
        assert_eq!(ext.max_input_tokens, Some(200_000));
        assert_eq!(ext.max_output_tokens, Some(16_000));
        assert_eq!(ext.supports_reasoning, Some(true));
        assert_eq!(ext.only_reasoning, Some(false));
        assert_eq!(ext.supports_images, Some(true));
        assert_eq!(ext.supports_tool_call, Some(true));
        assert_eq!(
            ext.reasoning,
            Some(OfficialReasoning {
                supported_efforts: vec!["low".into(), "high".into()],
                default_effort: Some("high".into()),
                can_disable_thinking: Some(false),
            })
        );
        let relay = overview.all_entries.iter().find(|e| e.id == "relay-1").unwrap();
        assert!(relay.managed && relay.loopback);
        assert_eq!(relay.max_input_tokens, Some(300_000));
        assert_eq!(
            relay.reasoning,
            Some(OfficialReasoning {
                supported_efforts: vec!["medium".into()],
                default_effort: Some("medium".into()),
                can_disable_thinking: None,
            })
        );
        // 序列化后的 overview 不含任何 apiKey 值。
        let text = serde_json::to_string(&overview).unwrap();
        assert!(!text.contains("SENTINEL-KEY-PLAIN"));
        assert!(!text.contains("SENTINEL-RELAY-TOKEN"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
