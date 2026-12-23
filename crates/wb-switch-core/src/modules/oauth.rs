//! OAuth 扫码登录采集（复刻 cockpit 流程）。
//!
//! 对照 server.py `oauth_start` / `oauth_poll`。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::modules::account;
use crate::modules::config::{http_request, norm_ts, now_ms, now_secs, OAUTH_TIMEOUT_SECONDS};
use crate::modules::variant::WbVariant;
use crate::modules::{device_token, official};

struct OAuthInfo {
    /// 发起登录时的档位：轮询必须沿用该档位拼域名与 `platform`，否则会拿着
    /// 国内版的 state 去国际版取 token（或反之）。
    variant: WbVariant,
    state: String,
    expires_at: i64,
    done: bool,
    result: Option<Value>,
    error: Option<String>,
}

static OAUTH_STATES: OnceLock<Mutex<HashMap<String, OAuthInfo>>> = OnceLock::new();

fn oauth_states() -> &'static Mutex<HashMap<String, OAuthInfo>> {
    OAUTH_STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 官方桌面端登录/换 token 链路的公共头（纯函数，便于单测）。
///
/// 官方 `agent-harness` 在未授权步骤固定带 5 个 `X-No-*: true` + trace 头族，桌面端
/// 还在状态轮询上挂 Turing `X-Device-Token`（取不到时降级为
/// `X-Device-Token-Error: TURING_UNAVAILABLE`）。工具此前的扫码三步都是裸请求，
/// 上游据此把签发的会话判成非官方客户端，首条对话即吊销整个 token family。
fn login_headers_with_device(
    variant: WbVariant,
    authorized: bool,
    device_token: Option<&str>,
) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert(
        "User-Agent".to_string(),
        official::desktop_user_agent(variant),
    );
    headers.insert("X-Product".to_string(), "SaaS".to_string());
    headers.insert(
        "X-Domain".to_string(),
        official::api_domain(variant).to_string(),
    );
    if variant == WbVariant::Cn {
        match device_token.map(str::trim).filter(|token| !token.is_empty()) {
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
    if !authorized {
        for key in [
            "X-No-Authorization",
            "X-No-User-Id",
            "X-No-Enterprise-Id",
            "X-No-Department-Info",
            "X-No-Tenant-Id",
        ] {
            headers.insert(key.to_string(), "true".to_string());
        }
    }
    for (key, value) in official::trace_headers() {
        headers.insert(key, value);
    }
    headers
}

/// 取设备令牌后组装登录请求头：Cn 先取 Turing 设备令牌（失败由纯函数降级为
/// `X-Device-Token-Error`），Ai 不带设备令牌头。所有对官方登录接口的请求统一走它。
async fn login_headers(variant: WbVariant, authorized: bool) -> HashMap<String, String> {
    let device_token = if variant == WbVariant::Cn {
        device_token::current().await
    } else {
        None
    };
    login_headers_with_device(variant, authorized, device_token.as_deref())
}

/// 申请 state 的 URL（域名、前缀、platform 全部取自档位）。
fn oauth_state_url(variant: WbVariant) -> String {
    format!(
        "{}{}/auth/state?platform={}",
        variant.api_endpoint(),
        variant.api_prefix(),
        variant.oauth_platform()
    )
}

/// 换取 token 的 URL。必须用**发起档位**，不能跟随当前列表档位。
fn oauth_token_url(variant: WbVariant, state: &str) -> String {
    format!(
        "{}{}/auth/token?state={state}",
        variant.api_endpoint(),
        variant.api_prefix()
    )
}

/// 拉取账号信息的 URL（同档位）。
fn oauth_account_url(variant: WbVariant, state: &str) -> String {
    format!(
        "{}{}/login/account?state={state}",
        variant.api_endpoint(),
        variant.api_prefix()
    )
}

/// 发起登录：向官方申请 state，返回 loginId / verificationUri / expiresIn。
pub async fn oauth_start(variant: WbVariant) -> Result<Value, String> {
    let login_id = format!("wb_{}", uuid::Uuid::new_v4().simple());
    let url = oauth_state_url(variant);
    let headers = login_headers(variant, false).await;
    let resp = http_request(&url, "POST", Some(json!({})), Some(&headers)).await;
    let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
    let state = data
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if state.is_empty() {
        let snippet = serde_json::to_string(&resp)
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect::<String>();
        return Err(format!("auth/state 响应缺少 state: {snippet}"));
    }
    let auth_url = data
        .get("authUrl")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("auth_url").and_then(|v| v.as_str()))
        .or_else(|| data.get("url").and_then(|v| v.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}/login?state={state}", variant.api_endpoint()));

    let mut map = oauth_states().lock().unwrap();
    map.insert(
        login_id.clone(),
        OAuthInfo {
            variant,
            state,
            expires_at: now_secs() + OAUTH_TIMEOUT_SECONDS,
            done: false,
            result: None,
            error: None,
        },
    );
    drop(map);

    Ok(json!({
        "loginId": login_id,
        "verificationUri": auth_url,
        "expiresIn": OAUTH_TIMEOUT_SECONDS,
    }))
}

/// 结束一次轮询并把错误写回 state（供重复轮询与前端读取）。
fn fail_oauth(login_id: &str, error: String) -> Value {
    let mut map = oauth_states().lock().unwrap();
    if let Some(info) = map.get_mut(login_id) {
        info.done = true;
        info.error = Some(error.clone());
    }
    json!({"done": true, "error": error})
}

/// 档位一致性校验：响应 `domain` 与发起档位不符时拒绝入库。
///
/// 为什么必须校验：国际版 state 换回国内版 token（或反之）时，
/// `domain` 会与后续请求的 Origin/X-Domain 不一致，网关按一致性直接拒绝；
/// 一旦把这种账号写进账号库，切换后客户端会一直处于登录失效状态。
fn domain_mismatch_error(variant: WbVariant, domain: &str) -> Option<String> {
    if variant.matches_domain(domain) {
        return None;
    }
    Some(format!(
        "登录响应的 domain（{domain}）与{}档位不符，已拒绝入库",
        match variant {
            WbVariant::Cn => "国内版",
            WbVariant::Ai => "国际版",
        }
    ))
}

/// 轮询一次官方 token 接口。成功则拉取账号信息并入库。
pub async fn oauth_poll(login_id: &str) -> Value {
    let (state, variant) = {
        let mut map = oauth_states().lock().unwrap();
        let Some(info) = map.get_mut(login_id) else {
            return json!({"done": true, "error": "登录请求不存在"});
        };
        if info.done {
            return json!({"done": true, "result": info.result.clone(), "error": info.error.clone()});
        }
        if now_secs() > info.expires_at {
            info.done = true;
            info.error = Some("登录超时".to_string());
            return json!({"done": true, "error": "登录超时"});
        }
        // 用发起档位拼域名与 platform，不跟随当前列表档位。
        (info.state.clone(), info.variant)
    };

    let url = oauth_token_url(variant, &state);
    let poll_headers = login_headers(variant, false).await;
    let resp = http_request(&url, "GET", None, Some(&poll_headers)).await;
    let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 && code != 200 {
        return json!({"done": false});
    }
    let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
    let access_token = data
        .get("accessToken")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("access_token").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    if access_token.is_empty() {
        return json!({"done": false});
    }

    let domain = data.get("domain").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(error) = domain_mismatch_error(variant, domain) {
        return fail_oauth(login_id, error);
    }

    // 拉取账号信息
    let account_url = oauth_account_url(variant, &state);
    let mut headers = login_headers(variant, true).await;
    headers.insert(
        "Authorization".to_string(),
        format!("Bearer {access_token}"),
    );
    if !domain.is_empty() {
        headers.insert("X-Domain".to_string(), domain.to_string());
    }
    let acc_resp = http_request(&account_url, "GET", None, Some(&headers)).await;
    let acc_data = acc_resp.get("data").cloned().unwrap_or_else(|| json!({}));

    let profile_domain = acc_data
        .get("domain")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if let Some(error) = domain_mismatch_error(variant, profile_domain) {
        return fail_oauth(login_id, error);
    }

    let uid = acc_data
        .get("uid")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let nickname = acc_data
        .get("nickname")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let email = oauth_profile_email(&acc_data);

    let expires_at = norm_ts(data.get("expiresAt").or_else(|| data.get("expires_at")));
    let expires_at = match expires_at {
        Some(v) => Some(v),
        None => data
            .get("expiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now_ms() + e * 1000),
    };
    let refresh_expires_at = norm_ts(
        data.get("refreshExpiresAt")
            .or_else(|| data.get("refresh_expires_at")),
    );
    let refresh_expires_at = match refresh_expires_at {
        Some(v) => Some(v),
        None => data
            .get("refreshExpiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now_ms() + e * 1000),
    };

    let account = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "uid": uid,
        "nickname": nickname,
        "email": email,
        "enterpriseName": acc_data.get("enterpriseName"),
        "enterpriseId": acc_data.get("enterpriseId"),
        "access_token": access_token,
        "refresh_token": data.get("refreshToken").and_then(|v| v.as_str())
            .or_else(|| data.get("refresh_token").and_then(|v| v.as_str()))
            .map(|s| s.to_string()),
        "token_type": data.get("tokenType").and_then(|v| v.as_str())
            .or_else(|| data.get("token_type").and_then(|v| v.as_str()))
            .unwrap_or("Bearer")
            .to_string(),
        "domain": domain.to_string(),
        // 档位随登录来源写入：后续切换/刷新/积分/签到都以它为准。
        "variant": variant.as_str(),
        "expiresAt": expires_at,
        "refreshExpiresAt": refresh_expires_at,
        "auth_raw": data,
        "profile_raw": acc_data,
        "createdAt": now_ms(),
        // 刚拿到的 token 不需要立刻轮换；不写的话新登录会被保活当成「从未刷新」
        // 立即再刷一轮 refresh token（上游判重用并吊销）。
        "refreshedAt": now_ms(),
    });

    let account = match account::save_collected_account(account) {
        Ok(saved) => saved,
        Err(error) => {
            let error = format!("保存账号失败: {error}");
            let mut map = oauth_states().lock().unwrap();
            if let Some(info) = map.get_mut(login_id) {
                info.done = true;
                info.error = Some(error.clone());
            }
            return json!({"done": true, "error": error});
        }
    };

    let result = account::account_meta(&account);
    let mut map = oauth_states().lock().unwrap();
    if let Some(info) = map.get_mut(login_id) {
        info.done = true;
        info.result = Some(result.clone());
    }
    drop(map);

    json!({"done": true, "result": result})
}

fn oauth_profile_email(profile: &Value) -> Option<String> {
    profile
        .get("email")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_profile_without_email_does_not_use_nickname_or_uid() {
        let profile = json!({"uid": "u-1", "nickname": "同名用户"});
        assert_eq!(oauth_profile_email(&profile), None);
    }

    #[test]
    fn oauth_profile_keeps_factual_email() {
        let profile = json!({"email": " user@example.com "});
        assert_eq!(
            oauth_profile_email(&profile).as_deref(),
            Some("user@example.com")
        );
    }

    /// 国际版必须带 `platform=workbuddy-ai` 且走国际版端点；国内版保持原样。
    #[test]
    fn oauth_urls_follow_the_initiating_variant() {
        assert_eq!(
            oauth_state_url(WbVariant::Cn),
            format!(
                "{}/v2/plugin/auth/state?platform={}",
                WbVariant::Cn.api_endpoint(),
                WbVariant::Cn.oauth_platform()
            )
        );
        assert_eq!(
            oauth_state_url(WbVariant::Ai),
            format!(
                "{}/v2/plugin/auth/state?platform=workbuddy-ai",
                WbVariant::Ai.api_endpoint()
            )
        );
        assert!(oauth_state_url(WbVariant::Ai).contains("workbuddy-ai"));
        assert!(!oauth_state_url(WbVariant::Cn).contains("workbuddy-ai"));

        assert_eq!(
            oauth_token_url(WbVariant::Ai, "st-1"),
            format!(
                "{}/v2/plugin/auth/token?state=st-1",
                WbVariant::Ai.api_endpoint()
            )
        );
        assert_eq!(
            oauth_account_url(WbVariant::Ai, "st-1"),
            format!(
                "{}/v2/plugin/login/account?state=st-1",
                WbVariant::Ai.api_endpoint()
            )
        );
        assert_eq!(
            oauth_account_url(WbVariant::Cn, "st-1"),
            format!(
                "{}/v2/plugin/login/account?state=st-1",
                WbVariant::Cn.api_endpoint()
            )
        );
    }

    /// 每个 loginId 独立记录发起档位：轮询时不得被其它档位的登录影响。
    #[test]
    fn oauth_state_records_its_own_variant() {
        let cn_id = format!("test-cn-{}", uuid::Uuid::new_v4().simple());
        let ai_id = format!("test-ai-{}", uuid::Uuid::new_v4().simple());
        let mut map = oauth_states().lock().unwrap();
        for (id, variant) in [(&cn_id, WbVariant::Cn), (&ai_id, WbVariant::Ai)] {
            map.insert(
                id.clone(),
                OAuthInfo {
                    variant,
                    state: "state-1".to_string(),
                    expires_at: now_secs() + OAUTH_TIMEOUT_SECONDS,
                    done: false,
                    result: None,
                    error: None,
                },
            );
        }
        assert_eq!(map.get(&cn_id).unwrap().variant, WbVariant::Cn);
        assert_eq!(map.get(&ai_id).unwrap().variant, WbVariant::Ai);
        map.remove(&cn_id);
        map.remove(&ai_id);
    }

    #[test]
    fn domain_mismatch_is_rejected_per_variant() {
        // AI 发起：CN 域名的响应必须拒绝。
        assert!(domain_mismatch_error(WbVariant::Ai, "www.codebuddy.cn").is_some());
        assert!(domain_mismatch_error(WbVariant::Ai, "www.workbuddy.cn").is_some());
        assert!(domain_mismatch_error(WbVariant::Ai, "www.workbuddy.ai").is_none());
        assert!(domain_mismatch_error(WbVariant::Ai, "").is_none());

        // CN 发起：AI 域名的响应必须拒绝。
        assert!(domain_mismatch_error(WbVariant::Cn, "www.workbuddy.ai").is_some());
        assert!(domain_mismatch_error(WbVariant::Cn, "www.codebuddy.cn").is_none());
        assert!(domain_mismatch_error(WbVariant::Cn, "www.workbuddy.cn").is_none());
        assert!(domain_mismatch_error(WbVariant::Cn, "").is_none());
    }

    const NO_AUTH_HEADERS: [&str; 5] = [
        "X-No-Authorization",
        "X-No-User-Id",
        "X-No-Enterprise-Id",
        "X-No-Department-Info",
        "X-No-Tenant-Id",
    ];

    const TRACE_HEADERS: [&str; 6] = [
        "traceparent",
        "b3",
        "X-B3-TraceId",
        "X-B3-SpanId",
        "X-B3-Sampled",
        "X-Trace-ID",
    ];

    #[test]
    fn login_headers_with_device_carry_official_identity_for_cn() {
        let headers = login_headers_with_device(WbVariant::Cn, false, Some("v3:device-token"));
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some(official::desktop_user_agent(WbVariant::Cn).as_str())
        );
        assert_eq!(headers.get("X-Product").map(String::as_str), Some("SaaS"));
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.codebuddy.cn")
        );
        assert_eq!(
            headers.get("X-Device-Token").map(String::as_str),
            Some("v3:device-token")
        );
        assert!(
            !headers.contains_key("X-Device-Token-Error"),
            "有设备令牌时不得同时带降级头"
        );
        for key in NO_AUTH_HEADERS {
            assert_eq!(
                headers.get(key).map(String::as_str),
                Some("true"),
                "未授权登录请求缺少 {key}"
            );
        }
        for key in TRACE_HEADERS {
            assert!(
                headers.get(key).is_some_and(|value| !value.is_empty()),
                "登录请求缺少 trace 头 {key}"
            );
        }
    }

    #[test]
    fn login_headers_without_device_token_degrade_only_on_cn() {
        for token in [None, Some(""), Some("   ")] {
            let headers = login_headers_with_device(WbVariant::Cn, false, token);
            assert!(
                !headers.contains_key("X-Device-Token"),
                "无设备令牌不得带空的 X-Device-Token"
            );
            assert_eq!(
                headers.get("X-Device-Token-Error").map(String::as_str),
                Some("TURING_UNAVAILABLE")
            );
        }

        // 国际版不带任何设备令牌头（即使传了令牌）。
        let ai = login_headers_with_device(WbVariant::Ai, false, Some("v3:device-token"));
        assert!(!ai.contains_key("X-Device-Token"));
        assert!(!ai.contains_key("X-Device-Token-Error"));
        assert_eq!(
            ai.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.ai")
        );
        assert!(ai
            .get("User-Agent")
            .is_some_and(|user_agent| user_agent.starts_with("workbuddy-ai/")));
    }

    #[test]
    fn login_headers_only_mark_x_no_headers_when_unauthorized() {
        let authorized = login_headers_with_device(WbVariant::Cn, true, Some("v3:device-token"));
        for key in NO_AUTH_HEADERS {
            assert!(
                !authorized.contains_key(key),
                "已授权请求不得带 {key}"
            );
        }
        let unauthorized = login_headers_with_device(WbVariant::Cn, false, Some("v3:device-token"));
        for key in NO_AUTH_HEADERS {
            assert!(unauthorized.contains_key(key), "未授权请求必须带 {key}");
        }
        // 两个档位未授权时都带 5 个 X-No-*。
        let unauthorized_ai = login_headers_with_device(WbVariant::Ai, false, None);
        for key in NO_AUTH_HEADERS {
            assert!(unauthorized_ai.contains_key(key), "国际版未授权请求必须带 {key}");
        }
    }

    /// 真机冒烟：只验证官方 `/auth/state` 接受新的身份头并返回 state（不扫码、
    /// 不换 token、不入库）。默认忽略，需要时手动跑：
    /// `cargo test -p wb-switch-core --lib oauth::tests::oauth_start_accepts_official_headers -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn oauth_start_accepts_official_headers() {
        let started = oauth_start(WbVariant::Cn).await.expect("auth/state 应返回 state");
        assert!(
            started
                .get("loginId")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty()),
            "loginId 不能为空"
        );
        assert!(
            started
                .get("verificationUri")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty()),
            "verificationUri 不能为空"
        );
    }
}
