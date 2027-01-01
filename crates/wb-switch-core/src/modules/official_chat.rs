//! 签到后日常对话与官方对话闭包。
//!
//! 承接原成长任务模块的最小对话请求、请求头组装与 requestId 解析，
//! 供签到后的日常对话等场景复用；不含任务列表、领奖、埋点或专家市场逻辑。

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::modules::account::{build_auth_headers, envelope_token_error};
use crate::modules::config::http_request_raw;

/// 日常对话默认的「快速」档模型（`fast-model`）。
pub const DEFAULT_CHAT_MODEL: &str = "fast-model";

/// 账号是否国际版（`variant=ai`）。
pub fn is_global(account: &Value) -> bool {
    crate::modules::account::variant_of(account) == crate::modules::variant::WbVariant::Ai
}

/// 对话通道完整 base URL（`https://www.workbuddy.ai` / `https://www.workbuddy.cn`）。
pub fn chat_base(account: &Value) -> &'static str {
    if is_global(account) {
        "https://www.workbuddy.ai"
    } else {
        "https://www.workbuddy.cn"
    }
}

/// 上报通道裸主机名（`www.workbuddy.ai` / `www.workbuddy.cn`），供 `X-Domain` 使用。
pub fn report_host(account: &Value) -> &'static str {
    if is_global(account) {
        "www.workbuddy.ai"
    } else {
        "www.workbuddy.cn"
    }
}

/// 生成带连字符的 v4 会话 ID。
fn new_conversation_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 用指定开场白发一次真实对话（签到后的「日常对话」走这里）。
///
/// 默认走「快速」档 [`DEFAULT_CHAT_MODEL`]（`fast-model`，x0.15）。
/// 失败直接返回原错误，不换模型重试。
pub async fn chat_with_prompt(account: &Value, prompt: &str) -> Result<(String, String), String> {
    chat_with_prompt_inner(account, "", prompt, DEFAULT_CHAT_MODEL).await
}

/// 生成 32 位小写无连字符 UUIDv7（48 bit 毫秒时间戳 + 随机位，RFC4122 variant）。
pub(crate) fn new_compact_uuid_v7() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut bytes = *uuid::Uuid::new_v4().as_bytes();
    let ms_be = millis.to_be_bytes();
    bytes[..6].copy_from_slice(&ms_be[2..]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).simple().to_string()
}

async fn chat_with_prompt_inner(
    account: &Value,
    expert_id: &str,
    prompt: &str,
    model: &str,
) -> Result<(String, String), String> {
    // 解不出客户端信封（或明文族更新）且命中信封 / 托管守卫：发请求前短路；
    // 已解析副本走正常请求。
    let resolved = crate::modules::at_rest::client_backed_account(account).await;
    let account = resolved.as_ref().unwrap_or(account);
    if let Some(err) = envelope_token_error(account) {
        return Err(err);
    }
    let conversation_id = new_conversation_id();
    let message_id = new_compact_uuid_v7();
    let conversation_request_id = new_compact_uuid_v7();
    let variant = crate::modules::account::variant_of(account);
    let device_token = if variant == crate::modules::variant::WbVariant::Cn {
        crate::modules::device_token::current().await
    } else {
        None
    };
    let body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": "You are a helpful assistant. 当前处于中文环境，使用简体中文回答。"},
            {"role": "user", "content": prompt}
        ],
        "agent": "cli",
        "temperature": 1,
        "stream": true,
        "stream_options": {"include_usage": true},
    });

    let headers = chat_request_headers(
        account,
        expert_id,
        &conversation_id,
        &message_id,
        &conversation_request_id,
        device_token.as_deref(),
    );

    let url = format!("{}/v2/chat/completions", chat_base(account));
    let (status, _resp_headers, text) =
        http_request_raw(&url, "POST", Some(body), Some(&headers), None, true).await;
    if status != 200 {
        let short_body: String = crate::modules::config::normalize_error_body(&text)
            .chars()
            .take(200)
            .collect();
        return Err(format!("对话失败（HTTP {status}）：{short_body}"));
    }
    match extract_request_id(&text) {
        Some(id) => Ok((conversation_id, id)),
        None => Err("对话返回里没有服务端 requestId".to_string()),
    }
}

/// 组装对齐官方 5.14.2 的对话请求头（纯函数，便于离线单测）。
///
/// 指纹要点：官方桌面 UA（覆盖 client 默认浏览器 UA）、`X-IDE-*` / `X-Agent-*`、
/// trace 头、图灵 `X-Device-Token`（仅 Cn，缺失时给 `X-Device-Token-Error`），
/// 且绝不带网页头 `X-Requested-With`。
fn chat_request_headers(
    account: &Value,
    expert_id: &str,
    conversation_id: &str,
    message_id: &str,
    conversation_request_id: &str,
    device_token: Option<&str>,
) -> HashMap<String, String> {
    use crate::modules::variant::WbVariant;

    let variant = crate::modules::account::variant_of(account);
    let mut headers = build_auth_headers(account);
    for (key, value) in [
        ("Accept", "application/json".to_string()),
        ("Content-Type", "application/json".to_string()),
        ("X-Product", "SaaS".to_string()),
        (
            "User-Agent",
            crate::modules::official::desktop_user_agent(variant),
        ),
        ("X-Domain", report_host(account).to_string()),
        ("X-Conversation-ID", conversation_id.to_string()),
        ("X-Conversation-Request-ID", conversation_request_id.to_string()),
        ("X-Conversation-Message-ID", message_id.to_string()),
        ("X-Request-ID", message_id.to_string()),
        ("X-Agent-Purpose", "conversation".to_string()),
        ("X-Root-Request-ID", conversation_request_id.to_string()),
        ("X-IDE-Type", "WorkBuddy".to_string()),
        ("X-IDE-Name", "WorkBuddy".to_string()),
        (
            "X-IDE-Version",
            crate::modules::official::desktop_version(variant),
        ),
        ("X-Agent-Intent", "craft".to_string()),
        ("X-Agent-Runtime", "local-agent".to_string()),
        ("X-Agent-Core", "agent-cli".to_string()),
        ("X-Agent-Type", "main".to_string()),
    ] {
        headers.insert(key.to_string(), value);
    }
    if !expert_id.is_empty() {
        headers.insert("X-Expert-Id".to_string(), expert_id.to_string());
    }
    if variant == WbVariant::Cn {
        match device_token.map(str::trim).filter(|s| !s.is_empty()) {
            Some(token) => {
                headers.insert("X-Device-Token".to_string(), token.to_string());
            }
            None => {
                headers.insert(
                    "X-Device-Token-Error".to_string(),
                    "TURING_UNAVAILABLE".to_string(),
                );
            }
        }
    }
    for (key, value) in crate::modules::official::trace_headers() {
        headers.insert(key, value);
    }
    headers
}

/// 从 SSE 文本里提取服务端 requestId（`cmb-` 前缀 32 位十六进制或裸 32 位）。
fn extract_request_id(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(pos) = rest.find("\"id\":\"") {
        let after = &rest[pos + 6..];
        if let Some(end) = after.find('"') {
            let id = &after[..end];
            if is_server_request_id(id) {
                return Some(id.to_string());
            }
        }
        rest = &after[..after.len().min(1)];
    }
    None
}

/// 服务端 requestId 形状判定。
fn is_server_request_id(value: &str) -> bool {
    let hex = value.strip_prefix("cmb-").unwrap_or(value);
    hex.len() == 32 && hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_request_id_finds_server_id() {
        let sse = "data: {\"id\":\"cmb-ead473f6d61f11f18c4d46ce91afba4a\",\"model\":\"glm-5.3-flash\"}";
        assert_eq!(
            extract_request_id(sse),
            Some("cmb-ead473f6d61f11f18c4d46ce91afba4a".to_string())
        );
    }

    #[test]
    fn extract_request_id_skips_non_server_ids() {
        // 消息 id 形态与 requestId 不同，不能误取。
        let sse = "data: {\"id\":\"msg-12345\",\"x\":1}";
        assert_eq!(extract_request_id(sse), None);
    }

    #[test]
    fn server_request_id_shape() {
        assert!(is_server_request_id("cmb-ead473f6d61f11f18c4d46ce91afba4a"));
        assert!(is_server_request_id("ead473f6d61f11f18c4d46ce91afba4a"));
        assert!(!is_server_request_id("short"));
        assert!(!is_server_request_id("cmb-EAD473F6D61F11F18C4D46CE91AFBA4A"));
    }

    #[test]
    fn daily_chat_uses_fast_model() {
        assert_eq!(DEFAULT_CHAT_MODEL, "fast-model");
    }

    #[test]
    fn compact_uuid_v7_is_32_lowercase_hex_v7_and_unique() {
        let a = new_compact_uuid_v7();
        let b = new_compact_uuid_v7();
        for id in [&a, &b] {
            assert_eq!(id.len(), 32, "应为 32 位无连字符 hex：{id}");
            assert!(id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "应为小写 hex：{id}");
            assert_eq!(&id[12..13], "7", "index 12 应为 version 7：{id}");
            assert!(matches!(id.as_bytes()[16], b'8' | b'9' | b'a' | b'b'), "RFC4122 variant 不正确：{id}");
        }
        assert_ne!(a, b, "两次生成的 UUIDv7 不应相等");
    }

    fn chat_header_test_account(variant: &str) -> Value {
        json!({
            "id": "acc-1",
            "uid": "uid-1",
            "variant": variant,
            "access_token": "test-at-001",
        })
    }

    #[test]
    fn chat_request_headers_cn_with_device_token_aligns_official_fingerprint() {
        use crate::modules::variant::WbVariant;

        let account = chat_header_test_account("cn");
        let headers = chat_request_headers(
            &account,
            "",
            "conv-1",
            "msg-hex-1",
            "creq-hex-2",
            Some("v3:dummy-device-token"),
        );
        let version = crate::modules::official::desktop_version(WbVariant::Cn);
        let ua = &headers["User-Agent"];
        assert_eq!(
            ua,
            &crate::modules::official::desktop_user_agent(WbVariant::Cn)
        );
        assert!(ua.contains(&version), "UA 应包含桌面版本 {version}：{ua}");
        assert!(!ua.contains("5.9.3"), "不得再用旧 5.9.3 UA：{ua}");
        assert_eq!(headers["X-IDE-Version"], version);
        assert_eq!(headers["X-Device-Token"], "v3:dummy-device-token");
        assert!(!headers.contains_key("X-Device-Token-Error"));

        assert_eq!(headers["X-IDE-Type"], "WorkBuddy");
        assert_eq!(headers["X-IDE-Name"], "WorkBuddy");
        assert_eq!(headers["X-Agent-Intent"], "craft");
        assert_eq!(headers["X-Agent-Runtime"], "local-agent");
        assert_eq!(headers["X-Agent-Core"], "agent-cli");
        assert_eq!(headers["X-Agent-Type"], "main");

        assert_eq!(headers["X-Conversation-Message-ID"], "msg-hex-1");
        assert_eq!(headers["X-Request-ID"], "msg-hex-1");
        assert_eq!(headers["X-Request-ID"], headers["X-Conversation-Message-ID"]);
        assert_eq!(headers["X-Conversation-Request-ID"], "creq-hex-2");
        assert_eq!(headers["X-Agent-Purpose"], "conversation");
        assert_eq!(headers["X-Root-Request-ID"], headers["X-Conversation-Request-ID"]);
        assert_eq!(headers["X-Conversation-ID"], "conv-1");
        assert!(!headers.contains_key("Origin"));
        assert!(!headers.contains_key("Referer"));
        assert_eq!(headers["X-Product"], "SaaS");
        assert_eq!(headers["Accept"], "application/json");
        assert_eq!(headers["Authorization"], "Bearer test-at-001");
        assert_eq!(headers["X-User-Id"], "uid-1");

        for key in [
            "traceparent",
            "b3",
            "X-B3-TraceId",
            "X-B3-SpanId",
            "X-B3-Sampled",
            "X-Trace-ID",
        ] {
            assert!(headers.contains_key(key), "缺少 trace 头 {key}");
        }
        assert!(!headers.contains_key("X-Requested-With"));
        assert!(!headers.contains_key("X-Expert-Id"));
    }

    #[test]
    fn chat_request_headers_cn_missing_or_blank_device_token_sets_error_header() {
        let account = chat_header_test_account("cn");
        for token in [None, Some("   ")] {
            let headers = chat_request_headers(&account, "", "c", "m", "r", token);
            assert!(!headers.contains_key("X-Device-Token"));
            assert_eq!(headers["X-Device-Token-Error"], "TURING_UNAVAILABLE");
        }
    }

    #[test]
    fn chat_request_headers_ai_omits_device_token_headers_and_uses_ai_ua() {
        use crate::modules::variant::WbVariant;

        let account = chat_header_test_account("ai");
        let headers = chat_request_headers(&account, "", "c", "m", "r", Some("v3:dummy"));
        assert!(!headers.contains_key("X-Device-Token"));
        assert!(!headers.contains_key("X-Device-Token-Error"));
        assert_eq!(
            headers["User-Agent"],
            crate::modules::official::desktop_user_agent(WbVariant::Ai)
        );
    }

    #[test]
    fn chat_request_headers_keeps_non_empty_expert_id() {
        let account = chat_header_test_account("cn");
        let headers = chat_request_headers(&account, "ex_abc123", "c", "m", "r", None);
        assert_eq!(headers["X-Expert-Id"], "ex_abc123");
    }

    #[test]
    fn official_chat_base_and_host_by_variant() {
        let ai = json!({"variant": "ai"});
        assert!(is_global(&ai));
        assert_eq!(chat_base(&ai), "https://www.workbuddy.ai");
        assert_eq!(report_host(&ai), "www.workbuddy.ai");

        for cn in [json!({"variant": "cn"}), json!({})] {
            assert!(!is_global(&cn));
            assert_eq!(chat_base(&cn), "https://www.workbuddy.cn");
            assert_eq!(report_host(&cn), "www.workbuddy.cn");
        }
    }

    /// 旧明文 + 快照新：真实对话必须在发请求前短路，返回可读托管提示。
    #[tokio::test]
    async fn stale_plaintext_chat_short_circuits_with_managed_message() {
        let api_marker = 1_700_000_000_000_i64;
        let stale_plain = json!({
            "id": "stale-plain",
            "variant": "cn",
            "access_token": "OLD_AT",
            "refresh_token": "OLD_RT",
            "refreshedAt": api_marker,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": true, "envelope": "…"},
                "refreshedAt": api_marker + 60_000,
            },
        });
        let err = chat_with_prompt(&stale_plain, "你好")
            .await
            .expect_err("旧明文+快照新必须拦截对话");
        assert!(err.contains("托管"), "对话应返回托管提示：{err}");
        assert!(!err.contains("OLD_AT"), "错误文案不得泄露 token：{err}");
    }

    /// 信封凭据同样在发请求前短路，走原有信封文案。
    #[tokio::test]
    async fn envelope_account_chat_short_circuits_with_envelope_message() {
        let envelope = json!({
            "id": "envelope-only",
            "variant": "cn",
            "access_token": {"$wbEncrypted": true, "envelope": "…"},
            "refresh_token": {"$wbEncrypted": true, "envelope": "…"},
        });
        let err = chat_with_prompt(&envelope, "你好")
            .await
            .expect_err("信封凭据必须拦截对话");
        assert!(err.contains("信封"), "信封走原文案：{err}");
    }
}
