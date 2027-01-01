//! Token 刷新与保活。
//!
//! 对照 server.py `refresh_account_token` / `ensure_fresh_token` /
//! `run_keepalive_cycle`。
//!
//! 关键安全约束（v0.1.93）：
//! - 刷新前先看 WorkBuddy live 认证文件：同 uid 已有更新一代凭据时直接回填账号库，
//!   绝不拿账号库旧 refresh token 去 POST（上游会因为旧代重放吊销整个 token family）；
//! - 失败分级：只有明确的吊销语义才标 `needs_relogin`，断网/429/5xx/网关 HTML 只记
//!   临时失败冷却，避免健康账号被永久标死；
//! - 自动刷新/保活有 20 小时最小间隔与 15 分钟 tick + 跨进程轮次冷却，避免多进程打爆刷新。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use crate::modules::account::{
    build_auth_headers, credentials_marker, get_str, has_dual_credentials,
    has_plaintext_credentials, is_envelope, is_envelope_value, load_accounts, secret_value,
    upsert_account, variant_of,
};
use crate::modules::auth_file::{auth_file_path, is_logged_out_path};
use crate::modules::config::{
    atomic_write, http_request, load_checkin_config, norm_ts, now_ms, store_dir, RunFlagGuard,
};
use crate::modules::variant::WbVariant;
use crate::modules::{device_token, official};

static KEEPALIVE_RUNNING: AtomicBool = AtomicBool::new(false);

/// 自动刷新最小间隔：20 小时内刚刷过且 token 未过期就不再轮换（手动刷新不受限）。
pub const MIN_AUTO_REFRESH_INTERVAL_MS: i64 = 20 * 3600 * 1000;
/// 临时失败冷却：断网/网关 5xx/429 等，30 分钟内不再打同一个账号。
pub const TEMP_FAILURE_COOLDOWN_MS: i64 = 30 * 60 * 1000;
/// 跨进程保活轮次冷却：独立进程共享 `<store_dir>/keepalive-state.json`。
pub const KEEPALIVE_CYCLE_COOLDOWN_MS: i64 = 10 * 60 * 1000;
/// `keepalive_days <= 0` 时的默认保活窗口（7 天）。
pub const KEEPALIVE_DEFAULT_DAYS: i64 = 7;
/// 用户更小阈值之外仍要覆盖的硬下限（3 天）；用户配置更小时取用户配置。
const KEEPALIVE_MIN_DAYS: i64 = 3;
const DAY_MS: i64 = 24 * 3600 * 1000;

/// 账号库写入失败的可观测标记（只存在于返回对象，绝不落盘）。
///
/// 与 `refresh_error`（本地锁失败/临时失败的瞬态语义）严格区分：写盘失败是另一类故障，
/// 复用 `refresh_error` 会让保活错误文案盖掉真正的 `needs_relogin_reason`，
/// 也会把「健康账号因本地锁没刷新」与「刷新成功但没保存」混成同一个信号。
const PERSIST_ERROR_KEY: &str = "persist_error";

/// 瞬态诊断字段：只允许存在于本次返回对象，落盘前必须剥掉。
const TRANSIENT_REFRESH_KEYS: [&str; 4] = [
    "refresh_error",
    "refresh_outcome",
    "refresh_skipped",
    PERSIST_ERROR_KEY,
];

/// 账号库中「刷新失败/失效」持久化标记：新凭据成功落库或回填时必须一起清除。
const REFRESH_FAILURE_KEYS: [&str; 5] = [
    "needs_relogin",
    "needs_relogin_reason",
    "session_revoked",
    "refresh_failed_at",
    "refresh_failed_reason",
];

// ---------------------------------------------------------------------------
// 刷新结果落盘：I/O 边界 + 失败可观测策略
// ---------------------------------------------------------------------------

/// 落盘前剥掉瞬态诊断字段（绝不让它们进账号库）。
fn strip_transient_refresh_fields(account: &mut Value) {
    if let Some(map) = account.as_object_mut() {
        for key in TRANSIENT_REFRESH_KEYS {
            map.remove(key);
        }
    }
}

/// 唯一写入接缝：落盘前剥掉瞬态诊断字段（绝不让它进账号库），写失败时记
/// error.log + stderr 做可观测上报，再把 Result 原样交给纯策略折叠。
///
/// 5 个调用点全部收敛到这里，避免「上报」逻辑散落复制。
fn persist_refresh_account(account: &mut Value) -> std::io::Result<()> {
    strip_transient_refresh_fields(account);
    let result = upsert_account(account);
    if let Err(error) = &result {
        let message = format!("刷新结果写入账号库失败（本次变更未持久化）: {error}");
        crate::modules::error_log::record("backend", "刷新结果落盘失败", &message);
        eprintln!("[refresh] {message}");
    }
    result
}

/// 纯策略（可测接缝）：把写盘结果折叠进返回对象。
///
/// - `Ok`：清除历史瞬态标记，原样返回（正常路径逐字段不变）；
/// - `Err`：打上 `persist_error` 让保活报告判 failed（不再假绿 `"ok"`），
///   并**保留**调用方已设的 `needs_relogin`，绝不因写失败把它抹掉。
///
/// 标记只在返回对象里，`persist_refresh_account` 已在写盘前把它剥掉，
/// 因此永远不会落盘污染下个周期的账号库。
fn fold_persist_outcome(mut account: Value, result: std::io::Result<()>) -> Value {
    let Some(map) = account.as_object_mut() else {
        return account;
    };
    match result {
        Ok(()) => {
            map.remove(PERSIST_ERROR_KEY);
        }
        Err(error) => {
            map.insert(
                PERSIST_ERROR_KEY.to_string(),
                json!(format!("账号库写入失败（本次刷新结果未持久化）: {error}")),
            );
        }
    }
    account
}

/// 纯策略（可测接缝）：从刷新返回对象生成保活报告。
///
/// 写盘失败（`persist_error`）与 `needs_relogin` / `refresh_error` 并列为失败信号，
/// 保证「刷新成功但没落盘」不再被报告成 `"ok"`。错误文案按根因优先级拼接，
/// 正常成功 / 失败 / 本地锁失败三条路径的输出与改造前逐字一致。
fn keepalive_outcome(fresh: &Value) -> (&'static str, Option<String>) {
    let failed = fresh.get("needs_relogin").and_then(Value::as_bool) == Some(true)
        || fresh.get("refresh_error").is_some()
        || fresh.get(PERSIST_ERROR_KEY).is_some();
    if !failed {
        return ("ok", None);
    }
    let reason = [
        fresh.get("refresh_error"),
        fresh.get("needs_relogin_reason"),
        fresh.get(PERSIST_ERROR_KEY),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .collect::<Vec<_>>()
    .join("; ");
    ("failed", (!reason.is_empty()).then_some(reason))
}

/// 保活报告条目：失败信号保持 `"failed"`，`skipped_*` 单独标 `"skipped"` 并带上 outcome，
/// 其余（refreshed / adopted）为 `"ok"`。
fn keepalive_report_entry(fresh: &Value) -> Value {
    let (base_status, error) = keepalive_outcome(fresh);
    let outcome = fresh.get("refresh_outcome").and_then(Value::as_str);
    let status = if base_status == "failed" {
        "failed"
    } else if outcome.is_some_and(|value| value.starts_with("skipped_")) {
        "skipped"
    } else {
        base_status
    };
    json!({
        "email": crate::modules::account::account_display_name(fresh),
        "status": status,
        "error": error,
        "outcome": outcome,
    })
}

// ---------------------------------------------------------------------------
// 失败分级：吊销 vs 临时故障
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshFailure {
    /// 凭据被上游吊销/重放判定：只能重新登录。
    Revoked,
    /// 断网、限流、网关异常：保留账号，短冷却后可重试。
    Temporary,
}

fn resp_code_value(resp: &Value) -> Option<i64> {
    let raw = resp.get("code")?;
    raw.as_i64()
        .or_else(|| raw.as_str()?.trim().parse::<i64>().ok())
}

fn resp_http_status(resp: &Value) -> Option<i64> {
    let raw = resp.get("http_status")?;
    raw.as_i64()
        .or_else(|| raw.as_str()?.trim().parse::<i64>().ok())
}

fn response_message(resp: &Value) -> &str {
    resp.get("message")
        .or_else(|| resp.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// 把刷新响应分级。网关 HTML 401 与业务 JSON 401 都必须区分开：
/// 前者是临时故障，后者才可能意味着 refresh token 被吊销；
/// 例外：APISIX 会话吊销会返回 401 HTML + `WWW-Authenticate: Bearer … error="invalid_token"`，
/// config 层已把这种响应标成 `auth_invalid_token`，按吊销而非临时故障处理。
fn classify_refresh_failure(resp: &Value) -> RefreshFailure {
    let code = resp_code_value(resp);
    let http_status = resp_http_status(resp);
    let message = response_message(resp);
    let lower = message.to_ascii_lowercase();
    // 带 Bearer invalid/expired_token 响应头的网关 401 HTML 是上游已吊销会话，
    // 必须先于 `html_response` 的临时故障分支判定，避免把吊销误当抖动反复重试。
    if resp.get("auth_invalid_token").and_then(Value::as_bool) == Some(true) {
        return RefreshFailure::Revoked;
    }
    let html_response = resp.get("html_response").and_then(Value::as_bool) == Some(true);
    if html_response
        || message.contains("服务端返回 HTML 错误页")
        || message.trim_start().starts_with('<')
        || lower.contains("<html")
    {
        return RefreshFailure::Temporary;
    }
    if code == Some(12153) {
        return RefreshFailure::Revoked;
    }
    if code == Some(-1) {
        return RefreshFailure::Temporary;
    }
    if code == Some(429)
        || http_status == Some(429)
        || code.is_some_and(|value| (500..=599).contains(&value))
        || http_status.is_some_and(|value| (500..=599).contains(&value))
    {
        return RefreshFailure::Temporary;
    }
    if matches!(code, Some(401) | Some(403)) || matches!(http_status, Some(401) | Some(403)) {
        return RefreshFailure::Revoked;
    }
    if [
        "invalid_grant",
        "refresh token revoked",
        "revoked",
        "required client",
        "invalid refresh token",
        "吊销",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return RefreshFailure::Revoked;
    }
    // 未知业务码 / 缺失 code / 其它传输语义：按临时故障处理，不把健康账号标死。
    RefreshFailure::Temporary
}

/// 从旧版失败文案 `刷新失败(code=<数字>): …` 精确解析业务码。
///
/// 只认前缀里的完整数字 token（不接受文案中间的 `code=` 子串），
/// 格式不符一律 `None`，避免把未知文案误判成临时故障。
fn legacy_refresh_failure_code(reason: &str) -> Option<i64> {
    let rest = reason.strip_prefix("刷新失败(code=")?;
    let (raw, _) = rest.split_once(')')?;
    let raw = raw.trim();
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok()
}

/// 旧版（≤0.1.92）把临时故障误标成 `needs_relogin=true` 的历史记录。
///
/// 只有明确是临时故障文案才迁移清除（让账号恢复刷新/保活）；任何吊销/失效语义、
/// JSON 401/403、未知业务码、缺少 refresh token 一律保持原标记。
fn is_legacy_transient_relogin(account: &Value) -> bool {
    if account.get("needs_relogin").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let reason = account
        .get("needs_relogin_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = reason.to_ascii_lowercase();
    // 明确吊销 / 失效语义：永不迁移（含文案里出现 12153 或业务码 12153 的样本）。
    if [
        "12153",
        "invalid_grant",
        "revoked",
        "invalid refresh token",
        "required client",
        "吊销",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return false;
    }
    // 成功状态却缺 accessToken：旧版误标，属临时故障。
    if reason.contains("刷新响应缺少 accessToken") {
        return true;
    }
    // 网关 HTML 错误页（含 HTML 401）：临时故障，先于 code=401/403 判定。
    if reason.contains("服务端返回 HTML 错误页") || lower.contains("<html") {
        return true;
    }
    // 业务 JSON 401/403、未知码（含 400）、缺 refresh token 文案等：不迁移。
    legacy_refresh_failure_code(reason).is_some_and(|code| {
        code == -1 || code == 429 || (500..=599).contains(&code) || code == 10085
    })
}

/// `access_token` 或 `refresh_token` 是 WorkBuddy 5.6+ 加密信封对象。
fn has_envelope_credentials(account: &Value) -> bool {
    is_envelope(account, "access_token") || is_envelope(account, "refresh_token")
}

// ---------------------------------------------------------------------------
// live 认证文件读取与回填
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum LiveAuthState {
    /// 文件不存在或存在官方退出标记（`.logged-out`）。
    Missing,
    /// 文件存在但读取/解析失败：刷新必须保守跳过，避免误用旧凭据。
    Unreadable,
    Present(Value),
}

#[derive(Debug, Clone, PartialEq)]
struct LiveCredentials {
    uid: String,
    access_token: Value,
    refresh_token: Option<Value>,
    expires_at: Option<i64>,
    refresh_expires_at: Option<i64>,
    last_refresh_time: Option<i64>,
}

fn live_auth_state_at(path: &Path) -> LiveAuthState {
    if is_logged_out_path(path) || !path.exists() {
        return LiveAuthState::Missing;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => LiveAuthState::Present(value),
            Err(_) => LiveAuthState::Unreadable,
        },
        Err(_) => LiveAuthState::Unreadable,
    }
}

fn read_live_credentials(root: &Value) -> Option<LiveCredentials> {
    let uid = root
        .get("account")
        .and_then(|account| get_str(account, "uid"))
        .or_else(|| get_str(root, "uid"))?;
    let auth = root.get("auth")?;
    let access_token =
        secret_value(auth, "accessToken").or_else(|| secret_value(auth, "access_token"))?;
    let refresh_token =
        secret_value(auth, "refreshToken").or_else(|| secret_value(auth, "refresh_token"));
    let first_ts = |keys: &[&str]| keys.iter().find_map(|key| norm_ts(auth.get(*key)));
    Some(LiveCredentials {
        uid,
        access_token,
        refresh_token,
        expires_at: first_ts(&["expiresAt", "expires_at"]),
        refresh_expires_at: first_ts(&["refreshExpiresAt", "refresh_expires_at"]),
        last_refresh_time: first_ts(&["lastRefreshTime", "last_refresh_time"]),
    })
}

/// 账号库 `expiresAt`（毫秒；容忍数字/字符串/秒级）。
fn account_expires_at(account: &Value) -> Option<i64> {
    norm_ts(account.get("expiresAt"))
}

/// 账号库刷新标记 = `max(refreshedAt, auth_raw.auth.lastRefreshTime)`（归一化毫秒）。
///
/// 直接复用 `account::credentials_marker`：桌面快照与 API 明文比代次必须同一口径。
fn store_refresh_marker(account: &Value) -> Option<i64> {
    credentials_marker(account)
}

/// live 是否存在「严格更新」的证据（同 uid 且非空，时间/过期任一更大）。
fn live_is_newer(account: &Value, live: &LiveCredentials) -> bool {
    let account_uid = get_str(account, "uid").unwrap_or_default();
    if account_uid.is_empty() || live.uid.is_empty() || account_uid != live.uid {
        return false;
    }
    // 双侧证据：账号库没有刷新标记（OAuth/扫码账号）时无法证明 live 更新，
    // 直接判否——否则 live 的正 lastRefreshTime 会恒骗过「更新」判定，
    // 用旧凭据覆盖刚扫码的新凭据并清掉 needs_relogin。
    let Some(store_marker) = store_refresh_marker(account) else {
        return false;
    };
    let newer_refresh = live
        .last_refresh_time
        .is_some_and(|timestamp| timestamp > store_marker);
    // 任一侧缺失都不算新：避免拿「没有证据」当更新覆盖账号库。
    let newer_expires = match (live.expires_at, account_expires_at(account)) {
        (Some(live_exp), Some(store_exp)) => live_exp > store_exp,
        _ => false,
    };
    newer_refresh || newer_expires
}

/// 双凭据账号的 live 信封是否比「客户端快照族」更新：基准 = `desktop_credentials`。
///
/// 与 [`live_is_newer`] 同一把尺子（uid 校验、lastRefreshTime / expiresAt 双侧证据），
/// 只是基准换成客户端快照族的代次标记——工具明文族的标记与本族无关，拿它当基准会
/// 让工具刷新（明文更新）把客户端轮换出的新一代信封误判成陈旧。
fn live_is_newer_than_desktop(account: &Value, live: &LiveCredentials) -> bool {
    let account_uid = get_str(account, "uid").unwrap_or_default();
    if account_uid.is_empty() || live.uid.is_empty() || account_uid != live.uid {
        return false;
    }
    let snapshot = account.get("desktop_credentials");
    // 快照没有有效代次标记 → 无法证明 live 更新，直接判否。
    let Some(store_marker) = snapshot.and_then(credentials_marker) else {
        return false;
    };
    let newer_refresh = live
        .last_refresh_time
        .is_some_and(|timestamp| timestamp > store_marker);
    let newer_expires = match (
        live.expires_at,
        snapshot.and_then(|snapshot| norm_ts(snapshot.get("expiresAt"))),
    ) {
        (Some(live_exp), Some(store_exp)) => live_exp > store_exp,
        _ => false,
    };
    newer_refresh || newer_expires
}

/// 同 uid 的 live 是否「客户端占用」从而阻塞工具刷新。
///
/// 双凭据 + 客户端信封 live：客户端在它自己的信封族里轮换，工具走自己独立的明文族，
/// 占用不阻塞工具刷新（只把客户端最新一代落进快照）。其余情况沿用单持有者语义。
fn client_live_blocks_tool_refresh(account: &Value, live_is_enveloped: bool) -> bool {
    !(has_dual_credentials(account) && live_is_enveloped)
}

/// adopt / 刷新第 2 步的 live 更新基准：双凭据 + 客户端信封 live 时取客户端快照族，
/// 其余（单持有者，或双凭据但 live 是明文）沿用原有 [`live_is_newer`]。
fn live_is_newer_for_adopt(account: &Value, live: &LiveCredentials) -> bool {
    if has_dual_credentials(account) && live_credentials_are_enveloped(live) {
        live_is_newer_than_desktop(account, live)
    } else {
        live_is_newer(account, live)
    }
}

/// live 凭据是否携带加密信封（access_token 或 refresh_token 任一为信封对象）。
fn live_credentials_are_enveloped(creds: &LiveCredentials) -> bool {
    is_envelope_value(&creds.access_token)
        || creds
            .refresh_token
            .as_ref()
            .is_some_and(is_envelope_value)
}

/// 从 live 认证文件构造 `desktop_credentials` 快照（供切号写 live 取最新一代）。
fn desktop_snapshot_from_live(live_root: &Value, creds: &LiveCredentials) -> Value {
    let mut snapshot = serde_json::Map::new();
    snapshot.insert("access_token".to_string(), creds.access_token.clone());
    if let Some(refresh_token) = &creds.refresh_token {
        snapshot.insert("refresh_token".to_string(), refresh_token.clone());
    }
    if let Some(expires_at) = creds.expires_at {
        snapshot.insert("expiresAt".to_string(), json!(expires_at));
    }
    if let Some(refresh_expires_at) = creds.refresh_expires_at {
        snapshot.insert("refreshExpiresAt".to_string(), json!(refresh_expires_at));
    }
    // 只认正的刷新时间：0/缺失不是有效刷新标记，不得写进快照。
    if let Some(last_refresh_time) = creds.last_refresh_time.filter(|timestamp| *timestamp > 0) {
        snapshot.insert("refreshedAt".to_string(), json!(last_refresh_time));
    }
    let token_type = live_root
        .get("auth")
        .and_then(|auth| get_str(auth, "tokenType"))
        .unwrap_or_else(|| "Bearer".to_string());
    snapshot.insert("token_type".to_string(), Value::String(token_type));
    // auth_raw 保留 live 原根：导出时作为 auth 源，保住客户端认识的字段。
    snapshot.insert("auth_raw".to_string(), live_root.clone());
    Value::Object(snapshot)
}

/// live 是信封且账号库桌面快照已覆盖同一代（快照标记 >= live 刷新时间）→ true。
///
/// 用于避免每个保活周期 / 每次切号都重复写同一份快照；live 无刷新时间时不跳过。
fn desktop_snapshot_covers_live(account: &Value, live: &LiveCredentials) -> bool {
    if !live_credentials_are_enveloped(live) {
        return false;
    }
    let Some(live_marker) = live.last_refresh_time else {
        return false;
    };
    account
        .get("desktop_credentials")
        .and_then(credentials_marker)
        .is_some_and(|snapshot_marker| snapshot_marker >= live_marker)
}

/// 用 live 凭据回填账号记录。
///
/// - 桌面信封 + 账号仍有明文 API 凭据：只写 `desktop_credentials` 快照并返回，
///   不改 API 字段、不清失效标记——信封永不覆盖明文，否则签到/积分等失效；
///   双凭据账号（工具明文族 + 客户端快照族并行）走的就是这条，双凭据标记保留；
/// - 其余情况沿用 API 回填（token/过期/刷新时间/auth_raw/profile_raw 并清失效标记）；
///   live 明文即最新一代，回填后移除旧桌面快照（双凭据账号连带移除双凭据标记，
///   两族回到同一明文族）。
fn apply_live_credentials(account: &mut Value, live_root: &Value, creds: &LiveCredentials) {
    let dual = has_dual_credentials(account);
    let live_is_envelope = live_credentials_are_enveloped(creds);
    if live_is_envelope && has_plaintext_credentials(account) {
        // 旧快照保护：新快照无有效标记不得顶掉有标记的旧快照，且只有
        // 「不旧于旧快照」（new >= old）才覆盖，避免陈旧 live 倒灌回旧一代。
        let snapshot = desktop_snapshot_from_live(live_root, creds);
        let old_marker = account
            .get("desktop_credentials")
            .and_then(credentials_marker);
        let new_marker = credentials_marker(&snapshot);
        let replace_snapshot = match old_marker {
            None => true,
            Some(old) => new_marker.is_some_and(|new| new >= old),
        };
        if replace_snapshot {
            if let Some(map) = account.as_object_mut() {
                map.insert("desktop_credentials".to_string(), snapshot);
            }
        }
        return;
    }
    let Some(map) = account.as_object_mut() else {
        return;
    };
    map.insert("access_token".to_string(), creds.access_token.clone());
    if let Some(refresh_token) = &creds.refresh_token {
        map.insert("refresh_token".to_string(), refresh_token.clone());
    }
    if let Some(expires_at) = creds.expires_at {
        map.insert("expiresAt".to_string(), json!(expires_at));
    }
    if let Some(refresh_expires_at) = creds.refresh_expires_at {
        map.insert("refreshExpiresAt".to_string(), json!(refresh_expires_at));
    }
    // 只认正的刷新时间：0/缺失不是有效刷新标记，不得写进 refreshedAt。
    if let Some(last_refresh_time) = creds.last_refresh_time.filter(|timestamp| *timestamp > 0) {
        map.insert("refreshedAt".to_string(), json!(last_refresh_time));
    }
    map.insert("auth_raw".to_string(), live_root.clone());
    let mut profile = map
        .get("profile_raw")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(live_account) = live_root.get("account").and_then(Value::as_object) {
        // live 官方字段覆盖，账号库已有但 live 未提供的本地字段保留。
        for (key, value) in live_account {
            profile.insert(key.clone(), value.clone());
        }
    }
    if !profile.is_empty() {
        map.insert("profile_raw".to_string(), Value::Object(profile));
    }
    for key in REFRESH_FAILURE_KEYS {
        map.remove(key);
    }
    if !live_is_envelope {
        if dual {
            // 双凭据账号收到明文 live：客户端/工具已回到同一明文族，回退单持有者语义
            // （强制作废快照，不看快照标记是否更新——另一族已无存在的意义）。
            map.remove("desktop_credentials");
            map.remove("dual_credentials");
        } else {
            // live 明文即最新一代：仅当旧桌面快照不更新（无快照，或 old <= live）才作废；
            // live 缺刷新标记或比旧快照还旧时保留旧快照，不让缺标记的 live 抹掉新一代桌面凭据。
            let old_marker = map.get("desktop_credentials").and_then(credentials_marker);
            let live_marker = creds.last_refresh_time.filter(|timestamp| *timestamp > 0);
            let drop_snapshot = match old_marker {
                None => true,
                Some(old) => live_marker.is_some_and(|live| old <= live),
            };
            if drop_snapshot {
                map.remove("desktop_credentials");
            }
        }
    }
}

/// 工具刷新成功落盘前的客户端快照清理策略。
///
/// - 单持有者：工具刷出的明文是最新一代，旧客户端桌面快照随之作废；
/// - 双凭据：两族独立，工具刷新只替换工具明文族，客户端快照族与双凭据标记原样保留。
fn clear_snapshot_after_tool_refresh(account: &mut Value) {
    if has_dual_credentials(account) {
        return;
    }
    if let Some(map) = account.as_object_mut() {
        map.remove("desktop_credentials");
    }
}

/// 刷新成功但响应没有任何新过期时间时处理旧 `expiresAt`：
/// 旧值已过期则移除，避免陈旧过期时间让 `should_skip_recent_refresh` 恒放行，
/// 使自动刷新每轮都轮换 token；旧值未过期则原样保留。
fn clear_expired_expires_at_without_new_expiry(account: &mut Value, now: i64) {
    if account_expires_at(account).is_some_and(|expires_at| expires_at <= now) {
        if let Some(map) = account.as_object_mut() {
            map.remove("expiresAt");
        }
    }
}

// ---------------------------------------------------------------------------
// 最小刷新间隔 / 保活阈值 / 跨进程轮次冷却
// ---------------------------------------------------------------------------

/// 自动刷新是否应因「最近刚刷过」而跳过。
///
/// 已过期（`expiresAt <= now`）必须放行刷新；否则刷新标记在 20 小时内就跳过。
fn should_skip_recent_refresh(account: &Value, now: i64) -> bool {
    if let Some(expires_at) = account_expires_at(account) {
        if expires_at <= now {
            return false;
        }
    }
    let Some(marker) = store_refresh_marker(account) else {
        return false;
    };
    let elapsed = now.saturating_sub(marker);
    (0..MIN_AUTO_REFRESH_INTERVAL_MS).contains(&elapsed)
}

/// 自动刷新是否应跳过（纯策略，便于单测）：先看临时失败冷却，再看 20h 最小间隔。
///
/// 冷却优先于其它判断：临时失败期间即使账号已过期也绝不重试上游，
/// 避免把一次网关抖动放大成反复请求。
fn auto_refresh_skip_reason(account: &Value, now: i64) -> Option<&'static str> {
    if in_temp_failure_cooldown(account, now) {
        return Some("skipped_temp_cooldown");
    }
    if should_skip_recent_refresh(account, now) {
        return Some("skipped_recent");
    }
    None
}

/// 保活阈值：min(用户窗口, 寿命的 25%)，但不低于 min(用户窗口, 3 天)。
fn keepalive_threshold_ms(account: &Value, keep_days: i64) -> i64 {
    let days = if keep_days > 0 {
        keep_days
    } else {
        KEEPALIVE_DEFAULT_DAYS
    };
    let by_days = days * DAY_MS;
    let by_lifetime = match (account_expires_at(account), store_refresh_marker(account)) {
        (Some(expires_at), Some(refreshed_at)) => {
            let lifetime = expires_at - refreshed_at;
            (lifetime > 0).then(|| lifetime * 25 / 100)
        }
        _ => None,
    };
    let threshold = by_lifetime
        .map(|lifetime_threshold| lifetime_threshold.min(by_days))
        .unwrap_or(by_days);
    threshold.max(by_days.min(KEEPALIVE_MIN_DAYS * DAY_MS))
}

fn keepalive_due(account: &Value, keep_days: i64, now: i64) -> bool {
    let Some(expires_at) = account_expires_at(account) else {
        return true;
    };
    if now >= expires_at {
        return true;
    }
    expires_at - now < keepalive_threshold_ms(account, keep_days)
}

fn in_temp_failure_cooldown(account: &Value, now: i64) -> bool {
    let Some(failed_at) = account.get("refresh_failed_at").and_then(Value::as_i64) else {
        return false;
    };
    let elapsed = now.saturating_sub(failed_at);
    (0..TEMP_FAILURE_COOLDOWN_MS).contains(&elapsed)
}

/// 跨进程轮次是否仍在冷却窗口：参照点取 >0 的较小者（finished=0 表进行中，
/// 参考 started）；参照点在未来按 recent 处理（时钟回拨时宁可少刷一次）。
fn cycle_is_recent(started_at: i64, finished_at: i64, now: i64, cooldown: i64) -> bool {
    let reference = match (started_at > 0, finished_at > 0) {
        (true, true) => started_at.min(finished_at),
        (true, false) => started_at,
        (false, true) => finished_at,
        (false, false) => return false,
    };
    if reference > now {
        return true;
    }
    now - reference < cooldown
}

fn keepalive_state_path() -> std::path::PathBuf {
    store_dir().join("keepalive-state.json")
}

fn keepalive_state_recent_at(path: &Path, now: i64, cooldown: i64) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(cycle) = value.get("lastCycle").and_then(Value::as_object) else {
        return false;
    };
    let started_at = cycle
        .get("startedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let finished_at = cycle
        .get("finishedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    cycle_is_recent(started_at, finished_at, now, cooldown)
}

fn save_keepalive_state_at(path: &Path, started_at: i64, finished_at: i64, processed: usize) {
    let content = serde_json::to_string_pretty(&json!({
        "version": 1,
        "lastCycle": {
            "startedAt": started_at,
            "finishedAt": finished_at,
            "processed": processed,
        }
    }))
    .unwrap_or_default();
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write(path, &content)
    };
    if let Err(error) = write() {
        eprintln!("[refresh] 写入保活状态失败（{}）：{error}", path.display());
    }
}

// ---------------------------------------------------------------------------
// 刷新请求构造
// ---------------------------------------------------------------------------

/// 刷新接口 URL：域名与路径前缀都按账号自身档位选（缺档位字段 → 国内版，零回归）。
fn refresh_url(account: &Value) -> String {
    let variant = crate::modules::account::variant_of(account);
    format!(
        "{}{}/auth/token/refresh",
        variant.api_endpoint(),
        variant.api_prefix()
    )
}

/// 构造刷新请求头：鉴权头 + 官方桌面端身份头（纯函数，便于单测固定口径）。
///
/// 上游在刷新链路上同样按 UA / Origin / 刷新来源头判渠道：此前只带
/// `Authorization + X-Refresh-Token + X-Auth-Refresh-Source: plugin`，UA 还是共享
/// 客户端的 Chrome，刷新虽能成功，但会话随后会被风控连同 refresh token 一起吊销
/// （`auth.session.revoked` → 首条消息 401 → `12153 invalid_grant`）。
///
/// 头族口径对齐官方桌面端 5.13.x：
/// - 三段式 UA（`official::desktop_user_agent`）、`Origin` / `Referer`、
///   `X-Requested-With: XMLHttpRequest`、`X-CodeBuddy-Request: 1`；
/// - `X-Auth-Refresh-Source`：Cn=`workbuddy`，Ai=`plugin`（缺了会被判成别的 client）；
/// - `Accept-Language`：Cn=`zh-CN`，Ai=`en-US`；`X-Domain` 账号未带时按档位补齐；
/// - OTel trace 头族（`traceparent` / `b3` / `X-B3-*` / `X-Trace-ID`）；
/// - Cn 的 Turing 设备令牌 `X-Device-Token`，取不到时降级为
///   `X-Device-Token-Error: TURING_UNAVAILABLE`（官方超时降级同形）；Ai 不带。
///
/// 账号没有 `access_token` 字符串时移除 `Authorization`，避免发空的 `Bearer`。
fn refresh_headers(
    account: &Value,
    refresh_token: &str,
    device_token: Option<&str>,
) -> HashMap<String, String> {
    let mut headers = build_auth_headers(account);
    if get_str(account, "access_token").is_none() {
        headers.remove("Authorization");
    }
    let variant = variant_of(account);
    let endpoint = variant.api_endpoint();
    headers.insert("X-Refresh-Token".to_string(), refresh_token.to_string());
    headers.insert(
        "Accept".to_string(),
        "application/json, text/plain, */*".to_string(),
    );
    headers.insert(
        "User-Agent".to_string(),
        official::desktop_user_agent(variant),
    );
    headers.insert("Origin".to_string(), endpoint.to_string());
    headers.insert("Referer".to_string(), format!("{endpoint}/"));
    headers.insert("X-Requested-With".to_string(), "XMLHttpRequest".to_string());
    headers.insert(
        "X-Auth-Refresh-Source".to_string(),
        if variant == WbVariant::Cn {
            "workbuddy"
        } else {
            "plugin"
        }
        .to_string(),
    );
    headers.insert("X-CodeBuddy-Request".to_string(), "1".to_string());
    headers.insert(
        "Accept-Language".to_string(),
        if variant == WbVariant::Cn {
            "zh-CN"
        } else {
            "en-US"
        }
        .to_string(),
    );
    headers
        .entry("X-Domain".to_string())
        .or_insert_with(|| official::api_domain(variant).to_string());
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
    for (key, value) in official::trace_headers() {
        headers.insert(key, value);
    }
    headers
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    Auto,
    Manual,
}

/// 把 live 认证文件里同 uid 且严格更新的凭据回填到账号库。
///
/// 双凭据账号 + 客户端信封 live 时，比较基准是账号的客户端快照族
/// （[`live_is_newer_than_desktop`]），工具明文族更新与否不影响客户端轮换的采纳。
/// 调用方必须持有 auth 事务锁（`switch_account` 已持有；保活循环在写入前获取），
/// 保持 `auth-state → accounts` 锁顺序。缺失/未变/失败一律静默返回 None。
pub fn adopt_live_credentials_to_store(variant: WbVariant) -> Option<String> {
    let LiveAuthState::Present(root) = live_auth_state_at(&auth_file_path(variant)) else {
        return None;
    };
    let live = read_live_credentials(&root)?;
    if live.uid.is_empty() {
        return None;
    }
    let mut account = load_accounts()
        .into_iter()
        .find(|acc| get_str(acc, "uid").as_deref() == Some(live.uid.as_str()))?;
    if !live_is_newer_for_adopt(&account, &live) {
        return None;
    }
    // 信封快照已覆盖同一代：不再重复写同一份快照（否则每轮保活/切号都无谓 upsert）。
    if desktop_snapshot_covers_live(&account, &live) {
        return None;
    }
    apply_live_credentials(&mut account, &root, &live);
    if let Err(error) = upsert_account(&account) {
        eprintln!(
            "[refresh] 回填客户端最新凭据失败（uid={}）：{error}",
            live.uid
        );
        return None;
    }
    Some(live.uid)
}

/// 刷新单账号 token（POST /v2/plugin/auth/token/refresh），自动模式。
///
/// 自动路径会先做 live 回填/活跃客户端跳过/信封跳过/needs_relogin 跳过/20h 最小间隔；
/// 手动入口请用 [`refresh_account_token_manual`]。
pub async fn refresh_account_token(account: Value) -> Value {
    refresh_account_token_with_mode(account, RefreshMode::Auto).await
}

/// 手动刷新：只跳过 20h 最小间隔（其余 live/信封/needs_relogin 守卫一致）。
pub async fn refresh_account_token_manual(account: Value) -> Value {
    refresh_account_token_with_mode(account, RefreshMode::Manual).await
}

async fn refresh_account_token_with_mode(mut account: Value, mode: RefreshMode) -> Value {
    // Cover the request and its persistence with the same cross-process lock as
    // switch_account's snapshot/export, including all early-return branches.
    let _guard =
        match crate::modules::auth_transaction::wait_auth(std::time::Duration::from_secs(30)).await
        {
            Ok(guard) => guard,
            Err(error) => {
                // A local lock failure must not persist needs_relogin on a healthy account.
                account["refresh_error"] = json!(error.to_string());
                account["refresh_outcome"] = json!("lock_unavailable");
                return account;
            }
        };
    // The caller may have queued an older snapshot while another refresh ran.
    let id = get_str(&account, "id").or_else(|| get_str(&account, "uid"));
    if let Some(latest) = id
        .as_deref()
        .and_then(crate::modules::account::find_account)
    {
        account = latest;
    }
    let previous_access_token = account
        .get("access_token")
        .and_then(|value| value.as_str())
        .map(str::to_string);

    // 1. live 文件存在但读不出来：不拿账号库旧凭据冒险刷新，也不改库。
    let variant = variant_of(&account);
    let live_state = live_auth_state_at(&auth_file_path(variant));
    if matches!(live_state, LiveAuthState::Unreadable) {
        account["refresh_outcome"] = json!("skipped_live_unreadable");
        return account;
    }

    // 2. live 与账号库同 uid：客户端可能已轮换（回填）或正在使用（跳过）。
    if let LiveAuthState::Present(root) = &live_state {
        if let Some(live) = read_live_credentials(root) {
            let account_uid = get_str(&account, "uid").unwrap_or_default();
            if !account_uid.is_empty() && account_uid == live.uid {
                let live_env = live_credentials_are_enveloped(&live);
                if client_live_blocks_tool_refresh(&account, live_env) {
                    if live_is_newer(&account, &live) {
                        // 信封快照已覆盖同一代：无需重复 adopt，按「活跃客户端占用」跳过。
                        if desktop_snapshot_covers_live(&account, &live) {
                            account["refresh_outcome"] = json!("skipped_active_client");
                            return account;
                        }
                        apply_live_credentials(&mut account, root, &live);
                        let result = persist_refresh_account(&mut account);
                        account = fold_persist_outcome(account, result);
                        account["refresh_outcome"] = json!("adopted");
                        account["refresh_skipped"] = json!("live_owner");
                        // 与成功刷新同一口径：Windows 下同步 CLI settings env。
                        if cfg!(windows) {
                            let _ = crate::modules::codebuddy_cli::sync_windows_env_for_account(
                                &account,
                                previous_access_token.as_deref(),
                            );
                        }
                        return account;
                    }
                    // 同 uid 且 live 不更新：官方客户端正在使用该账号，绝不抢着轮换。
                    account["refresh_outcome"] = json!("skipped_active_client");
                    return account;
                }
                // 双凭据 + 客户端信封 live：客户端在它自己的信封族里轮换。这里先把客户端
                // 最新一代落进快照，再继续往下走权威会话守卫——若信封族主导且可解，则不单独刷明文。
                if live_is_newer_than_desktop(&account, &live)
                    && !desktop_snapshot_covers_live(&account, &live)
                {
                    apply_live_credentials(&mut account, root, &live);
                    let result = persist_refresh_account(&mut account);
                    account = fold_persist_outcome(account, result);
                }
            }
        }
    }

    // 3. 信封凭据：官方客户端加密托管，不能当明文 POST；清理历史「缺少 refresh
    //    token」误标（5.6+ 信封曾被当空串标成 needs_relogin）。
    if has_envelope_credentials(&account) {
        let mislabeled = account.get("needs_relogin").and_then(Value::as_bool) == Some(true)
            && account
                .get("needs_relogin_reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| reason.contains("缺少 refresh token"));
        if mislabeled {
            if let Some(map) = account.as_object_mut() {
                map.remove("needs_relogin");
                map.remove("needs_relogin_reason");
            }
            let result = persist_refresh_account(&mut account);
            account = fold_persist_outcome(account, result);
        }
        account["refresh_outcome"] = json!("skipped_envelope");
        return account;
    }

    // 3.5 桌面快照比 API 明文更新：旧明文 RT 已被客户端轮换，发出去只会换来
    //     12153 吊销并误标 needs_relogin，这里直接跳过（切号写 live 会用快照）。
    if crate::modules::account::desktop_snapshot_is_newer(&account) {
        account["refresh_outcome"] = json!("skipped_desktop_snapshot");
        return account;
    }

    // 4. 已判定需要重新登录：不再发请求，避免对已吊销账号反复重试。
    //    旧版（≤0.1.92）把临时故障误标成 needs_relogin 的账号先一次性清标再继续。
    if account.get("needs_relogin").and_then(Value::as_bool) == Some(true) {
        if !is_legacy_transient_relogin(&account) {
            account["refresh_outcome"] = json!("skipped_needs_relogin");
            return account;
        }
        if let Some(map) = account.as_object_mut() {
            map.remove("needs_relogin");
            map.remove("needs_relogin_reason");
        }
        let result = persist_refresh_account(&mut account);
        account = fold_persist_outcome(account, result);
    }

    // 4.5 客户端信封主导（确实能解出客户端明文副本）且工具顶层明文 RT 非空：
    //     信封族已统一用于发请求，不再单独刷新顶层明文 RT（Manual 也不绕过）。
    //     用 client_backed_account 而非纯 marker 判断，确保信封解不出时回落现有明文守卫。
    if get_str(&account, "refresh_token").is_some()
        && crate::modules::at_rest::client_backed_account(&account)
            .await
            .is_some()
    {
        account["refresh_outcome"] = json!("skipped_desktop_snapshot");
        return account;
    }

    // 5. 非信封但缺少/空 refresh token：保持现行标记 needs_relogin。
    let rt = get_str(&account, "refresh_token").unwrap_or_default();
    if rt.is_empty() {
        account["needs_relogin"] = json!(true);
        account["needs_relogin_reason"] = json!("缺少 refresh token，无法刷新，需重新登录");
        let result = persist_refresh_account(&mut account);
        account = fold_persist_outcome(account, result);
        account["refresh_outcome"] = json!("missing_refresh_token");
        return account;
    }

    // 6. 自动路径跳过判定（临时失败冷却 + 20h 最小间隔；手动刷新不受此限）。
    if mode == RefreshMode::Auto {
        if let Some(reason) = auto_refresh_skip_reason(&account, now_ms()) {
            account["refresh_outcome"] = json!(reason);
            return account;
        }
    }

    // 官方刷新前会先取 Turing 设备令牌并挂到 `X-Device-Token`；取不到时官方也会
    // 降级继续刷新（`X-Device-Token-Error`），所以失败不阻断。
    let device_token = if variant == WbVariant::Cn {
        device_token::current().await
    } else {
        None
    };
    let headers = refresh_headers(&account, &rt, device_token.as_deref());
    // 刷新必须走账号自身档位的域名：把国际版 token 打到国内网关等于登录失效。
    let url = refresh_url(&account);
    let resp = http_request(&url, "POST", Some(json!({})), Some(&headers)).await;
    let code = resp_code_value(&resp).unwrap_or(-1);
    if code != 0 && code != 200 {
        let now = now_ms();
        let raw_message = response_message(&resp);
        let message = if raw_message.is_empty() {
            "未知错误"
        } else {
            raw_message
        };
        let reason = format!("刷新失败(code={code}): {message}");
        match classify_refresh_failure(&resp) {
            RefreshFailure::Revoked => {
                account["needs_relogin"] = json!(true);
                account["needs_relogin_reason"] = json!(reason);
                account["session_revoked"] = json!(true);
                account["refresh_failed_at"] = json!(now);
                account["refresh_failed_reason"] = json!(reason);
                let result = persist_refresh_account(&mut account);
                account = fold_persist_outcome(account, result);
                account["refresh_outcome"] = json!("revoked");
            }
            RefreshFailure::Temporary => {
                // 临时失败绝不写 needs_relogin；只记冷却时间与原因，瞬态 refresh_error
                // 只放在本次返回对象里（persist 前已剥离）。
                let temp_reason = format!("刷新暂时失败(code={code}): {message}");
                account["refresh_failed_at"] = json!(now);
                account["refresh_failed_reason"] = json!(temp_reason);
                let result = persist_refresh_account(&mut account);
                account = fold_persist_outcome(account, result);
                account["refresh_error"] = json!(temp_reason);
                account["refresh_outcome"] = json!("temporary_failure");
            }
        }
        return account;
    }

    let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
    let new_at =
        secret_value(&data, "accessToken").or_else(|| secret_value(&data, "access_token"));
    let Some(new_at) = new_at else {
        // 成功状态却缺 accessToken：按临时故障处理，不标 needs_relogin。
        let temp_reason = format!("刷新暂时失败(code={code}): 刷新响应缺少 accessToken");
        account["refresh_failed_at"] = json!(now_ms());
        account["refresh_failed_reason"] = json!(temp_reason);
        let result = persist_refresh_account(&mut account);
        account = fold_persist_outcome(account, result);
        account["refresh_error"] = json!(temp_reason);
        account["refresh_outcome"] = json!("temporary_failure");
        return account;
    };

    account["access_token"] = new_at;
    if let Some(new_rt) =
        secret_value(&data, "refreshToken").or_else(|| secret_value(&data, "refresh_token"))
    {
        account["refresh_token"] = new_rt;
    }
    // 官方接口只返回相对 expiresIn（秒），需换算为绝对时间戳
    let now = now_ms();
    let new_exp = norm_ts(data.get("expiresAt").or_else(|| data.get("expires_at")));
    let new_exp = match new_exp {
        Some(v) => Some(v),
        None => data
            .get("expiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now + e * 1000),
    };
    match new_exp {
        Some(v) => account["expiresAt"] = json!(v),
        // 响应无任何过期时间字段：旧过期戳必须清掉，否则 20h 最小间隔失效。
        None => clear_expired_expires_at_without_new_expiry(&mut account, now),
    }
    let fallback_rt_exp = norm_ts(
        account
            .get("auth_raw")
            .and_then(|a| a.get("refreshExpiresAt")),
    );
    let mut new_rt_exp = norm_ts(
        data.get("refreshExpiresAt")
            .or_else(|| data.get("refresh_expires_at")),
    );
    if new_rt_exp.is_none() {
        new_rt_exp = fallback_rt_exp;
    }
    let new_rt_exp = match new_rt_exp {
        Some(v) => Some(v),
        None => data
            .get("refreshExpiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now_ms() + e * 1000),
    };
    if let Some(v) = new_rt_exp {
        account["refreshExpiresAt"] = json!(v);
    }
    account["refreshedAt"] = json!(now_ms());
    if let Some(map) = account.as_object_mut() {
        for key in REFRESH_FAILURE_KEYS {
            map.remove(key);
        }
    }
    // 工具刷出的明文是最新一代：旧客户端桌面快照随之作废；双凭据账号保留客户端快照族。
    clear_snapshot_after_tool_refresh(&mut account);
    let result = persist_refresh_account(&mut account);
    account = fold_persist_outcome(account, result);
    account["refresh_outcome"] = json!("refreshed");
    // Windows 不执行 apiKeyHelper；当前 CLI 账号刷新后同步 settings env。
    // 同步失败不阻断 WorkBuddy 保活；状态接口会根据 settings 与账号库是否
    // 一致显示“待同步”，避免把认证配置错误混入账号数据。
    if cfg!(windows) {
        let _ = crate::modules::codebuddy_cli::sync_windows_env_for_account(
            &account,
            previous_access_token.as_deref(),
        );
    }
    account
}

/// 惰性刷新：expiresAt 缺失或剩余 < lazy_refresh_hours 则刷新。返回最新账号。
///
/// 需要重新登录、信封凭据、缺少非信封 refresh token 时原样返回（内部刷新守卫
/// 也会再拦一次，这里提前短路避免无意义加锁）。
pub async fn ensure_fresh_token(mut account: Value, cfg: &Value) -> Value {
    if (account.get("needs_relogin").and_then(Value::as_bool) == Some(true)
        && !is_legacy_transient_relogin(&account))
        || has_envelope_credentials(&account)
        || crate::modules::account::desktop_snapshot_is_newer(&account)
        || get_str(&account, "refresh_token").is_none()
    {
        return account;
    }
    let lazy_h = cfg
        .get("lazy_refresh_hours")
        .and_then(|v| v.as_i64())
        .unwrap_or(24);
    let exp = account.get("expiresAt").and_then(|v| v.as_i64());
    let stale = match exp {
        Some(e) => now_ms() >= e || e - now_ms() < lazy_h * 3600 * 1000,
        None => true,
    };
    if stale {
        // 信封主导且确实可解：不单独刷新顶层明文 RT，直接返回原账号；
        // 非信封主导或信封解不出时照常惰性刷新明文族。
        if crate::modules::at_rest::client_backed_account(&account)
            .await
            .is_some()
        {
            return account;
        }
        account = refresh_account_token(account).await;
    }
    account
}

/// 保活检查：由后台循环每 15 分钟调用一次，跨进程状态文件做 10 分钟轮次冷却。
///
/// 每轮先回填客户端 live 最新凭据（Cn/Ai 各一次），再按账号阈值（默认 7 天、
/// 寿命 25%、硬下限 3 天）与 30 分钟临时失败冷却决定是否刷新；`needs_relogin`
/// 与信封账号直接跳过，避免对已吊销/不可解凭据反复请求。
pub async fn run_keepalive_cycle() -> Value {
    let Some(_guard) = RunFlagGuard::try_acquire(&KEEPALIVE_RUNNING) else {
        return json!({"skipped": "already_running"});
    };
    // 跨进程轮次互斥：同机另一个进程（Rust 后端 / 另一实例）正在跑本轮时直接跳过，
    // 不等待、不阻断后续刷新；锁持有到本轮结束（Drop 自动释放）。
    let _cycle_lock = match crate::modules::session_link::try_lock_file(
        &store_dir().join("keepalive.lock"),
    ) {
        Ok(lock) => lock,
        Err(crate::modules::session_link::LockError::Busy) => {
            return json!({"skipped": "already_running"});
        }
        Err(crate::modules::session_link::LockError::Unavailable(_)) => {
            return json!({"skipped": "lock_unavailable"});
        }
    };
    let started_at = now_ms();
    let state_path = keepalive_state_path();
    if keepalive_state_recent_at(&state_path, started_at, KEEPALIVE_CYCLE_COOLDOWN_MS) {
        return json!({"skipped": "recent_cycle"});
    }
    // 先落 in-progress（finishedAt=0）：其他进程/崩溃重启在冷却窗内不会重复跑。
    save_keepalive_state_at(&state_path, started_at, 0, 0);
    // 回填 live 凭据必须持有 auth 事务锁（锁顺序 auth-state → accounts）：
    // 拿不到锁说明另一个进程正在切换/刷新，本轮直接跳过 adopt，绝不等待。
    // guard 在本块结束时 drop，不能带进下面会自己等锁的逐账号刷新循环。
    if let Ok(_auth_guard) = crate::modules::auth_transaction::try_auth() {
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let _ = adopt_live_credentials_to_store(variant);
        }
    }
    let cfg = load_checkin_config();
    let keep_days = cfg
        .get("keepalive_days")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let accounts = load_accounts();
    let total = accounts.len();
    let now = now_ms();
    let mut results: Vec<Value> = Vec::new();
    for mut acc in accounts {
        let email = crate::modules::account::account_display_name(&acc);
        if acc.get("needs_relogin").and_then(Value::as_bool) == Some(true) {
            if !is_legacy_transient_relogin(&acc) {
                results.push(json!({"email": email, "status": "skipped_needs_relogin"}));
                continue;
            }
            // 旧版临时故障误标：清标并落盘（即使本轮不 due 也要清掉）。
            if let Some(map) = acc.as_object_mut() {
                map.remove("needs_relogin");
                map.remove("needs_relogin_reason");
            }
            let result = persist_refresh_account(&mut acc);
            acc = fold_persist_outcome(acc, result);
        }
        if has_envelope_credentials(&acc) {
            results.push(json!({"email": email, "status": "skipped_envelope"}));
            continue;
        }
        // 桌面快照比 API 明文更新：旧明文 RT 已被客户端轮换，发了只会被吊销。
        if crate::modules::account::desktop_snapshot_is_newer(&acc) {
            results.push(json!({"email": email, "status": "skipped_desktop_snapshot"}));
            continue;
        }
        // 客户端信封主导且确实可解：跳过顶层明文 RT 保活（与发请求会话族保持一致）。
        if crate::modules::at_rest::client_backed_account(&acc)
            .await
            .is_some()
        {
            results.push(json!({"email": email, "status": "skipped_desktop_snapshot"}));
            continue;
        }
        if in_temp_failure_cooldown(&acc, now) {
            results.push(json!({"email": email, "status": "cooldown"}));
            continue;
        }
        if !keepalive_due(&acc, keep_days, now) {
            continue;
        }
        if get_str(&acc, "refresh_token").is_none() {
            acc["needs_relogin"] = json!(true);
            acc["needs_relogin_reason"] = json!("缺少 refresh token，无法保活，需重新登录");
            let result = persist_refresh_account(&mut acc);
            let acc = fold_persist_outcome(acc, result);
            let mut entry = json!({
                "email": crate::modules::account::account_display_name(&acc),
                "status": "missing_rt",
            });
            // 写盘失败时把可观测错误带进报告，绝不静默丢掉 needs_relogin 的落盘结果。
            if let Some(error) = acc.get(PERSIST_ERROR_KEY).and_then(Value::as_str) {
                entry["error"] = json!(error);
            }
            results.push(entry);
            continue;
        }
        let fresh = refresh_account_token(acc).await;
        results.push(keepalive_report_entry(&fresh));
    }
    save_keepalive_state_at(&state_path, started_at, now_ms(), results.len());
    json!({"checked": total, "refreshed": results})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // -----------------------------------------------------------------------
    // 失败分级
    // -----------------------------------------------------------------------

    #[test]
    fn classify_revoked_and_temporary_failures() {
        // 12153（invalid_grant）无论文案都是吊销。
        assert_eq!(
            classify_refresh_failure(&json!({"code": 12153, "message": "invalid_grant"})),
            RefreshFailure::Revoked
        );
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 12153,
                "message": "Session doesn't have required client",
                "http_status": 401
            })),
            RefreshFailure::Revoked
        );
        // 业务 JSON 401：吊销。
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 401,
                "message": "Unauthorized",
                "http_status": 401
            })),
            RefreshFailure::Revoked
        );
        // 缺失业务 code 但 HTTP 401：同样吊销（不因缺 code 当临时故障）。
        assert_eq!(
            classify_refresh_failure(&json!({"message": "Unauthorized", "http_status": 401})),
            RefreshFailure::Revoked
        );
        // 网关 HTML 401：临时故障（html_response 标记与文案两种来源）。
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 401,
                "message": "服务端返回 HTML 错误页：401 Authorization Required",
                "http_status": 401,
                "html_response": true
            })),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 401,
                "message": "服务端返回 HTML 错误页：401 Authorization Required",
                "http_status": 401
            })),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 401,
                "message": "<html><body>401</body></html>"
            })),
            RefreshFailure::Temporary
        );
        // 传输错误 / 限流 / 5xx：临时故障。
        assert_eq!(
            classify_refresh_failure(&json!({"code": -1, "message": "connection reset"})),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({"code": 429, "message": "rate limited"})),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({"http_status": 429, "code": 0, "message": ""})),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({"code": 503, "message": "upstream down"})),
            RefreshFailure::Temporary
        );
        // 未知业务码：临时故障，不把健康账号标死。
        assert_eq!(
            classify_refresh_failure(&json!({"code": 10085, "message": "gateway fingerprint"})),
            RefreshFailure::Temporary
        );
        assert_eq!(
            classify_refresh_failure(&json!({"code": 400, "message": "unknown"})),
            RefreshFailure::Temporary
        );
        // 文案里的吊销语义（HTTP 400 也是吊销）。
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 400,
                "message": "invalid_grant: refresh token revoked"
            })),
            RefreshFailure::Revoked
        );
        assert_eq!(
            classify_refresh_failure(&json!({
                "code": 400,
                "message": "更新失败：凭据已被吊销"
            })),
            RefreshFailure::Revoked
        );
    }

    /// APISIX 会话吊销响应（401 HTML + `WWW-Authenticate: Bearer … error="invalid_token"`）
    /// 在 config 层被标成 `auth_invalid_token`：刷新分级必须判吊销，而不是按 HTML 临时故障。
    #[test]
    fn html_401_with_bearer_invalid_token_classifies_as_revoked() {
        let revoked = json!({
            "code": 401,
            "message": "登录已失效，请重新登录（HTTP 401）",
            "http_status": 401,
            "html_response": true,
            "auth_invalid_token": true
        });
        assert_eq!(classify_refresh_failure(&revoked), RefreshFailure::Revoked);

        // 去掉 auth_invalid_token 标记：仍是网关 HTML 401 → 临时故障（锁住既有口径）。
        let mut gateway_html = revoked.clone();
        gateway_html
            .as_object_mut()
            .unwrap()
            .remove("auth_invalid_token");
        assert_eq!(
            classify_refresh_failure(&gateway_html),
            RefreshFailure::Temporary
        );

        // 只有标记为 true 才提升；false / 非布尔值不改变既有口径。
        let mut explicit_false = gateway_html.clone();
        explicit_false["auth_invalid_token"] = json!(false);
        assert_eq!(
            classify_refresh_failure(&explicit_false),
            RefreshFailure::Temporary
        );
    }

    // -----------------------------------------------------------------------
    // 最小刷新间隔
    // -----------------------------------------------------------------------

    #[test]
    fn should_skip_recent_refresh_matrix() {
        let now = 1_700_000_000_000_i64;
        // 20h 内且未过期 → 跳过。
        assert!(should_skip_recent_refresh(
            &json!({"expiresAt": now + 3_600_000, "refreshedAt": now - 3_600_000}),
            now
        ));
        // 已过期必须尝试刷新（哪怕刚刷过）。
        assert!(!should_skip_recent_refresh(
            &json!({"expiresAt": now - 1, "refreshedAt": now - 1_000}),
            now
        ));
        assert!(!should_skip_recent_refresh(
            &json!({"expiresAt": now, "refreshedAt": now - 1_000}),
            now
        ));
        // 超过 20h 不跳过。
        assert!(!should_skip_recent_refresh(
            &json!({
                "expiresAt": now + 30 * 86_400_000_i64,
                "refreshedAt": now - 21 * 3_600_000_i64
            }),
            now
        ));
        // 恰好 20h 不在 [0, 20h) 内 → 不跳过。
        assert!(!should_skip_recent_refresh(
            &json!({
                "expiresAt": now + 30 * 86_400_000_i64,
                "refreshedAt": now - MIN_AUTO_REFRESH_INTERVAL_MS
            }),
            now
        ));
        // 无 expiresAt 但刚刷过 → 跳过。
        assert!(should_skip_recent_refresh(
            &json!({"refreshedAt": now - 3_600_000}),
            now
        ));
        // auth_raw.auth.lastRefreshTime 同样作为刷新标记。
        assert!(should_skip_recent_refresh(
            &json!({
                "expiresAt": now + 3_600_000,
                "auth_raw": {"auth": {"lastRefreshTime": now - 1_000}}
            }),
            now
        ));
        // 都没有 → 不跳过。
        assert!(!should_skip_recent_refresh(&json!({}), now));
        assert!(!should_skip_recent_refresh(
            &json!({"expiresAt": now + 3_600_000}),
            now
        ));
        // 刷新标记在未来（时钟回拨）：距离为负，不算近期。
        assert!(!should_skip_recent_refresh(
            &json!({"refreshedAt": now + 3_600_000}),
            now
        ));
    }

    // -----------------------------------------------------------------------
    // live 读取 / 新鲜度 / 回填
    // -----------------------------------------------------------------------

    fn live_root(
        uid: &str,
        access_token: Value,
        refresh_token: Value,
        expires_at: Value,
        refresh_expires_at: Value,
        last_refresh_time: Value,
    ) -> Value {
        json!({
            "account": {"uid": uid, "nickname": "Live Nick", "phoneNumber": "13800000000"},
            "auth": {
                "accessToken": access_token,
                "refreshToken": refresh_token,
                "expiresAt": expires_at,
                "refreshExpiresAt": refresh_expires_at,
                "lastRefreshTime": last_refresh_time,
            }
        })
    }

    #[test]
    fn live_is_newer_accepts_newer_plain_and_envelope_credentials() {
        let base = 1_700_000_000_000_i64;
        let store = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "STORE-AT",
            "refresh_token": "STORE-RT",
            "expiresAt": base + 3_600_000,
            "refreshedAt": base,
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153): revoked",
            "session_revoked": true,
            "refresh_failed_at": base - 1_000,
            "refresh_failed_reason": "旧失败",
            "profile_raw": {"localOnly": "keep", "nickname": "Old Nick"},
        });

        // 同 uid 更新明文 → true，apply 回填并清除失效标记。
        let root = live_root(
            "uid-1",
            json!("LIVE-AT"),
            json!("LIVE-RT"),
            json!(base + 7_200_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base + 7_200_000),
        );
        let creds = read_live_credentials(&root).expect("live credentials");
        assert_eq!(creds.uid, "uid-1");
        assert_eq!(creds.access_token, json!("LIVE-AT"));
        assert_eq!(creds.refresh_token, Some(json!("LIVE-RT")));
        assert!(live_is_newer(&store, &creds));

        let mut adopted = store.clone();
        apply_live_credentials(&mut adopted, &root, &creds);
        assert_eq!(adopted["access_token"], "LIVE-AT");
        assert_eq!(adopted["refresh_token"], "LIVE-RT");
        assert_eq!(adopted["expiresAt"], base + 7_200_000);
        assert_eq!(adopted["refreshExpiresAt"], base + 30 * 86_400_000_i64);
        assert_eq!(adopted["refreshedAt"], base + 7_200_000);
        assert_eq!(adopted["auth_raw"], root);
        assert_eq!(adopted["profile_raw"]["nickname"], "Live Nick");
        assert_eq!(adopted["profile_raw"]["localOnly"], "keep");
        for key in REFRESH_FAILURE_KEYS {
            assert!(adopted.get(key).is_none(), "回填后必须清除 {key}");
        }
        assert!(
            adopted.get("desktop_credentials").is_none(),
            "明文 live 即最新一代，不写桌面快照"
        );

        // 同 uid 更新信封 → true。明文 store 的 API 字段不再被信封覆盖，
        // 信封只写 desktop_credentials 快照（切号写 live 时按代次取最新一代），
        // 失效标记与 profile_raw 也原样保留。
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "enc-at"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "enc-rt"});
        let envelope_root = live_root(
            "uid-1",
            envelope_at.clone(),
            envelope_rt.clone(),
            json!(base + 8_000_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base + 8_000_000),
        );
        let envelope_creds = read_live_credentials(&envelope_root).unwrap();
        assert!(live_is_newer(&store, &envelope_creds));
        let mut envelope_adopted = store.clone();
        apply_live_credentials(&mut envelope_adopted, &envelope_root, &envelope_creds);
        assert_eq!(envelope_adopted["access_token"], "STORE-AT");
        assert_eq!(envelope_adopted["refresh_token"], "STORE-RT");
        assert_eq!(envelope_adopted["expiresAt"], base + 3_600_000);
        assert_eq!(envelope_adopted["refreshedAt"], base);
        assert_eq!(envelope_adopted["needs_relogin"], true);
        assert_eq!(
            envelope_adopted["profile_raw"]["nickname"], "Old Nick",
            "信封只进快照，不得改写 profile_raw"
        );
        let snapshot = &envelope_adopted["desktop_credentials"];
        assert_eq!(snapshot["access_token"], envelope_at);
        assert_eq!(snapshot["refresh_token"], envelope_rt);
        assert_eq!(snapshot["refreshedAt"], base + 8_000_000);
        assert_eq!(snapshot["auth_raw"], envelope_root);

        // 纯信封 store（无明文凭据）沿用既有 API 回填：信封原样写回，不额外写快照。
        let mut envelope_store = json!({
            "id": "acc-env",
            "uid": "uid-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "old-enc-at"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "old-enc-rt"},
        });
        assert!(!has_plaintext_credentials(&envelope_store));
        apply_live_credentials(&mut envelope_store, &envelope_root, &envelope_creds);
        assert_eq!(envelope_store["access_token"], envelope_at);
        assert_eq!(envelope_store["refresh_token"], envelope_rt);
        assert!(has_envelope_credentials(&envelope_store));
        assert!(envelope_store.get("desktop_credentials").is_none());

        // 不同 uid / 相等 / 旧 → false。
        let other_uid = live_root(
            "uid-2",
            json!("OTHER-AT"),
            json!("OTHER-RT"),
            json!(base + 9_000_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base + 9_000_000),
        );
        assert!(!live_is_newer(
            &store,
            &read_live_credentials(&other_uid).unwrap()
        ));

        let equal_root = live_root(
            "uid-1",
            json!("EQUAL-AT"),
            json!("EQUAL-RT"),
            json!(base + 3_600_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base),
        );
        assert!(!live_is_newer(
            &store,
            &read_live_credentials(&equal_root).unwrap()
        ));

        let older_root = live_root(
            "uid-1",
            json!("OLDER-AT"),
            json!("OLDER-RT"),
            json!(base + 60_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base - 7_200_000),
        );
        assert!(!live_is_newer(
            &store,
            &read_live_credentials(&older_root).unwrap()
        ));
    }

    #[test]
    fn live_timestamps_normalize_seconds_and_require_evidence() {
        let base_secs = 1_700_000_000_i64;
        let base_ms = base_secs * 1000;
        // 秒级数字与数字字符串都归一到毫秒。
        let root = json!({
            "account": {"uid": "uid-1"},
            "auth": {
                "access_token": "LIVE-AT",
                "refresh_token": "LIVE-RT",
                "expiresAt": base_secs + 7_200,
                "refreshExpiresAt": (base_secs + 86_400).to_string(),
                "lastRefreshTime": base_secs,
            }
        });
        let creds = read_live_credentials(&root).unwrap();
        assert_eq!(creds.expires_at, Some(base_ms + 7_200_000));
        assert_eq!(creds.refresh_expires_at, Some(base_ms + 86_400_000));
        assert_eq!(creds.last_refresh_time, Some(base_ms));
        let store = json!({
            "uid": "uid-1",
            "refresh_token": "STORE-RT",
            "expiresAt": base_ms - 1_000,
            "refreshedAt": base_ms - 1,
        });
        assert!(live_is_newer(&store, &creds), "秒级 live 更新必须被识别");

        // 无 lastRefreshTime 且 expiresAt 相等/缺失 → 不算新。
        let no_evidence = json!({
            "account": {"uid": "uid-1"},
            "auth": {"accessToken": "LIVE-AT", "refreshToken": "LIVE-RT"},
        });
        let no_evidence_creds = read_live_credentials(&no_evidence).unwrap();
        assert_eq!(no_evidence_creds.last_refresh_time, None);
        assert_eq!(no_evidence_creds.expires_at, None);
        assert!(!live_is_newer(&store, &no_evidence_creds));

        // root.uid 回退 + refresh token 缺失（读取层允许 None）。
        let fallback_root = json!({
            "uid": "uid-root",
            "auth": {"access_token": "AT", "expiresAt": base_ms + 1_000},
        });
        let fallback = read_live_credentials(&fallback_root).unwrap();
        assert_eq!(fallback.uid, "uid-root");
        assert_eq!(fallback.refresh_token, None);

        // 账号库刷新标记取 max(refreshedAt, auth_raw.auth.lastRefreshTime)。
        let store_with_raw = json!({
            "uid": "uid-1",
            "refreshedAt": base_ms,
            "auth_raw": {"auth": {"lastRefreshTime": base_ms + 5_000}},
        });
        assert_eq!(store_refresh_marker(&store_with_raw), Some(base_ms + 5_000));
        let older_live = json!({
            "account": {"uid": "uid-1"},
            "auth": {
                "accessToken": "AT",
                "expiresAt": base_ms,
                "lastRefreshTime": base_ms + 4_000,
            }
        });
        assert!(!live_is_newer(
            &store_with_raw,
            &read_live_credentials(&older_live).unwrap()
        ));
    }

    #[test]
    fn has_envelope_credentials_only_matches_encrypted_objects() {
        let envelope = json!({"$wbEncrypted": 1, "envelope": "enc"});
        assert!(has_envelope_credentials(
            &json!({"access_token": envelope})
        ));
        assert!(has_envelope_credentials(&json!({
            "access_token": "plain",
            "refresh_token": {"$wbEncrypted": true, "envelope": "r"}
        })));
        assert!(!has_envelope_credentials(
            &json!({"access_token": "plain", "refresh_token": "plain-rt"})
        ));
        // 普通对象（没有 $wbEncrypted）不是信封。
        assert!(!has_envelope_credentials(
            &json!({"access_token": {"value": "not-envelope"}})
        ));
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "wb-switch-refresh-{name}-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn live_auth_state_distinguishes_missing_unreadable_present_and_logged_out() {
        let dir = TempDir::new("live-state");
        let path = dir.0.join("workbuddy-desktop.info");
        assert_eq!(live_auth_state_at(&path), LiveAuthState::Missing);

        std::fs::write(&path, "{not-json").unwrap();
        assert_eq!(live_auth_state_at(&path), LiveAuthState::Unreadable);

        std::fs::write(
            &path,
            r#"{"account":{"uid":"u-1"},"auth":{"accessToken":"AT"}}"#,
        )
        .unwrap();
        assert!(matches!(
            live_auth_state_at(&path),
            LiveAuthState::Present(_)
        ));

        // 退出标记存在：等同 live 不存在（不把残留内容当登录态）。
        let marker = format!("{}.logged-out", path.display());
        std::fs::write(&marker, "logged-out").unwrap();
        assert_eq!(live_auth_state_at(&path), LiveAuthState::Missing);
    }

    // -----------------------------------------------------------------------
    // 保活阈值与轮次冷却
    // -----------------------------------------------------------------------

    #[test]
    fn keepalive_threshold_and_due_matrix() {
        let base = 1_700_000_000_000_i64;
        let day = DAY_MS;
        // keep_days=0 视为 7 天；寿命 28 天 → 阈值 7 天。
        let lifetime_28d = json!({
            "refreshedAt": base,
            "expiresAt": base + 28 * day,
        });
        assert_eq!(keepalive_threshold_ms(&lifetime_28d, 0), 7 * day);
        assert_eq!(keepalive_threshold_ms(&lifetime_28d, 7), 7 * day);
        // 寿命 1 天 → 25% = 6h，被硬下限 3 天提起。
        let lifetime_1d = json!({
            "refreshedAt": base,
            "expiresAt": base + day,
        });
        assert_eq!(keepalive_threshold_ms(&lifetime_1d, 0), 3 * day);
        // 用户窗口更小（1 天）时按用户窗口，不被 3 天硬下限放大。
        assert_eq!(keepalive_threshold_ms(&lifetime_28d, 1), day);
        // 寿命 100 天：25% = 25 天，被用户窗口 7 天截断。
        let lifetime_100d = json!({
            "refreshedAt": base,
            "expiresAt": base + 100 * day,
        });
        assert_eq!(keepalive_threshold_ms(&lifetime_100d, 0), 7 * day);
        // 缺少刷新时间/过期时间 → 退回用户窗口（默认 7 天）。
        assert_eq!(keepalive_threshold_ms(&json!({}), 0), 7 * day);
        assert_eq!(
            keepalive_threshold_ms(&json!({"expiresAt": base + 28 * day}), 0),
            7 * day
        );

        // 剩余 5 天 due；剩余 10 天不 due（默认阈值 7 天）。
        assert!(keepalive_due(&lifetime_28d, 0, base + 23 * day));
        assert!(!keepalive_due(&lifetime_28d, 0, base + 18 * day));
        // 已过期 / 无 expiresAt → due。
        assert!(keepalive_due(&lifetime_28d, 0, base + 29 * day));
        assert!(keepalive_due(&json!({"refreshedAt": base}), 0, base));
        // 寿命 1 天（阈值 3 天）：刚刷完就进入窗口 → due。
        assert!(keepalive_due(&lifetime_1d, 0, base));
    }

    #[test]
    fn temp_failure_cooldown_window() {
        let now = 1_700_000_000_000_i64;
        assert!(in_temp_failure_cooldown(
            &json!({"refresh_failed_at": now - 60_000}),
            now
        ));
        assert!(!in_temp_failure_cooldown(
            &json!({"refresh_failed_at": now - TEMP_FAILURE_COOLDOWN_MS}),
            now
        ));
        assert!(!in_temp_failure_cooldown(
            &json!({"refresh_failed_at": now - 31 * 60_000}),
            now
        ));
        assert!(!in_temp_failure_cooldown(&json!({}), now));
        assert!(!in_temp_failure_cooldown(
            &json!({"refresh_failed_at": now + 60_000}),
            now
        ));
    }

    #[test]
    fn auto_refresh_skip_reason_prefers_temp_cooldown_then_recent() {
        let now = 1_700_000_000_000_i64;
        // 临时失败冷却优先于「最近刚刷过」：两者同时命中时按冷却跳过。
        assert_eq!(
            auto_refresh_skip_reason(
                &json!({
                    "expiresAt": now + 3_600_000,
                    "refreshedAt": now - 60_000,
                    "refresh_failed_at": now - 60_000,
                }),
                now
            ),
            Some("skipped_temp_cooldown")
        );
        // 已过期账号仍在临时失败冷却内也必须跳过（冷却优先于过期放行）。
        assert_eq!(
            auto_refresh_skip_reason(
                &json!({
                    "expiresAt": now - 1,
                    "refreshedAt": now - 60_000,
                    "refresh_failed_at": now - 60_000,
                }),
                now
            ),
            Some("skipped_temp_cooldown")
        );
        // 只有「最近刚刷过」→ skipped_recent。
        assert_eq!(
            auto_refresh_skip_reason(
                &json!({"expiresAt": now + 3_600_000, "refreshedAt": now - 60_000}),
                now
            ),
            Some("skipped_recent")
        );
        // 冷却已过期且最近没刷过 → 放行。
        assert_eq!(
            auto_refresh_skip_reason(
                &json!({
                    "expiresAt": now + 30 * DAY_MS,
                    "refreshedAt": now - 21 * 3_600_000_i64,
                }),
                now
            ),
            None
        );
        // 冷却已过期且账号已过期 → 放行（必须尝试刷新）。
        assert_eq!(
            auto_refresh_skip_reason(
                &json!({
                    "expiresAt": now - 1,
                    "refreshedAt": now - 60_000,
                    "refresh_failed_at": now - TEMP_FAILURE_COOLDOWN_MS,
                }),
                now
            ),
            None
        );
        // 无任何标记 → 放行。
        assert_eq!(auto_refresh_skip_reason(&json!({}), now), None);
    }

    #[test]
    fn cycle_is_recent_uses_positive_min_and_treats_future_as_recent() {
        let now = 1_700_000_000_000_i64;
        let cooldown = KEEPALIVE_CYCLE_COOLDOWN_MS;
        // 窗口内。
        assert!(cycle_is_recent(
            now - 5 * 60_000,
            now - 4 * 60_000,
            now,
            cooldown
        ));
        // 窗口外。
        assert!(!cycle_is_recent(
            now - 15 * 60_000,
            now - 14 * 60_000,
            now,
            cooldown
        ));
        // 进行中（finishedAt=0）参考 startedAt。
        assert!(cycle_is_recent(now - 5 * 60_000, 0, now, cooldown));
        assert!(!cycle_is_recent(now - 15 * 60_000, 0, now, cooldown));
        // 只有 finishedAt。
        assert!(cycle_is_recent(0, now - 60_000, now, cooldown));
        assert!(!cycle_is_recent(0, 0, now, cooldown));
        // 参照点在未来 → recent（时钟回拨宁可不重复跑）。
        assert!(cycle_is_recent(now + 60_000, 0, now, cooldown));
        assert!(cycle_is_recent(0, now + 60_000, now, cooldown));
        // 取 >0 的较小者：started 更早决定窗口。
        assert!(cycle_is_recent(
            now - 60_000,
            now + 60_000,
            now,
            cooldown
        ));
        assert_eq!(cooldown, 10 * 60_000);
    }

    #[test]
    fn keepalive_state_file_degrades_on_missing_or_corrupt() {
        let dir = TempDir::new("state-corrupt");
        let path = dir.0.join("keepalive-state.json");
        assert!(!keepalive_state_recent_at(
            &path,
            1_700_000_000_000,
            KEEPALIVE_CYCLE_COOLDOWN_MS
        ));
        std::fs::write(&path, "not-json").unwrap();
        assert!(!keepalive_state_recent_at(
            &path,
            1_700_000_000_000,
            KEEPALIVE_CYCLE_COOLDOWN_MS
        ));
        std::fs::write(&path, r#"{"version":1,"lastCycle":{"startedAt":1}}"#).unwrap();
        assert!(!keepalive_state_recent_at(
            &path,
            1_700_000_000_000,
            KEEPALIVE_CYCLE_COOLDOWN_MS
        ));

        let now = 1_700_000_000_000_i64;
        save_keepalive_state_at(&path, now - 60_000, now - 30_000, 2);
        assert!(keepalive_state_recent_at(
            &path,
            now,
            KEEPALIVE_CYCLE_COOLDOWN_MS
        ));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["lastCycle"]["processed"], 2);
    }

    // -----------------------------------------------------------------------
    // 保活报告映射 / 瞬态字段剥离
    // -----------------------------------------------------------------------

    #[test]
    fn keepalive_report_maps_outcomes_to_status() {
        let skipped = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "refresh_outcome": "skipped_recent",
        }));
        assert_eq!(skipped["status"], "skipped");
        assert_eq!(skipped["outcome"], "skipped_recent");
        assert!(skipped["error"].is_null());

        let temp_cooldown = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "refresh_outcome": "skipped_temp_cooldown",
        }));
        assert_eq!(temp_cooldown["status"], "skipped");
        assert_eq!(temp_cooldown["outcome"], "skipped_temp_cooldown");
        assert!(temp_cooldown["error"].is_null());

        let refreshed = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "access_token": "t",
            "refresh_outcome": "refreshed",
        }));
        assert_eq!(refreshed["status"], "ok");
        assert_eq!(refreshed["outcome"], "refreshed");

        let adopted = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "access_token": "t",
            "refresh_outcome": "adopted",
        }));
        assert_eq!(adopted["status"], "ok");

        let temporary = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "refresh_outcome": "temporary_failure",
            "refresh_error": "刷新暂时失败(code=503): 网关错误",
        }));
        assert_eq!(temporary["status"], "failed");
        assert_eq!(
            temporary["error"],
            "刷新暂时失败(code=503): 网关错误"
        );

        let revoked = keepalive_report_entry(&json!({
            "email": "a@b.c",
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153): invalid_grant",
            "refresh_outcome": "revoked",
        }));
        assert_eq!(revoked["status"], "failed");
        assert_eq!(revoked["error"], "刷新失败(code=12153): invalid_grant");
    }

    #[test]
    fn transient_refresh_fields_are_stripped_before_persist() {
        let mut account = json!({
            "id": "a-1",
            "access_token": "AT",
            "refresh_error": "瞬态错误",
            "refresh_outcome": "temporary_failure",
            "refresh_skipped": "live_owner",
            "persist_error": "上次写盘失败",
            "needs_relogin": true,
        });
        strip_transient_refresh_fields(&mut account);
        for key in TRANSIENT_REFRESH_KEYS {
            assert!(account.get(key).is_none(), "瞬态字段不得落盘: {key}");
        }
        assert_eq!(account["access_token"], "AT");
        assert_eq!(account["needs_relogin"], true, "持久标记必须保留");
    }

    // -----------------------------------------------------------------------
    // 原有：刷新 URL / 请求头 / 写盘失败治理
    // -----------------------------------------------------------------------

    #[test]
    fn refresh_url_follows_account_variant() {
        // 旧账号（无档位字段）→ 国内版，与改造前逐字一致。
        assert_eq!(
            refresh_url(&json!({"uid": "u-1"})),
            format!(
                "{}/v2/plugin/auth/token/refresh",
                crate::modules::variant::WbVariant::Cn.api_endpoint()
            )
        );
        assert_eq!(
            refresh_url(&json!({"uid": "u-1", "access_token": "t"})),
            "https://www.codebuddy.cn/v2/plugin/auth/token/refresh"
        );
        // 国际版账号 → 国际版域名。
        assert_eq!(
            refresh_url(&json!({"uid": "u-2", "variant": "ai"})),
            format!(
                "{}/v2/plugin/auth/token/refresh",
                crate::modules::variant::WbVariant::Ai.api_endpoint()
            )
        );
        assert_ne!(
            refresh_url(&json!({"variant": "ai"})),
            refresh_url(&json!({"variant": "cn"}))
        );
    }

    /// 刷新请求头必须带 `X-Auth-Refresh-Source`：国内版 `workbuddy`，国际版 `plugin`。
    ///
    /// 断言精确到 `Some("workbuddy")` / `Some("plugin")`：头被删掉时为 `None`，用例立即失败。
    #[test]
    fn refresh_headers_always_declare_refresh_source_per_variant() {
        let cases = [
            // 国内版：旧账号（无档位字段）与显式档位各一例。
            json!({"uid": "u-cn", "access_token": "at", "refresh_token": "rt"}),
            json!({"uid": "u-cn", "access_token": "at", "variant": "cn"}),
            // 国际版：D1 的失败现场。
            json!({"uid": "u-ai", "access_token": "at", "variant": "ai"}),
        ];
        for account in cases {
            let is_ai = account.get("variant").and_then(Value::as_str) == Some("ai");
            let expected = if is_ai { "plugin" } else { "workbuddy" };
            let headers = refresh_headers(&account, "rt-value", None);
            assert_eq!(
                headers.get("X-Auth-Refresh-Source").map(String::as_str),
                Some(expected),
                "刷新请求头 X-Auth-Refresh-Source 应为 {expected}（{account}）"
            );
            // 刷新会话头不能被这次改动挤掉。
            assert_eq!(
                headers.get("X-Refresh-Token").map(String::as_str),
                Some("rt-value")
            );
            // 刷新不带 platform 查询参数/头：官方刷新同样不带（research §2 已推翻旧假设）。
            assert!(!headers.contains_key("platform"));
        }
    }

    /// 刷新链路必须带官方桌面端身份头，否则上游会在刷新后吊销整个会话。
    #[test]
    fn refresh_headers_carry_official_desktop_identity() {
        let cn = json!({
            "uid": "u-cn",
            "variant": "cn",
            "access_token": "at",
            "refresh_token": "rt",
            "domain": "www.codebuddy.cn",
        });
        let headers = refresh_headers(&cn, "rt-value", Some("v3:refresh-token"));
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some(official::desktop_user_agent(WbVariant::Cn).as_str())
        );
        assert_eq!(
            headers.get("Origin").map(String::as_str),
            Some("https://www.codebuddy.cn")
        );
        assert_eq!(
            headers.get("Referer").map(String::as_str),
            Some("https://www.codebuddy.cn/")
        );
        assert_eq!(
            headers.get("X-Requested-With").map(String::as_str),
            Some("XMLHttpRequest")
        );
        assert_eq!(
            headers.get("X-CodeBuddy-Request").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json, text/plain, */*")
        );
        assert_eq!(
            headers.get("X-Auth-Refresh-Source").map(String::as_str),
            Some("workbuddy")
        );
        assert_eq!(
            headers.get("Accept-Language").map(String::as_str),
            Some("zh-CN")
        );
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.codebuddy.cn")
        );
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer at")
        );
        assert_eq!(
            headers.get("X-Device-Token").map(String::as_str),
            Some("v3:refresh-token")
        );
        assert!(!headers.contains_key("X-Device-Token-Error"));
        for key in [
            "traceparent",
            "b3",
            "X-B3-TraceId",
            "X-B3-SpanId",
            "X-B3-Sampled",
            "X-Trace-ID",
        ] {
            assert!(
                headers.get(key).is_some_and(|value| !value.is_empty()),
                "刷新链路缺少 trace 头 {key}"
            );
        }

        // 取不到设备令牌 → 降级头（官方超时同形）。
        for token in [None, Some(""), Some("   ")] {
            let degraded = refresh_headers(&cn, "rt-value", token);
            assert!(!degraded.contains_key("X-Device-Token"));
            assert_eq!(
                degraded.get("X-Device-Token-Error").map(String::as_str),
                Some("TURING_UNAVAILABLE")
            );
        }

        // 账号无 access_token 字符串：不得发空的 `Bearer`。
        let no_access = json!({"uid": "u-cn", "variant": "cn", "refresh_token": "rt"});
        assert!(
            !refresh_headers(&no_access, "rt-value", Some("v3:t")).contains_key("Authorization"),
            "无 access_token 时不得留下空的 Authorization 头"
        );

        // 已有 X-Domain 不被档位默认域名覆盖。
        let explicit_domain = refresh_headers(
            &json!({
                "uid": "u-cn",
                "variant": "cn",
                "access_token": "at",
                "domain": "www.workbuddy.cn",
            }),
            "rt-value",
            None,
        );
        assert_eq!(
            explicit_domain.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.cn")
        );

        // 国际版：不填 X-Domain 时补 www.workbuddy.ai；不带任何设备令牌头。
        let ai = json!({"uid": "u-ai", "variant": "ai", "access_token": "at", "refresh_token": "rt"});
        let ai_headers = refresh_headers(&ai, "rt-value", Some("v3:should-not-be-sent"));
        assert_eq!(
            ai_headers.get("User-Agent").map(String::as_str),
            Some(official::desktop_user_agent(WbVariant::Ai).as_str())
        );
        assert_eq!(
            ai_headers.get("Origin").map(String::as_str),
            Some("https://www.workbuddy.ai")
        );
        assert_eq!(
            ai_headers.get("Referer").map(String::as_str),
            Some("https://www.workbuddy.ai/")
        );
        assert_eq!(
            ai_headers.get("X-Auth-Refresh-Source").map(String::as_str),
            Some("plugin")
        );
        assert_eq!(
            ai_headers.get("Accept-Language").map(String::as_str),
            Some("en-US")
        );
        assert_eq!(
            ai_headers.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.ai")
        );
        assert!(!ai_headers.contains_key("X-Device-Token"));
        assert!(!ai_headers.contains_key("X-Device-Token-Error"));
    }

    /// 模拟磁盘满 / 只读目录等写盘失败。
    fn disk_full() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::Other, "模拟磁盘已满 / no space left")
    }

    /// 验收：成功路径写盘失败 → 报告不得为 ok，且不得把健康账号误标 needs_relogin。
    #[test]
    fn successful_refresh_with_failed_write_is_never_reported_as_ok() {
        let account = json!({
            "id": "acc-1",
            "access_token": "fresh-at",
            "refresh_token": "fresh-rt",
        });
        let written = fold_persist_outcome(account, Err(disk_full()));
        assert!(
            written
                .get(PERSIST_ERROR_KEY)
                .and_then(Value::as_str)
                .is_some(),
            "写失败必须留下可观测标记"
        );
        assert!(
            written.get("needs_relogin").is_none(),
            "写盘失败不得把健康账号标记成需重新登录"
        );
        let (status, error) = keepalive_outcome(&written);
        assert_eq!(status, "failed", "写盘失败绝不能假报 ok");
        assert!(error.unwrap().contains("磁盘已满"), "错误文案必须带根因");
    }

    /// 验收：失败路径写盘失败 → needs_relogin 不得静默丢失，写失败也要可观测。
    #[test]
    fn failed_refresh_with_failed_write_keeps_needs_relogin_observable() {
        let account = json!({
            "id": "acc-1",
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153)",
        });
        let written = fold_persist_outcome(account, Err(disk_full()));
        assert_eq!(
            written["needs_relogin"], true,
            "needs_relogin 不得被静默抹掉"
        );
        assert!(written.get(PERSIST_ERROR_KEY).is_some(), "写失败必须可观测");

        let (status, error) = keepalive_outcome(&written);
        assert_eq!(status, "failed");
        let error = error.unwrap();
        assert!(
            error.contains("刷新失败(code=12153)"),
            "根因不能被写盘错误盖掉: {error}"
        );
        assert!(error.contains("磁盘已满"), "写盘失败本身也要上报: {error}");
    }

    /// 不变式：正常成功 / 失败 / 本地锁失败三条路径输出与改造前逐字一致。
    #[test]
    fn keepalive_outcome_is_unchanged_on_normal_paths() {
        let (status, error) = keepalive_outcome(&json!({"id": "a", "access_token": "t"}));
        assert_eq!(status, "ok");
        assert!(error.is_none());

        let (status, error) = keepalive_outcome(&json!({
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153)",
        }));
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some("刷新失败(code=12153)"));

        let (status, error) = keepalive_outcome(&json!({"refresh_error": "auth lock timeout"}));
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some("auth lock timeout"));
    }

    /// 写成功时清除瞬态标记：诊断字段绝不残留、绝不落盘污染下个周期的判定。
    #[test]
    fn successful_write_clears_stale_persist_marker() {
        let account = json!({
            "id": "a",
            "access_token": "t",
            "persist_error": "上一轮的瞬态诊断",
        });
        let written = fold_persist_outcome(account, Ok(()));
        assert!(written.get(PERSIST_ERROR_KEY).is_none());
        assert_eq!(written["access_token"], "t");
        assert_eq!(keepalive_outcome(&written).0, "ok");
    }

    /// 非对象 Value 折叠不 panic（定义错误出局）。
    #[test]
    fn persist_outcome_handles_non_object_values() {
        let value = json!("not an object");
        assert_eq!(fold_persist_outcome(value.clone(), Err(disk_full())), value);
    }

    // -----------------------------------------------------------------------
    // 修复回归：live 判定双侧证据 / 旧版误标迁移 / 旧过期戳清理
    // -----------------------------------------------------------------------

    /// 账号库无刷新标记（OAuth/扫码账号）时 live 永远不算更新，不得反向覆盖新凭据。
    #[test]
    fn live_is_newer_requires_store_marker_evidence() {
        let base = 1_700_000_000_000_i64;
        let live = live_root(
            "uid-1",
            json!("LIVE-AT"),
            json!("LIVE-RT"),
            json!(base + 7_200_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base + 7_200_000),
        );
        let creds = read_live_credentials(&live).unwrap();

        // 扫码刚写入的新凭据：无 refreshedAt、无 auth_raw。
        let scanned = json!({
            "id": "acc-scan",
            "uid": "uid-1",
            "access_token": "FRESH-SCAN-AT",
            "refresh_token": "FRESH-SCAN-RT",
            "expiresAt": base + 3_600_000,
        });
        assert!(
            !live_is_newer(&scanned, &creds),
            "无刷新基线不得判 live 更新"
        );

        // 旧凭据已过期但同样无标记：仍不得用 live 覆盖。
        let expired_no_marker = json!({
            "uid": "uid-1",
            "access_token": "OLD-AT",
            "expiresAt": base - 1,
        });
        assert!(!live_is_newer(&expired_no_marker, &creds));

        // 有 refreshedAt 基线后才按时间比较。
        let with_marker = json!({
            "uid": "uid-1",
            "refresh_token": "STORE-RT",
            "refreshedAt": base - 1,
        });
        assert!(live_is_newer(&with_marker, &creds));
    }

    /// 旧版（≤0.1.92）临时故障误标识别矩阵：只迁移明确临时语义。
    #[test]
    fn legacy_transient_relogin_matrix() {
        let relogin = |reason: &str| json!({"needs_relogin": true, "needs_relogin_reason": reason});
        // 临时故障误标 → 迁移。
        for reason in [
            "刷新失败(code=-1): connection reset",
            "刷新失败(code=429): rate limited",
            "刷新失败(code=503): upstream down",
            "刷新失败(code=10085): 请求不合法",
            "刷新失败(code=401): 服务端返回 HTML 错误页：401 Authorization Required",
            "刷新失败(code=401): <html><body>401</body></html>",
            "刷新失败(code=0): 刷新响应缺少 accessToken",
            "刷新响应缺少 accessToken",
        ] {
            assert!(
                is_legacy_transient_relogin(&relogin(reason)),
                "应识别为旧版临时误标: {reason}"
            );
        }
        // 明确吊销 / 失效 / JSON 401 / 未知码 / 缺 refresh token → 不迁移。
        for reason in [
            // 本机真实形态。
            "刷新失败(code=12153): 12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)",
            "刷新失败(code=400): invalid_grant",
            "刷新失败(code=400): refresh token revoked",
            "刷新失败(code=12153): Session doesn't have required client",
            "刷新失败(code=12153): invalid refresh token",
            "刷新失败(code=400): 凭据已被吊销",
            "刷新失败(code=401): unauthorized",
            "刷新失败(code=403): forbidden",
            "刷新失败(code=400): unknown",
            "刷新失败(code=10085): invalid_grant",
            "缺少 refresh token，无法刷新，需重新登录",
        ] {
            assert!(
                !is_legacy_transient_relogin(&relogin(reason)),
                "不得迁移: {reason}"
            );
        }
        // 无标记 / 标记非 true / 缺 reason → 不迁移。
        assert!(!is_legacy_transient_relogin(&json!({})));
        assert!(!is_legacy_transient_relogin(
            &json!({"needs_relogin": false, "needs_relogin_reason": "刷新失败(code=-1): x"})
        ));
        assert!(!is_legacy_transient_relogin(&json!({
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=-1): connection reset".to_string() + " invalid_grant"
        })));
        // 精确解析前缀：文案中间出现 code=503 不算。
        assert!(!is_legacy_transient_relogin(&relogin(
            "刷新失败(code=400): upstream said code=503"
        )));
        assert!(!is_legacy_transient_relogin(&relogin(
            "刷新失败(code=abc): x"
        )));
    }

    /// live 的 lastRefreshTime=0 不是有效刷新标记，不得写入 refreshedAt。
    #[test]
    fn apply_live_credentials_skips_non_positive_last_refresh_time() {
        let root = json!({
            "account": {"uid": "uid-1"},
            "auth": {
                "accessToken": "LIVE-AT",
                "refreshToken": "LIVE-RT",
                "expiresAt": 1_700_000_000_000_i64,
                "lastRefreshTime": 0,
            }
        });
        let creds = read_live_credentials(&root).unwrap();
        assert_eq!(creds.last_refresh_time, Some(0));

        let mut account = json!({"id": "acc-1", "uid": "uid-1", "access_token": "OLD"});
        apply_live_credentials(&mut account, &root, &creds);
        assert_eq!(account["access_token"], "LIVE-AT");
        assert!(
            account.get("refreshedAt").is_none(),
            "0 不得写进 refreshedAt: {account}"
        );

        let mut with_marker = json!({"id": "acc-1", "uid": "uid-1", "refreshedAt": 123});
        apply_live_credentials(&mut with_marker, &root, &creds);
        assert_eq!(
            with_marker["refreshedAt"], 123,
            "既有 refreshedAt 不得被 0 覆盖"
        );
    }

    /// 刷新成功响应无新过期时间：只在旧 expiresAt 已过期时移除。
    #[test]
    fn clear_expired_expires_at_only_when_old_value_is_stale() {
        let now = 1_700_000_000_000_i64;
        let mut stale = json!({"expiresAt": now - 1, "refreshedAt": now});
        clear_expired_expires_at_without_new_expiry(&mut stale, now);
        assert!(stale.get("expiresAt").is_none(), "过期旧值必须移除");

        let mut equal = json!({"expiresAt": now});
        clear_expired_expires_at_without_new_expiry(&mut equal, now);
        assert!(equal.get("expiresAt").is_none(), "恰到期视同过期");

        let mut live = json!({"expiresAt": now + 1});
        clear_expired_expires_at_without_new_expiry(&mut live, now);
        assert_eq!(live["expiresAt"], now + 1, "未过期旧值原样保留");

        let mut missing = json!({"id": "a"});
        clear_expired_expires_at_without_new_expiry(&mut missing, now);
        assert!(missing.get("expiresAt").is_none());
    }

    /// 信封 live 落到明文账号：只写 desktop_credentials 快照，
    /// API 明文（含过期时间/刷新标记/auth_raw）、profile_raw 与失效标记一律不动。
    #[test]
    fn apply_live_credentials_keeps_plaintext_and_stores_snapshot_without_clearing_failure_markers()
    {
        let base = 1_700_000_000_000_i64;
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "ENV-RT"});
        let live_root_value = live_root(
            "uid-1",
            envelope_at.clone(),
            envelope_rt.clone(),
            json!(base + 7_200_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base),
        );
        let creds = read_live_credentials(&live_root_value).unwrap();
        let original_api = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "expiresAt": base + 3_600_000,
            "refreshExpiresAt": base + 86_400_000,
            "refreshedAt": base - 3_600_000,
            "auth_raw": {"auth": {"lastRefreshTime": base - 3_600_000}},
            "profile_raw": {"localOnly": "keep", "nickname": "旧昵称"},
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153): revoked",
            "session_revoked": true,
            "refresh_failed_at": base - 1_000,
            "refresh_failed_reason": "旧失败",
        });
        let mut account = original_api.clone();
        apply_live_credentials(&mut account, &live_root_value, &creds);

        for key in [
            "access_token",
            "refresh_token",
            "expiresAt",
            "refreshExpiresAt",
            "refreshedAt",
            "auth_raw",
            "profile_raw",
        ] {
            assert_eq!(account[key], original_api[key], "{key} 不得被信封改动");
        }
        for key in REFRESH_FAILURE_KEYS {
            assert_eq!(account[key], original_api[key], "信封快照不得改动/清除 {key}");
        }

        let snapshot = &account["desktop_credentials"];
        assert_eq!(snapshot["access_token"], envelope_at);
        assert_eq!(snapshot["refresh_token"], envelope_rt);
        assert_eq!(snapshot["expiresAt"], base + 7_200_000);
        assert_eq!(snapshot["refreshExpiresAt"], base + 30 * 86_400_000_i64);
        assert_eq!(snapshot["refreshedAt"], base);
        assert_eq!(snapshot["token_type"], "Bearer", "live 缺 tokenType 时缺省 Bearer");
        assert_eq!(snapshot["auth_raw"], live_root_value);
    }

    /// 明文 live 即最新一代：回填 API 字段并移除旧桌面快照。
    #[test]
    fn apply_live_credentials_plaintext_live_updates_api_and_drops_snapshot() {
        let base = 1_700_000_000_000_i64;
        let root = live_root(
            "uid-1",
            json!("LIVE-PLAIN-AT"),
            json!("LIVE-PLAIN-RT"),
            json!(base + 7_200_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base),
        );
        let creds = read_live_credentials(&root).unwrap();
        let mut account = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "STORE-AT",
            "refresh_token": "STORE-RT",
            "refreshedAt": base - 3_600_000,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV"},
                "refreshedAt": base - 3_600_000,
                "auth_raw": {"auth": {"lastRefreshTime": base - 3_600_000}},
            },
            "needs_relogin": true,
            "needs_relogin_reason": "旧失败",
        });
        apply_live_credentials(&mut account, &root, &creds);

        assert_eq!(account["access_token"], "LIVE-PLAIN-AT");
        assert_eq!(account["refresh_token"], "LIVE-PLAIN-RT");
        assert_eq!(account["refreshedAt"], base);
        assert_eq!(account["auth_raw"], root);
        assert!(
            account.get("desktop_credentials").is_none(),
            "live 明文已是最新一代，旧桌面快照必须移除: {account}"
        );
        assert!(account.get("needs_relogin").is_none());
    }

    /// 信封快照分支旧快照保护：新快照无有效标记或比旧快照旧时，必须保留旧快照。
    #[test]
    fn envelope_snapshot_without_marker_does_not_replace_marked_old_snapshot() {
        let base = 1_700_000_000_000_i64;
        let old_snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV-RT"},
            "refreshedAt": base,
            "auth_raw": {"auth": {"lastRefreshTime": base}},
        });
        let api_account = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "refreshedAt": base - 60_000,
            "desktop_credentials": old_snapshot.clone(),
        });
        let envelope_root = |envelope: &str, last_refresh_time: i64| {
            live_root(
                "uid-1",
                json!({"$wbEncrypted": 1, "envelope": format!("{envelope}-AT")}),
                json!({"$wbEncrypted": 1, "envelope": format!("{envelope}-RT")}),
                json!(base + 7_200_000),
                json!(base + 30 * 86_400_000_i64),
                json!(last_refresh_time),
            )
        };

        // live 信封无刷新标记（lastRefreshTime=0）→ 新快照无有效标记，不得顶掉旧快照。
        let unmarked_root = envelope_root("UNMARKED-ENV", 0);
        let unmarked_creds = read_live_credentials(&unmarked_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &unmarked_root, &unmarked_creds);
        assert_eq!(
            account["desktop_credentials"], old_snapshot,
            "无标记新快照不得顶掉有标记旧快照: {account}"
        );
        assert_eq!(account["access_token"], "PLAIN-AT");
        assert_eq!(account["refresh_token"], "PLAIN-RT");

        // 带标记但比旧快照旧（old > new）→ 陈旧 live 不得倒灌回旧一代。
        let stale_root = envelope_root("STALE-ENV", base - 60_000);
        let stale_creds = read_live_credentials(&stale_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &stale_root, &stale_creds);
        assert_eq!(
            account["desktop_credentials"], old_snapshot,
            "比旧快照旧的新快照不得覆盖: {account}"
        );

        // 同代（new == old）可覆盖（重写同一代无妨）。
        let same_root = envelope_root("SAME-ENV", base);
        let same_creds = read_live_credentials(&same_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &same_root, &same_creds);
        assert_eq!(
            account["desktop_credentials"]["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "SAME-ENV-AT"})
        );
        assert_eq!(account["desktop_credentials"]["refreshedAt"], base);
        assert_eq!(account["desktop_credentials"]["auth_raw"], same_root);

        // 严格更新（new > old）必须覆盖。
        let newer_root = envelope_root("NEWER-ENV", base + 60_000);
        let newer_creds = read_live_credentials(&newer_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &newer_root, &newer_creds);
        assert_eq!(
            account["desktop_credentials"]["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "NEWER-ENV-AT"})
        );
        assert_eq!(account["desktop_credentials"]["refreshedAt"], base + 60_000);
        assert_eq!(account["desktop_credentials"]["auth_raw"], newer_root);
        assert_eq!(account["access_token"], "PLAIN-AT", "API 明文仍不得被信封覆盖");
    }

    /// 明文 live 分支旧快照保护：live 缺刷新标记或比旧快照旧时保留旧快照，
    /// 仅当 old <= live（或本来无快照）才移除。
    #[test]
    fn plaintext_live_without_marker_keeps_newer_desktop_snapshot() {
        let base = 1_700_000_000_000_i64;
        let old_snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "NEWER-ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "NEWER-ENV-RT"},
            "refreshedAt": base,
            "auth_raw": {"auth": {"lastRefreshTime": base}},
        });
        let api_account = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "refreshedAt": base - 3_600_000,
            "desktop_credentials": old_snapshot.clone(),
        });
        let plain_root = |last_refresh_time: i64| {
            live_root(
                "uid-1",
                json!("LIVE-PLAIN-AT"),
                json!("LIVE-PLAIN-RT"),
                json!(base + 7_200_000),
                json!(base + 30 * 86_400_000_i64),
                json!(last_refresh_time),
            )
        };

        // live 明文缺刷新标记（lastRefreshTime=0）：无法证明是新一代 → 保留旧快照。
        let unmarked_root = plain_root(0);
        let unmarked_creds = read_live_credentials(&unmarked_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &unmarked_root, &unmarked_creds);
        assert_eq!(account["access_token"], "LIVE-PLAIN-AT", "API 字段照常回填");
        assert_eq!(
            account["desktop_credentials"], old_snapshot,
            "live 缺标记不得抹掉更新代次的快照: {account}"
        );

        // live 明文有标记但比旧快照旧（live < old）：同样保留旧快照。
        let stale_root = plain_root(base - 60_000);
        let stale_creds = read_live_credentials(&stale_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &stale_root, &stale_creds);
        assert_eq!(
            account["desktop_credentials"], old_snapshot,
            "比旧快照旧的 live 明文不得抹掉旧快照: {account}"
        );

        // 同代（old == live）→ 旧快照已非更新一代，可移除。
        let same_root = plain_root(base);
        let same_creds = read_live_credentials(&same_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &same_root, &same_creds);
        assert!(
            account.get("desktop_credentials").is_none(),
            "同代 live 明文即最新一代，旧快照移除: {account}"
        );

        // live 严格更新（old < live）→ 必须移除旧快照。
        let newer_root = plain_root(base + 60_000);
        let newer_creds = read_live_credentials(&newer_root).unwrap();
        let mut account = api_account.clone();
        apply_live_credentials(&mut account, &newer_root, &newer_creds);
        assert_eq!(account["access_token"], "LIVE-PLAIN-AT");
        assert_eq!(account["refreshedAt"], base + 60_000);
        assert!(
            account.get("desktop_credentials").is_none(),
            "live 明文更新一代必须移除旧快照: {account}"
        );
    }

    // -----------------------------------------------------------------------
    // 双凭据（工具独立明文族 + 客户端信封快照族）
    // -----------------------------------------------------------------------

    /// 双凭据账号快照（客户端信封族）与工具明文族并存的内存账号。
    fn dual_account(snapshot_marker: i64, plain_marker: i64) -> Value {
        json!({
            "id": "acc-dual",
            "uid": "uid-1",
            "access_token": "TOOL-AT",
            "refresh_token": "TOOL-RT",
            "expiresAt": plain_marker + 3_600_000,
            "refreshedAt": plain_marker,
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "SNAP-ENV-AT"},
                "refresh_token": {"$wbEncrypted": 1, "envelope": "SNAP-ENV-RT"},
                "expiresAt": snapshot_marker + 3_600_000,
                "refreshedAt": snapshot_marker,
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        })
    }

    /// 双凭据 live 信封的更新基准 = 客户端快照族：工具明文族标记更新时旧
    /// `live_is_newer` 判 false（把客户端新一代误判成陈旧），快照基准必须判 live 更新。
    #[test]
    fn live_is_newer_than_desktop_uses_snapshot_marker_for_dual() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let plain_marker = snapshot_marker + 100_000;
        let dual = dual_account(snapshot_marker, plain_marker);
        let envelope_live = |last_refresh_time: i64, expires_at: i64| {
            live_root(
                "uid-1",
                json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-AT"}),
                json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-RT"}),
                json!(expires_at),
                json!(expires_at + 30 * 86_400_000_i64),
                json!(last_refresh_time),
            )
        };

        // 快照标记 100 / 工具明文标记 200 / live 信封 150，且 live 过期时间更早
        // （唯一证据是 lastRefreshTime）：快照基准判更新，明文基准判陈旧。
        let newer = envelope_live(snapshot_marker + 50_000, snapshot_marker + 3_599_000);
        let newer_creds = read_live_credentials(&newer).unwrap();
        assert!(
            live_is_newer_than_desktop(&dual, &newer_creds),
            "快照基准下 live 150 > 快照 100 即更新"
        );
        assert!(
            !live_is_newer(&dual, &newer_creds),
            "工具明文基准会判 false（明文标记 200 更晚），这正是本次要修的口径"
        );

        // 只有 expiresAt 单向证据：lastRefreshTime 与快照同代，过期时间更大 → 仍判更新。
        let expires_only = envelope_live(snapshot_marker, snapshot_marker + 3_601_000);
        assert!(live_is_newer_than_desktop(
            &dual,
            &read_live_credentials(&expires_only).unwrap()
        ));
        assert!(!live_is_newer_than_desktop(
            &dual,
            &read_live_credentials(&envelope_live(
                snapshot_marker,
                snapshot_marker + 3_600_000
            ))
            .unwrap()
        ), "同代（不严格更新）不算更新");

        // uid 不匹配 → false。
        let other_uid = live_root(
            "uid-2",
            json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-AT"}),
            json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-RT"}),
            json!(snapshot_marker + 3_601_000),
            json!(snapshot_marker + 30 * 86_400_000_i64),
            json!(snapshot_marker + 50_000),
        );
        assert!(!live_is_newer_than_desktop(
            &dual,
            &read_live_credentials(&other_uid).unwrap()
        ));

        // 快照无有效代次标记 → false（无证据不得判更新）。
        let mut unmarked_snapshot = dual.clone();
        unmarked_snapshot["desktop_credentials"] =
            json!({"access_token": {"$wbEncrypted": 1, "envelope": "SNAP-ENV-AT"}});
        assert!(!live_is_newer_than_desktop(
            &unmarked_snapshot,
            &newer_creds
        ));
        // 没有桌面快照同样 false。
        let mut no_snapshot = dual.clone();
        no_snapshot.as_object_mut().unwrap().remove("desktop_credentials");
        assert!(!live_is_newer_than_desktop(&no_snapshot, &newer_creds));
    }

    /// 双凭据 + 客户端信封 live：adopt 基准换成快照族 → 采纳并只更新客户端快照族，
    /// 工具明文族与双凭据标记原样保留。
    #[test]
    fn adopt_live_credentials_updates_snapshot_when_dual_plaintext_marker_is_newer() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let plain_marker = snapshot_marker + 100_000;
        let live_marker = snapshot_marker + 50_000;
        let dual = dual_account(snapshot_marker, plain_marker);
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "LIVE-ENV-RT"});
        let root = live_root(
            "uid-1",
            envelope_at.clone(),
            envelope_rt.clone(),
            json!(snapshot_marker + 3_599_000),
            json!(snapshot_marker + 30 * 86_400_000_i64),
            json!(live_marker),
        );
        let live = read_live_credentials(&root).unwrap();
        assert!(live_credentials_are_enveloped(&live));
        assert!(has_dual_credentials(&dual));

        // adopt 的两道闸门：更新基准换成快照族；同代去重不得拦下（快照仍是旧一代）。
        assert!(!live_is_newer(&dual, &live), "旧基准会拒绝采纳客户端新一代");
        assert!(live_is_newer_for_adopt(&dual, &live));
        assert!(!desktop_snapshot_covers_live(&dual, &live));

        let mut account = dual.clone();
        apply_live_credentials(&mut account, &root, &live);

        assert_eq!(account["access_token"], "TOOL-AT", "工具明文族不得被信封覆盖");
        assert_eq!(account["refresh_token"], "TOOL-RT");
        assert_eq!(account["expiresAt"], plain_marker + 3_600_000);
        assert_eq!(account["refreshedAt"], plain_marker);
        assert!(has_dual_credentials(&account), "双凭据标记必须保留");
        let snapshot = &account["desktop_credentials"];
        assert_eq!(snapshot["access_token"], envelope_at, "客户端快照族被更新");
        assert_eq!(snapshot["refresh_token"], envelope_rt);
        assert_eq!(snapshot["refreshedAt"], live_marker);
        assert_eq!(snapshot["auth_raw"], root);
    }

    /// 双凭据账号收到明文 live：两族回到同一明文族 → 移除双凭据标记并强制移除快照。
    #[test]
    fn apply_live_credentials_plaintext_live_clears_dual_and_snapshot() {
        let base = 1_700_000_000_000_i64;
        let root = live_root(
            "uid-1",
            json!("LIVE-PLAIN-AT"),
            json!("LIVE-PLAIN-RT"),
            json!(base + 7_200_000),
            json!(base + 30 * 86_400_000_i64),
            json!(base),
        );
        let creds = read_live_credentials(&root).unwrap();
        assert!(!live_credentials_are_enveloped(&creds));

        // 快照比 live 还新：单持有者会保留快照，双凭据仍必须强制清除。
        let snapshot_marker = base + 60_000;
        let mut dual = dual_account(snapshot_marker, base - 3_600_000);
        assert!(has_dual_credentials(&dual));
        apply_live_credentials(&mut dual, &root, &creds);
        assert_eq!(dual["access_token"], "LIVE-PLAIN-AT");
        assert_eq!(dual["refresh_token"], "LIVE-PLAIN-RT");
        assert_eq!(dual["expiresAt"], base + 7_200_000);
        assert_eq!(dual["refreshedAt"], base);
        assert!(
            dual.get("dual_credentials").is_none(),
            "明文 live 使两族回到同一明文族，必须移除双凭据标记: {dual}"
        );
        assert!(
            dual.get("desktop_credentials").is_none(),
            "双凭据遇到明文 live 必须强制移除客户端快照: {dual}"
        );

        // 非双凭据保持原语义：快照比 live 更新（old > live）→ 旧快照保留。
        let mut single = dual_account(snapshot_marker, base - 3_600_000);
        single.as_object_mut().unwrap().remove("dual_credentials");
        apply_live_credentials(&mut single, &root, &creds);
        assert_eq!(single["access_token"], "LIVE-PLAIN-AT");
        assert!(
            single["desktop_credentials"].is_object(),
            "单持有者：比 live 更新的旧快照必须保留: {single}"
        );
    }

    /// 工具刷新成功落盘前的快照清理：双凭据保留客户端快照族与标记，单持有者清快照。
    #[test]
    fn refresh_success_snapshot_cleanup_respects_dual() {
        let snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "SNAP-ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "SNAP-ENV-RT"},
            "refreshedAt": 222,
            "auth_raw": {"auth": {"lastRefreshTime": 222}},
        });

        let mut dual = json!({
            "id": "acc-dual",
            "uid": "uid-1",
            "access_token": "TOOL-AT",
            "refresh_token": "TOOL-RT",
            "dual_credentials": true,
            "desktop_credentials": snapshot.clone(),
        });
        clear_snapshot_after_tool_refresh(&mut dual);
        assert_eq!(
            dual["desktop_credentials"], snapshot,
            "双凭据：工具刷新只换工具明文族，客户端快照族必须保留: {dual}"
        );
        assert_eq!(dual["dual_credentials"], true);
        assert_eq!(dual["access_token"], "TOOL-AT");

        let mut single = json!({
            "id": "acc-1",
            "uid": "uid-1",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "desktop_credentials": snapshot.clone(),
        });
        clear_snapshot_after_tool_refresh(&mut single);
        assert!(
            single.get("desktop_credentials").is_none(),
            "单持有者：工具刷出的明文是最新一代，旧桌面快照随之作废: {single}"
        );
        assert_eq!(single["access_token"], "PLAIN-AT", "只清快照，不动工具明文");
        assert!(single.get("dual_credentials").is_none());

        // 非对象记录不 panic。
        let mut not_object = json!("not an object");
        clear_snapshot_after_tool_refresh(&mut not_object);
        assert_eq!(not_object, json!("not an object"));
    }

    /// 第 2 步「客户端 live 是否阻塞工具刷新」矩阵：只有单持有者语义才阻塞。
    #[test]
    fn classify_refresh_failure_pins_bare_html_401_and_transport_as_temporary() {
        for temporary in [
            json!({"code": 401, "http_status": 401, "html_response": true, "message": "服务端返回 HTML 错误页：401 Authorization Required"}),
            json!({"code": -1, "message": "error sending request: client error (Connect): tcp connect error: os error 10061"}),
        ] {
            assert_eq!(
                classify_refresh_failure(&temporary),
                RefreshFailure::Temporary,
                "裸 HTML 401 / 传输错误必须判 Temporary（不标 needs_relogin）：{temporary}"
            );
        }
        for revoked in [
            json!({"code": 12153, "message": "invalid_grant"}),
            json!({"code": 401, "http_status": 401, "html_response": true, "auth_invalid_token": true}),
        ] {
            assert_eq!(
                classify_refresh_failure(&revoked),
                RefreshFailure::Revoked,
                "12153 / Bearer invalid_token 提升必须判 Revoked：{revoked}"
            );
        }
    }

    #[test]
    fn client_live_blocks_tool_refresh_matrix() {
        let dual = json!({"uid": "uid-1", "dual_credentials": true});
        let single = json!({"uid": "uid-1"});
        let explicitly_single = json!({"uid": "uid-1", "dual_credentials": false});

        assert!(
            !client_live_blocks_tool_refresh(&dual, true),
            "双凭据 + 客户端信封 live：两族互不干扰，不得停在 skipped_active_client"
        );
        assert!(
            client_live_blocks_tool_refresh(&dual, false),
            "双凭据 + 明文 live：沿用单持有者判定（先回填/占用）"
        );
        assert!(client_live_blocks_tool_refresh(&single, true));
        assert!(client_live_blocks_tool_refresh(&single, false));
        assert!(client_live_blocks_tool_refresh(&explicitly_single, true));
    }

    /// 保活 / 惰性刷新守卫对双凭据自然放行：快照更新不再被当成「不可刷新」。
    #[test]
    fn dual_credentials_pass_refresh_guards() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let plain_marker = snapshot_marker - 60_000;
        let dual = json!({
            "id": "acc-dual",
            "uid": "uid-1",
            "access_token": "TOOL-AT",
            "refresh_token": "TOOL-RT",
            "expiresAt": snapshot_marker - 1_000,
            "refreshedAt": plain_marker,
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "NEW-ENV-AT"},
                "refreshedAt": snapshot_marker,
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        // 守卫链（ensure_fresh_token / run_keepalive_cycle 同一组条件）逐条放行。
        assert!(!crate::modules::account::desktop_snapshot_is_newer(&dual));
        assert!(!has_envelope_credentials(&dual), "工具明文族不是信封");
        assert!(get_str(&dual, "refresh_token").is_some());
        assert!(get_str(&dual, "needs_relogin").is_none());
        assert_eq!(
            auto_refresh_skip_reason(&dual, snapshot_marker),
            None,
            "已过期的双凭据工具明文必须放行自动刷新"
        );

        // 同一数据去掉 dual：旧守卫不得回归（快照更新 → 跳过桌面快照）。
        let mut single = dual.clone();
        single.as_object_mut().unwrap().remove("dual_credentials");
        assert!(crate::modules::account::desktop_snapshot_is_newer(&single));
    }

    /// 隔离 `WB_SWITCH_HOME` 到临时目录，避免测试读写真实 `~/.wb-switch` 与 live auth 文件。
    struct RefreshHomeGuard {
        root: std::path::PathBuf,
        previous: Option<std::ffi::OsString>,
    }

    impl RefreshHomeGuard {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let root = std::env::temp_dir().join(format!(
                "wb-switch-refresh-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).expect("创建临时 home");
            let previous = std::env::var_os(crate::modules::config::HOME_ENV_VAR);
            std::env::set_var(crate::modules::config::HOME_ENV_VAR, &root);
            Self { root, previous }
        }
    }

    impl Drop for RefreshHomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => {
                    std::env::set_var(crate::modules::config::HOME_ENV_VAR, value)
                }
                None => std::env::remove_var(crate::modules::config::HOME_ENV_VAR),
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn envelope_backed_dual_skips_plaintext_rt_refresh() {
        let _serial = crate::modules::at_rest::AT_REST_TEST_MUTEX
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // 与全 crate 改写 `WB_SWITCH_HOME` 的用例共用同一把进程级串行锁。
        let _home_lock = crate::modules::config::test_support::lock_home_env().await;
        let _home = RefreshHomeGuard::new("dual-envelope-authority");
        let base = 1_700_000_000_000_i64;
        let env_at = crate::modules::at_rest::seed_test_key_and_envelope("ENV-SESSION-AT");
        let dual = json!({
            "id": "dual-envelope-authority",
            "uid": "uid-dual-envelope-authority",
            "variant": "cn",
            "access_token": "TOOL-PLAIN-AT",
            "refresh_token": "TOOL-PLAIN-RT",
            "refreshedAt": base,
            "expiresAt": base,
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": env_at,
                "refreshedAt": base + 60_000,
                "auth_raw": {"auth": {"lastRefreshTime": base + 60_000}},
            },
        });

        // 前置确认 fixture 确实解得出客户端明文副本（本地缓存测试密钥，零子进程、零网络）。
        let resolved = crate::modules::at_rest::client_backed_account(&dual)
            .await
            .expect("客户端信封副本应可解出");
        assert_eq!(resolved["access_token"], "ENV-SESSION-AT");
        assert!(resolved.get("refresh_token").is_none());

        // Auto 与 Manual 都不得绕过信封主导守卫去刷顶层明文 RT。
        for refreshed in [
            refresh_account_token(dual.clone()).await,
            refresh_account_token_manual(dual.clone()).await,
        ] {
            assert_eq!(refreshed["refresh_outcome"], "skipped_desktop_snapshot");
            assert_eq!(refreshed["access_token"], "TOOL-PLAIN-AT");
            assert_eq!(refreshed["refresh_token"], "TOOL-PLAIN-RT");
            assert!(refreshed.get("needs_relogin").is_none());
            assert!(refreshed.get("refresh_error").is_none());
        }

        // 惰性刷新（已过期 stale=true）也不刷顶层明文 RT，原样返回账号。
        let ensured = ensure_fresh_token(dual.clone(), &json!({"lazy_refresh_hours": 24})).await;
        assert_eq!(ensured, dual);
    }

    #[tokio::test]
    async fn undecryptable_envelope_falls_back_to_existing_plaintext_guards() {
        let _serial = crate::modules::at_rest::AT_REST_TEST_MUTEX
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // 与全 crate 改写 `WB_SWITCH_HOME` 的用例共用同一把进程级串行锁。
        let _home_lock = crate::modules::config::test_support::lock_home_env().await;
        let _home = RefreshHomeGuard::new("undecryptable-envelope-fallback");
        // 预置测试缓存密钥（仅 Windows 需要），确保后续 fake 信封本地解不开、绝不 spawn 子进程。
        #[cfg(windows)]
        let _seed = crate::modules::at_rest::seed_test_key_and_envelope("SEED");

        let base = 1_700_000_000_000_i64;
        let undecryptable = json!({
            "id": "undecryptable-snapshot",
            "uid": "uid-undecryptable-snapshot",
            "variant": "cn",
            "access_token": "TOOL-PLAIN-AT",
            "refresh_token": "TOOL-PLAIN-RT",
            "refreshedAt": base,
            "needs_relogin": true,
            "needs_relogin_reason": "invalid_grant 12153",
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "not-a-real-envelope"},
                "refreshedAt": base + 60_000,
            },
        });
        assert!(crate::modules::at_rest::client_backed_account(&undecryptable)
            .await
            .is_none());

        // 信封解不出：新守卫不拦截，回落到第 4 步 needs_relogin 守卫（不发网络请求）。
        let refreshed = refresh_account_token(undecryptable.clone()).await;
        assert_eq!(refreshed["refresh_outcome"], "skipped_needs_relogin");
        assert_eq!(refreshed["access_token"], "TOOL-PLAIN-AT");

        let plain = json!({
            "id": "plain-needs-relogin",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "needs_relogin": true,
            "needs_relogin_reason": "invalid_grant 12153",
        });
        let plain_refreshed = refresh_account_token(plain).await;
        assert_eq!(plain_refreshed["refresh_outcome"], "skipped_needs_relogin");
    }
}
