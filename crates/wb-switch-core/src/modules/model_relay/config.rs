use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const MIN_CONCURRENCY: u32 = 1;
pub const DEFAULT_CONCURRENCY: u32 = 1;
pub const MAX_CONCURRENCY: u32 = 2;
pub const FALLBACK_UPSTREAM_MODEL: &str = "fast-model";

fn default_port() -> u16 {
    17891
}

fn default_model() -> String {
    FALLBACK_UPSTREAM_MODEL.to_string()
}

fn default_concurrency() -> u32 {
    DEFAULT_CONCURRENCY
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default = "generate_relay_token")]
    pub token: String,
    #[serde(default = "default_model")]
    pub default_model: String,
    #[serde(default)]
    pub model_map: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub scrub_11128: bool,
    #[serde(default)]
    pub retry_11128: bool,
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            auto_start: false,
            account_id: None,
            token: generate_relay_token(),
            default_model: default_model(),
            model_map: BTreeMap::new(),
            scrub_11128: true,
            retry_11128: false,
            concurrency: default_concurrency(),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayConfigPatch {
    pub port: Option<u16>,
    pub auto_start: Option<bool>,
    pub account_id: Option<String>,
    pub default_model: Option<String>,
    pub scrub_11128: Option<bool>,
    pub retry_11128: Option<bool>,
    pub model_map: Option<BTreeMap<String, String>>,
    pub concurrency: Option<u32>,
}

pub fn generate_relay_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

impl RelayConfig {
    pub fn load_from(store_dir: &Path) -> Self {
        std::fs::read_to_string(store_dir.join("model_relay.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .map(Self::sanitize)
            .unwrap_or_default()
    }

    pub fn save_to(&self, store_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(store_dir).map_err(|e| format!("保存本地接口配置失败: {e}"))?;
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("保存本地接口配置失败: {e}"))?;
        crate::modules::config::atomic_write(&store_dir.join("model_relay.json"), &text)
            .map_err(|e| format!("保存本地接口配置失败: {e}"))
    }

    fn sanitize(mut self) -> Self {
        if !(1024..=65535).contains(&self.port) {
            self.port = 17891;
        }
        if self.token.len() < 32 {
            self.token = generate_relay_token();
        }
        self.account_id = self
            .account_id
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let model = self.default_model.trim();
        self.default_model = if model.is_empty() || model.eq_ignore_ascii_case("auto") {
            FALLBACK_UPSTREAM_MODEL.to_string()
        } else {
            model.to_string()
        };
        self.model_map = self
            .model_map
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                if key.is_empty() || val.is_empty() || val.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some((key, val))
                }
            })
            .collect();
        if !(MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(&self.concurrency) {
            self.concurrency = DEFAULT_CONCURRENCY;
        }
        self
    }

    pub fn apply_patch(&self, patch: RelayConfigPatch) -> Result<RelayConfig, String> {
        if let Some(port) = patch.port {
            if !(1024..=65535).contains(&port) {
                return Err("端口需在 1024..=65535 之间".to_string());
            }
        }
        if let Some(concurrency) = patch.concurrency {
            if !(MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(&concurrency) {
                return Err("并发数仅支持 1 或 2".to_string());
            }
        }
        let mut cfg = self.clone();
        if let Some(port) = patch.port {
            cfg.port = port;
        }
        if let Some(auto_start) = patch.auto_start {
            cfg.auto_start = auto_start;
        }
        if let Some(account_id) = patch.account_id {
            cfg.account_id = Some(account_id).filter(|s| !s.trim().is_empty());
        }
        if let Some(default_model) = patch.default_model {
            cfg.default_model = default_model;
        }
        if let Some(scrub_11128) = patch.scrub_11128 {
            cfg.scrub_11128 = scrub_11128;
        }
        if let Some(retry_11128) = patch.retry_11128 {
            cfg.retry_11128 = retry_11128;
        }
        if let Some(model_map) = patch.model_map {
            cfg.model_map = model_map;
        }
        if let Some(concurrency) = patch.concurrency {
            cfg.concurrency = concurrency;
        }
        Ok(cfg.sanitize())
    }
}

pub fn resolve_model_with(
    requested: &str,
    cfg: &RelayConfig,
    official: &BTreeSet<String>,
) -> String {
    let trimmed = requested.trim();
    if let Some(v) = cfg
        .model_map
        .get(trimmed)
        .or_else(|| cfg.model_map.get(requested))
        .map(|v| v.trim())
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("auto"))
    {
        return v.to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    // 官方清单直通：`auto` 即便被手工塞进清单也绝不直通（规则 3 先判 auto）。
    if lower != "auto" && official.contains(trimmed) {
        return trimmed.to_string();
    }
    let prefixed = ["claude", "gpt", "gemini", "o1", "o3", "o4"]
        .iter()
        .any(|p| lower.starts_with(p));
    if lower.is_empty() || lower == "auto" || prefixed {
        let def = cfg.default_model.trim();
        if !def.is_empty() && !def.eq_ignore_ascii_case("auto") {
            return def.to_string();
        }
        return FALLBACK_UPSTREAM_MODEL.to_string();
    }
    trimmed.to_string()
}

pub fn resolve_model(requested: &str, cfg: &RelayConfig) -> String {
    resolve_model_with(requested, cfg, &BTreeSet::new())
}
