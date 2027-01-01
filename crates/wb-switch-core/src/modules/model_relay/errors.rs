use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Protocol;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamClass {
    ModelBusy,
    SoftRate,
    PolicyReject,
    AccountRestricted,
    SessionDead,
    HardCredit,
    ContextTooLong,
    ModelNotFound,
    ModelTier,
    ChannelPrompt,
    ChannelConversationId,
    ChannelFirstMessage,
    AuthEdge,
    Server,
    ClientOther,
}

fn compact_body(body: &str) -> String {
    body.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

fn code_after_positions(compact: &str) -> Vec<i64> {
    let bytes = compact.as_bytes();
    let mut out = Vec::new();
    for (pos, _) in compact.match_indices("\"code\":") {
        let mut i = pos + 7;
        let start = i;
        if bytes.get(i) == Some(&b'-') {
            i += 1;
        }
        let digits_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > digits_start {
            if let Some(s) = compact.get(start..i) {
                if let Ok(n) = s.parse::<i64>() {
                    out.push(n);
                }
            }
        }
    }
    out
}

pub fn business_code(body: &str) -> Option<i64> {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(c) = v.get("code") {
            if let Some(n) = c.as_i64() {
                return Some(n);
            }
            if let Some(s) = c.as_str() {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return Some(n);
                }
            }
        }
    }
    code_after_positions(&compact_body(body)).into_iter().next()
}

fn has_code(body: &str, code: i64) -> bool {
    if business_code(body) == Some(code) {
        return true;
    }
    let compact = compact_body(body);
    if code_after_positions(&compact).contains(&code) {
        return true;
    }
    compact.contains(&format!("code{code}"))
}

fn normalize_text(body: &str) -> String {
    let cleaned: String = body
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}'))
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn classify_upstream(status: u16, body: &str) -> UpstreamClass {
    let norm = normalize_text(body);
    if has_code(body, 11140)
        && (norm.contains("账号存在异常行为")
            || norm.contains("restricted due to unusual activity"))
    {
        return UpstreamClass::AccountRestricted;
    }
    if has_code(body, 11140) {
        return UpstreamClass::PolicyReject;
    }
    if has_code(body, 12153)
        && (norm.contains("revoked")
            || norm.contains("offline user session not found")
            || status == 401)
    {
        return UpstreamClass::SessionDead;
    }
    if has_code(body, 14018) {
        return UpstreamClass::HardCredit;
    }
    if has_code(body, 6004)
        || (status == 429
            && !has_code(body, 14003)
            && !has_code(body, 11128)
            && !has_code(body, 11140))
    {
        return UpstreamClass::SoftRate;
    }
    if has_code(body, 14003) {
        return UpstreamClass::ModelBusy;
    }
    if has_code(body, 11128) {
        if norm.contains("conversation id missing") {
            return UpstreamClass::ChannelConversationId;
        }
        if norm.contains("first message is not system prompt") {
            return UpstreamClass::ChannelFirstMessage;
        }
        return UpstreamClass::ChannelPrompt;
    }
    if has_code(body, 11115) {
        return UpstreamClass::ContextTooLong;
    }
    if has_code(body, 11102) {
        return UpstreamClass::ModelNotFound;
    }
    if has_code(body, 11158) {
        return UpstreamClass::ModelTier;
    }
    if status == 401 {
        return UpstreamClass::AuthEdge;
    }
    if status >= 500 {
        return UpstreamClass::Server;
    }
    UpstreamClass::ClientOther
}

pub fn token_fingerprint(access_token: &str) -> String {
    let digest = Sha256::digest(access_token.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CooldownKind {
    SoftRate,
    AccountRestricted,
    AuthEdge,
}

#[derive(Debug, Clone, Copy)]
struct CooldownEntry {
    until: Instant,
    kind: CooldownKind,
}

#[derive(Default)]
pub struct CooldownTracker {
    cooldowns: HashMap<String, CooldownEntry>,
    /// 限流（SoftRate）冷却按「账号 + 实际请求模型」隔离：免费档位触发 429
    /// 不应连坐付费档位等其它模型（例如 deepseek-v4.1-flash 限流不能拦 paid）。
    model_cooldowns: HashMap<(String, String), CooldownEntry>,
    restrict_steps: HashMap<String, u8>,
    latches: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct CooldownBlock {
    pub retry_after_secs: u64,
    pub code: &'static str,
    /// true 表示仅当前模型被限流冷却，其它模型不受影响。
    pub model_scoped: bool,
}

impl CooldownTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(
        &self,
        account_id: &str,
        model: &str,
        token_fp: &str,
        now: Instant,
    ) -> Option<CooldownBlock> {
        if !token_fp.is_empty() && self.latches.get(account_id).map(String::as_str) == Some(token_fp) {
            return Some(CooldownBlock {
                retry_after_secs: 0,
                code: "session_dead",
                model_scoped: false,
            });
        }
        if let Some(entry) = self.cooldowns.get(account_id) {
            if now < entry.until {
                let secs = (entry.until.duration_since(now).as_secs_f64().ceil() as u64).max(1);
                let code = match entry.kind {
                    CooldownKind::SoftRate => "rate_limit_error",
                    CooldownKind::AccountRestricted => "account_restricted",
                    CooldownKind::AuthEdge => "upstream_auth_cooldown",
                };
                return Some(CooldownBlock {
                    retry_after_secs: secs,
                    code,
                    model_scoped: false,
                });
            }
        }
        let key = (account_id.to_string(), model.to_string());
        let entry = self.model_cooldowns.get(&key)?;
        if now < entry.until {
            let secs = (entry.until.duration_since(now).as_secs_f64().ceil() as u64).max(1);
            return Some(CooldownBlock {
                retry_after_secs: secs,
                code: "rate_limit_error",
                model_scoped: true,
            });
        }
        None
    }

    pub fn record(
        &mut self,
        account_id: &str,
        model: &str,
        class: UpstreamClass,
        now: Instant,
        retry_after: Option<&str>,
    ) -> u64 {
        match class {
            UpstreamClass::AccountRestricted => {
                const DURATIONS: [u64; 4] = [10800, 21600, 43200, 86400];
                let step: u8 = self
                    .restrict_steps
                    .get(account_id)
                    .copied()
                    .unwrap_or(0)
                    .min(3)
                    + 1;
                self.restrict_steps.insert(account_id.to_string(), step);
                let secs = DURATIONS[(step - 1) as usize];
                self.cooldowns.insert(
                    account_id.to_string(),
                    CooldownEntry {
                        until: now + Duration::from_secs(secs),
                        kind: CooldownKind::AccountRestricted,
                    },
                );
                secs
            }
            UpstreamClass::SoftRate => {
                let secs = retry_after
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(600)
                    .clamp(1, 21600);
                self.model_cooldowns.insert(
                    (account_id.to_string(), model.to_string()),
                    CooldownEntry {
                        until: now + Duration::from_secs(secs),
                        kind: CooldownKind::SoftRate,
                    },
                );
                secs
            }
            UpstreamClass::AuthEdge => {
                let secs = 60;
                self.cooldowns.insert(
                    account_id.to_string(),
                    CooldownEntry {
                        until: now + Duration::from_secs(secs),
                        kind: CooldownKind::AuthEdge,
                    },
                );
                secs
            }
            _ => 0,
        }
    }

    pub fn record_session_dead(&mut self, account_id: &str, token_fp: &str) {
        self.latches.insert(account_id.to_string(), token_fp.to_string());
        self.cooldowns.remove(account_id);
        self.model_cooldowns
            .retain(|(account, _), _| account != account_id);
    }

    /// 一次成功响应只解除账号级冷却（异常行为 / 鉴权边缘）。
    /// 模型级限流冷却不因并发的成功请求提前解除：否则同批请求里一条 200
    /// 会把另一条 429 记下的冷却立刻清掉，后续请求再次打到上游继续触发 429。
    pub fn record_success(&mut self, account_id: &str) {
        self.restrict_steps.remove(account_id);
        self.cooldowns.remove(account_id);
        self.latches.remove(account_id);
    }
}

pub fn local_error_response(
    protocol: Protocol,
    status: u16,
    code: &str,
    err_type: &str,
    message: &str,
    retry_after: Option<u64>,
) -> Response {
    let body = match protocol {
        Protocol::OpenAi => json!({
            "error": {
                "message": message,
                "type": err_type,
                "code": code,
            }
        }),
        Protocol::Anthropic => json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": format!("[{code}] {message}"),
            }
        }),
    };
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = (status_code, Json(body)).into_response();
    resp.extensions_mut().insert(LocalErrorCode(code.to_string()));
    let headers = resp.headers_mut();
    if let Some(secs) = retry_after {
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            headers.insert(header::RETRY_AFTER, v);
        }
    }
    if (400..=499).contains(&status) {
        headers.insert("x-should-retry", HeaderValue::from_static("false"));
    }
    resp
}

/// 本地错误响应携带的机器可读错误码（供 usage 记录等旁路读取，不改变响应体）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalErrorCode(pub String);
