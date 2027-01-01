use std::collections::HashMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::modules::account;
use crate::modules::official_chat;
use crate::modules::variant::WbVariant;

#[derive(Debug, Clone)]
pub struct ConversationIds {
    pub conversation_id: String,
    pub message_id: String,
    pub conversation_request_id: String,
}

pub fn private_data_value_for_settings(raw: Option<&str>) -> &'static str {
    let enabled = raw
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| {
            v.pointer("/enableModelOptimization/enabled")
                .and_then(Value::as_bool)
        });
    if enabled == Some(true) {
        "false"
    } else {
        "true"
    }
}

pub fn read_private_data_header() -> &'static str {
    let raw = std::fs::read_to_string(crate::modules::config::wb_data_root().join("settings.json")).ok();
    private_data_value_for_settings(raw.as_deref())
}

fn first_or_last_user(messages: &Value, last: bool) -> Option<&Value> {
    let arr = messages.as_array()?;
    let mut users = arr
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    if last {
        users.next_back().or_else(|| arr.last())
    } else {
        users.next().or_else(|| arr.first())
    }
}

fn message_seed(msg: Option<&Value>) -> String {
    let Some(msg) = msg else {
        return String::new();
    };
    match msg.get("content") {
        Some(content) => serde_json::to_string(content).unwrap_or_default(),
        None => serde_json::to_string(msg).unwrap_or_default(),
    }
}

pub fn derive_conversation_id(account_uid: &str, model: &str, messages: &Value) -> String {
    let seed = message_seed(first_or_last_user(messages, false));
    let digest = Sha256::digest(format!("conv\0{account_uid}\0{model}\0{seed}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

pub fn derive_conversation_request_id(conversation_id: &str, messages: &Value) -> String {
    let seed = message_seed(first_or_last_user(messages, true));
    let digest = Sha256::digest(format!("req\0{conversation_id}\0{seed}").as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn build_chat_headers(
    account: &Value,
    access_token: &str,
    device_token: Option<&str>,
    private_data: &str,
    user_agent: &str,
    ide_version: &str,
    ids: &ConversationIds,
) -> HashMap<String, String> {
    let variant = account::variant_of(account);
    let mut map = account::build_auth_headers(account);
    map.insert("Authorization".to_string(), format!("Bearer {access_token}"));
    map.insert("Accept".to_string(), "application/json".to_string());
    map.insert("Content-Type".to_string(), "application/json".to_string());
    map.insert("X-Domain".to_string(), official_chat::report_host(account).to_string());

    for (k, v) in [
        ("User-Agent", user_agent.to_string()),
        ("X-IDE-Version", ide_version.to_string()),
        ("X-IDE-Type", "WorkBuddy".to_string()),
        ("X-IDE-Name", "WorkBuddy".to_string()),
        ("X-Product", "SaaS".to_string()),
        ("X-Agent-Purpose", "conversation".to_string()),
        ("X-Agent-Intent", "craft".to_string()),
        ("X-Agent-Runtime", "local-agent".to_string()),
        ("X-Agent-Core", "agent-cli".to_string()),
        ("X-Agent-Type", "main".to_string()),
        ("X-CodeBuddy-Request", "1".to_string()),
        (
            "Accept-Language",
            if variant == WbVariant::Ai { "en-US" } else { "zh-CN" }.to_string(),
        ),
        ("X-Private-Data", private_data.to_string()),
        ("Accept-Encoding", "identity".to_string()),
        ("X-Conversation-ID", ids.conversation_id.clone()),
        ("X-Conversation-Request-ID", ids.conversation_request_id.clone()),
        ("X-Conversation-Message-ID", ids.message_id.clone()),
        ("X-Request-ID", ids.message_id.clone()),
        ("X-Root-Request-ID", ids.conversation_request_id.clone()),
    ] {
        map.insert(k.to_string(), v);
    }

    for (k, v) in crate::modules::official::trace_headers() {
        map.insert(k, v);
    }

    if variant != WbVariant::Ai {
        if let Some(dt) = device_token.map(str::trim).filter(|s| !s.is_empty()) {
            map.insert("X-Device-Token".to_string(), dt.to_string());
        }
    }

    let forbidden = [
        "x-device-token-error",
        "x-machine-id",
        "x-session-id",
        "x-requested-with",
        "origin",
        "referer",
    ];
    map.retain(|k, _| !forbidden.contains(&k.to_ascii_lowercase().as_str()));
    map
}
