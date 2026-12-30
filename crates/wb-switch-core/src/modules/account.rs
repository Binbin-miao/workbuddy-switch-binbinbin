//! 账号存储：读取/写入 `~/.wb-switch/accounts.json`，与 Python 版共享数据目录。
//!
//! 对照 server.py `load_accounts` / `save_accounts` / `find_account` /
//! `account_display_name` / `account_meta`。
//!
//! ## 持久化与并发（T1 单一根因）
//! - **写入**：所有写者统一走 [`with_accounts_write`]，在 `accounts.lock` 内完成
//!   「重读 → 三态判定 → 修改 → 校验 → 持久化写回」全程，杜绝并发 Lost Update。
//!   锁路径由账号库路径派生，注入路径的写者也自动获得同一把锁。
//! - **三态**：`Missing`（首次使用，允许初始化）/ `Ready`（含合法 `[]`）
//!   / `Unavailable`（空串、半截 JSON、非数组、权限失败）——后者拒绝写入并
//!   原样保留现场，绝不降级成空表覆盖。`*.tmp-*` 残留不是损坏信号，从不参与判定。
//! - **展示读**：[`load_accounts`] 等纯读接口无锁，依赖 tmp+rename 的原子替换，
//!   避免把全仓展示读串行化。
//! - **锁顺序**：`auth-state` → `accounts`（refresh / switch 先持 auth-state，
//!   再进入本模块写路径）。任何调用方不得反向获取，避免 ABBA。

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use crate::modules::config::{accounts_file, atomic_write, norm_ts, now_ms};
use crate::modules::session_link::{self, LockError};
use crate::modules::variant::WbVariant;

/// 判断任意 JSON 值是否为 WorkBuddy 5.6 加密信封对象（`{$wbEncrypted, envelope}`）。
pub fn is_envelope_value(v: &Value) -> bool {
    matches!(v, Value::Object(map) if map.contains_key("$wbEncrypted"))
}

/// 判断字段是否为 WorkBuddy 5.6 加密信封对象（`{$wbEncrypted, envelope}`）。
///
/// 导出导入预览与采集共用同一判定，不要在调用方复制实现。
pub fn is_envelope(v: &Value, key: &str) -> bool {
    v.get(key).is_some_and(is_envelope_value)
}

/// 账号是否持有明文 API 凭据（`access_token` 或 `refresh_token` 为非空字符串）。
///
/// 不看是否过期：过期明文仍属于「API 凭据」，桌面信封只能进 `desktop_credentials`
/// 快照，绝不能覆盖它——否则签到 / 积分等必须用明文 token 的功能会永久失效。
pub fn has_plaintext_credentials(acc: &Value) -> bool {
    ["access_token", "refresh_token"]
        .iter()
        .any(|key| matches!(acc.get(*key), Some(Value::String(s)) if !s.trim().is_empty()))
}

/// 账号是否同时持有两套互不干扰的登录族：工具明文族（顶层 `access_token` /
/// `refresh_token`）与客户端快照族（`desktop_credentials`，可为信封）。
///
/// 缺省/false 即旧的「单持有者」语义：两族共用一条代次链，快照更新就判明文失效。
/// 双凭据账号两族各自刷新自己的族，快照更新不代表工具明文失效。
pub fn has_dual_credentials(acc: &Value) -> bool {
    acc.get("dual_credentials").and_then(Value::as_bool) == Some(true)
}

/// 桌面快照是否确有可用凭据（`access_token` 或 `refresh_token` 至少一个非空）。
///
/// 空壳快照（只剩 `refreshedAt` 之类）不构成「客户端快照族」，不得据此开启双凭据。
fn desktop_snapshot_has_credentials(acc: &Value) -> bool {
    let Some(snapshot) = acc.get("desktop_credentials") else {
        return false;
    };
    secret_value(snapshot, "access_token").is_some()
        || secret_value(snapshot, "refresh_token").is_some()
}

/// 凭据代次标记 = `max(norm_ts(refreshedAt), norm_ts(auth_raw.auth.lastRefreshTime))`,
/// 只保留 >0 的有效时间戳；没有任何标记返回 None。
///
/// 与 `refresh::store_refresh_marker` 同口径：判断桌面快照与 API 明文谁更新时
/// 必须用同一把尺子，否则两侧会各判各的、交替覆盖。
pub fn credentials_marker(acc: &Value) -> Option<i64> {
    let raw_marker = acc.get("auth_raw").and_then(|raw| {
        raw.get("auth")
            .and_then(|auth| auth.get("lastRefreshTime"))
            .or_else(|| raw.get("lastRefreshTime"))
    });
    [norm_ts(acc.get("refreshedAt")), norm_ts(raw_marker)]
        .into_iter()
        .flatten()
        .filter(|timestamp| *timestamp > 0)
        .max()
}

/// 桌面快照是否比账号当前 API 凭据更新：快照无有效标记 → false；
/// API 无标记且快照有 → true；否则比较标记大小。
///
/// 双凭据账号直接返回 false：两族独立，各自刷新自己的族，快照更新不代表工具明文失效
/// （详见 [`has_dual_credentials`]）。
pub fn desktop_snapshot_is_newer(acc: &Value) -> bool {
    if has_dual_credentials(acc) {
        return false;
    }
    let Some(snapshot_marker) = acc
        .get("desktop_credentials")
        .and_then(credentials_marker)
    else {
        return false;
    };
    match credentials_marker(acc) {
        Some(api_marker) => snapshot_marker > api_marker,
        None => true,
    }
}

/// 七个凭据相关字段：切号写 live 时整组取自同一个代次来源，避免明文/信封混拼。
const CREDENTIAL_KEYS: [&str; 7] = [
    "access_token",
    "refresh_token",
    "expiresAt",
    "refreshExpiresAt",
    "refreshedAt",
    "token_type",
    "auth_raw",
];

/// 切号写 live 时，凭据是否应整组取自桌面快照。
///
/// 两个来源：
/// - 单持有者：快照比 API 明文更新（[`desktop_snapshot_is_newer`]）；
/// - 双凭据：账号确有客户端快照族（[`desktop_snapshot_has_credentials`]）时，
///   切号一律把客户端快照写回客户端，即使工具明文族的标记更新。
fn desktop_snapshot_supplies_auth(acc: &Value) -> bool {
    desktop_snapshot_is_newer(acc)
        || (has_dual_credentials(acc) && desktop_snapshot_has_credentials(acc))
}

/// 返回切号写 live 用的「effective 凭据源」副本。
///
/// 桌面快照作凭据源时以账号记录为底、整组替换为快照里存在的凭据字段；快照缺失的键
/// 不回退旧 API 值——旧代 token 混进新一代登录态会被上游判重放 / 401。
/// 凭据源判定见 [`desktop_snapshot_supplies_auth`]（双凭据始终用客户端快照）。
pub fn effective_auth_account(acc: &Value) -> Value {
    if !desktop_snapshot_supplies_auth(acc) {
        return acc.clone();
    }
    let mut effective = acc.clone();
    let Some(map) = effective.as_object_mut() else {
        return effective;
    };
    for key in CREDENTIAL_KEYS {
        map.remove(key);
    }
    if let Some(snapshot) = acc.get("desktop_credentials").and_then(Value::as_object) {
        for key in CREDENTIAL_KEYS {
            if let Some(value) = snapshot.get(key) {
                map.insert(key.to_string(), value.clone());
            }
        }
    }
    effective
}

/// 从扁平的账号/采集记录构造 `desktop_credentials` 快照（只取 7 个凭据键）。
///
/// `access_token` 缺失或无效时返回 `Null`（没有可保存的桌面凭据）；
/// `refreshedAt` 只保留 >0；无 `auth_raw` 时用 `{auth:{lastRefreshTime}}` 留下
/// 最小代次标记，避免快照因缺标记永远被判为「不更新」。
pub fn snapshot_from_record(record: &Value) -> Value {
    let Some(access_token) = secret_value(record, "access_token") else {
        return Value::Null;
    };
    let refreshed_at = norm_ts(record.get("refreshedAt")).filter(|timestamp| *timestamp > 0);
    let mut snapshot = Map::new();
    snapshot.insert("access_token".to_string(), access_token);
    if let Some(refresh_token) = secret_value(record, "refresh_token") {
        snapshot.insert("refresh_token".to_string(), refresh_token);
    }
    for key in ["expiresAt", "refreshExpiresAt"] {
        if let Some(value) = record.get(key).filter(|value| !value.is_null()) {
            snapshot.insert(key.to_string(), value.clone());
        }
    }
    if let Some(timestamp) = refreshed_at {
        snapshot.insert("refreshedAt".to_string(), json!(timestamp));
    }
    if let Some(token_type) = get_str(record, "token_type") {
        snapshot.insert("token_type".to_string(), Value::String(token_type));
    }
    let auth_raw = match record.get("auth_raw").filter(|value| value.is_object()) {
        Some(raw) => raw.clone(),
        None => match refreshed_at {
            Some(timestamp) => json!({"auth": {"lastRefreshTime": timestamp}}),
            None => return Value::Object(snapshot),
        },
    };
    snapshot.insert("auth_raw".to_string(), auth_raw);
    Value::Object(snapshot)
}

/// 采集记录的新桌面快照是否应替换已有快照：新快照须有有效标记且严格更新；
/// 已有记录没有快照视为旧。不更新时返回 None。
fn snapshot_replaces_desktop(record: &Value, existing: &Value) -> Option<Value> {
    let snapshot = snapshot_from_record(record);
    let new_marker = credentials_marker(&snapshot)?;
    match existing
        .get("desktop_credentials")
        .and_then(credentials_marker)
    {
        Some(old_marker) if new_marker <= old_marker => None,
        _ => Some(snapshot),
    }
}

/// 账号库读取三态：把「缺失 / 空串 / 半截 JSON / 非数组 / 权限失败 / 合法数组」
/// 归一为三种写入决策，杜绝把损坏现场误判成空库后覆盖。
enum AccountsState {
    /// 首次使用：主文件不存在，允许初始化。
    Missing,
    /// 有效（含合法 `[]`：用户确实删光了账号）。
    Ready(Vec<Value>),
    /// 不可写：原文件保留，禁止任何覆盖。
    Unavailable(String),
}

/// 三态解析：只认主文件，`*.tmp-*` 残留从不参与判定。
fn read_accounts_state(path: &Path) -> AccountsState {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return AccountsState::Missing,
        Err(error) => return AccountsState::Unavailable(format!("账号库无法读取：{error}")),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(accounts)) => AccountsState::Ready(accounts),
        Ok(_) => AccountsState::Unavailable("账号库不是 JSON 数组，原文件已保留".to_string()),
        Err(error) => {
            AccountsState::Unavailable(format!("账号库已损坏（{error}），原文件已保留"))
        }
    }
}

/// 纯展示型读：无锁（依赖 tmp+rename 的原子替换），不可用一律降级为空列表，
/// 避免把全仓展示读串行化。写入方必须走 [`with_accounts_write`] 的三态判定。
fn load_accounts_from_path(path: &Path) -> Vec<Value> {
    match read_accounts_state(path) {
        AccountsState::Ready(accounts) => accounts,
        AccountsState::Missing | AccountsState::Unavailable(_) => Vec::new(),
    }
}

/// 写入前校验：产出「即将落盘的完整 JSON 文本」，并回验它确为 JSON 数组。
///
/// 旧实现 `to_string_pretty(...).unwrap_or_default()` 在序列化失败时会把**空串**
/// 写进主文件：调用方拿到 `Ok`，账号却全丢了。这里把失败显式化，只有成功
/// 产出完整文本后才进入 `atomic_write`——「报告成功 ⟺ 确实落盘」。
fn serialize_accounts(accounts: &[Value]) -> Result<String, String> {
    let content = serde_json::to_string_pretty(accounts)
        .map_err(|error| format!("账号库序列化失败：{error}"))?;
    match serde_json::from_str::<Value>(&content) {
        Ok(Value::Array(_)) => Ok(content),
        Ok(_) => Err("账号库序列化产物不是 JSON 数组".to_string()),
        Err(error) => Err(format!("账号库序列化产物无效：{error}")),
    }
}

/// 把写路径的可读错误统一成 io::Error，保持 `save_accounts` / `upsert_account` /
/// `save_collected_account` 既有对外签名不变（不牵动全仓调用点）。
fn as_io_error(reason: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, reason)
}

fn save_accounts_to_path(path: &Path, accounts: &[Value]) -> std::io::Result<()> {
    let content = serialize_accounts(accounts).map_err(as_io_error)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(path, &content)
}

/// 账号库写锁：与账号库同目录的 `accounts.lock`，职责单一。
///
/// 刻意不复用 `auth-state.lock`：后者是 refresh / export 的事务锁，
/// `try_auth` fail-fast、`wait_auth` 最长 30s，会让轻写者收到 AUTH_STATE_BUSY
/// 或无谓等待。两把锁的生命周期与重试语义都不相同。
fn accounts_lock_file(path: &Path) -> std::path::PathBuf {
    path.with_file_name("accounts.lock")
}

const ACCOUNTS_LOCK_RETRY: usize = 25;
const ACCOUNTS_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// 进程内写串行化：Windows 上同一进程多线程并发 `CreateFile(accounts.lock)` 会
/// 偶发 `ERROR_ACCESS_DENIED(5)`，被 `try_lock_file` 归类成「无法建立互斥」而
/// 立即失败（实测并发写必现）。这一层把同进程写者排成队，跨进程仍由文件锁负责。
/// 两层锁顺序固定「进程内 Mutex → 跨进程文件锁」，所有写者一致，无反向获取。
static ACCOUNTS_WRITE_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 取进程内写锁；前一个写者 panic 时恢复锁而非让整条写队列永久中毒。
fn lock_accounts_in_process() -> std::sync::MutexGuard<'static, ()> {
    ACCOUNTS_WRITE_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 有界重试取锁：仅「被占用」重试，「无法建立互斥」立即失败——没有互斥保证
/// 时绝不继续写。与 `session_link::acquire_link_store_lock` 同一口径。
fn acquire_accounts_lock(path: &Path) -> Result<session_link::FileLock, String> {
    let lock_path = accounts_lock_file(path);
    for _ in 0..ACCOUNTS_LOCK_RETRY {
        match session_link::try_lock_file(&lock_path) {
            Ok(lock) => return Ok(lock),
            Err(LockError::Busy) => std::thread::sleep(ACCOUNTS_LOCK_RETRY_INTERVAL),
            Err(LockError::Unavailable(reason)) => {
                return Err(format!("账号库暂时不可用：{reason}"));
            }
        }
    }
    Err("账号库正被其它操作占用，请稍后重试".to_string())
}

/// 账号库读改写：在 `accounts.lock` 内重读、三态判定、修改、校验、持久化写回。
///
/// 存储不可用时直接失败：不得降级成空表覆盖损坏现场（零数据丢失）。
/// 纯展示读无需走这里，见 [`load_accounts`]。
pub fn with_accounts_write<T>(
    path: &Path,
    mutate: impl FnOnce(&mut Vec<Value>) -> Result<T, String>,
) -> Result<T, String> {
    let _process_guard = lock_accounts_in_process();
    let _file_guard = acquire_accounts_lock(path)?;
    let mut accounts = match read_accounts_state(path) {
        AccountsState::Missing => Vec::new(),
        AccountsState::Ready(accounts) => accounts,
        AccountsState::Unavailable(reason) => return Err(reason),
    };
    let outcome = mutate(&mut accounts)?;
    save_accounts_to_path(path, &accounts).map_err(|error| format!("账号库保存失败：{error}"))?;
    Ok(outcome)
}

fn find_account_in(accounts: &[Value], account_id: &str) -> Option<Value> {
    accounts
        .iter()
        .find(|account| {
            account.get("id").and_then(Value::as_str) == Some(account_id)
                || account.get("uid").and_then(Value::as_str) == Some(account_id)
        })
        .cloned()
}

fn delete_account_from_path(path: &Path, account_id: &str) -> Result<(), String> {
    with_accounts_write(path, |accounts| {
        let before = accounts.len();
        accounts.retain(|account| account.get("id").and_then(Value::as_str) != Some(account_id));
        if accounts.len() == before {
            return Err("账号不存在".to_string());
        }
        Ok(())
    })
}

/// 在内存账号列表中标记「自动日常对话暂停」（纯内存，只写 3 个标记键，不动凭据等其它字段）。
pub fn set_chat_auto_disabled_in(
    accounts: &mut [Value],
    account_key: &str,
    reason: &str,
) -> Result<(), String> {
    let account = accounts
        .iter_mut()
        .find(|a| {
            get_str(a, "id").as_deref() == Some(account_key)
                || get_str(a, "uid").as_deref() == Some(account_key)
        })
        .ok_or_else(|| "账号不存在".to_string())?;
    let obj = account
        .as_object_mut()
        .ok_or_else(|| "账号不存在".to_string())?;
    obj.insert("chat_auto_disabled".to_string(), Value::Bool(true));
    obj.insert("chat_auto_disabled_at".to_string(), now_ms().into());
    obj.insert(
        "chat_auto_disabled_reason".to_string(),
        Value::String(reason.to_string()),
    );
    Ok(())
}

/// 持久化标记「自动日常对话暂停」（走 `with_accounts_write` 的进程锁 + 文件锁）。
pub fn set_chat_auto_disabled(account_key: &str, reason: &str) -> Result<(), String> {
    with_accounts_write(&accounts_file(), |accounts| {
        set_chat_auto_disabled_in(accounts, account_key, reason)
    })
}

/// 读取账号库；文件缺失或损坏返回空列表。
pub fn load_accounts() -> Vec<Value> {
    load_accounts_from_path(&accounts_file())
}

/// 指定工具存储根下的账号库路径（会话操作等注入路径的场景用）。
pub fn accounts_file_in(store_root: &Path) -> std::path::PathBuf {
    store_root.join("accounts.json")
}

/// 读取指定账号库文件；文件缺失或损坏返回空列表。
pub fn load_accounts_at(path: &Path) -> Vec<Value> {
    load_accounts_from_path(path)
}

/// 写回账号库（锁内三态校验 + 持久化原子写），保持原 JSON 数组结构。
pub fn save_accounts(accounts: &[Value]) -> std::io::Result<()> {
    with_accounts_write(&accounts_file(), |store| {
        *store = accounts.to_vec();
        Ok(())
    })
    .map_err(as_io_error)
}

/// 按 id 或 uid 查找账号。
pub fn find_account(account_id: &str) -> Option<Value> {
    find_account_in(&load_accounts(), account_id)
}

/// 从 profile_raw 读取官方手机号（仅接受非空字符串）。
///
/// 手机号不落库、每次实时读取，避免与官方数据产生第二份副本。
fn profile_phone_number(acc: &Value) -> Option<String> {
    acc.get("profile_raw")
        .and_then(|p| p.get("phoneNumber"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 账号展示名：按本地 `displayField` 选择（note / phone / nickname），
/// 兜底 email → nickname → uid → unknown。
///
/// `displayField` 缺失或取值异常时行为与改造前一致（email → nickname → uid）。
pub fn account_display_name(acc: &Value) -> String {
    let by_field = match get_str(acc, "displayField").as_deref() {
        Some("note") => get_str(acc, "note"),
        Some("phone") => profile_phone_number(acc),
        _ => None,
    };
    by_field
        .or_else(|| get_str(acc, "email"))
        .or_else(|| get_str(acc, "nickname"))
        .or_else(|| get_str(acc, "uid"))
        .unwrap_or_else(|| "unknown".to_string())
}

/// 账号的展示元数据（不泄露 token）。对照 server.py `account_meta`。
/// 展示字段一律走 `display_value`：WorkBuddy 5.6 起 nickname/phoneNumber 可能是
/// 加密信封对象，裸透传会导致前端 React error #31（白屏）。
pub fn account_meta(acc: &Value) -> Value {
    json!({
        "id": display_value(acc, "id"),
        "uid": display_value(acc, "uid"),
        "email": display_value(acc, "email"),
        "nickname": display_value(acc, "nickname"),
        "phoneNumber": profile_phone_number(acc).map(Value::String).unwrap_or(Value::Null),
        "note": display_value(acc, "note"),
        "displayField": display_value(acc, "displayField"),
        "enterpriseName": display_value(acc, "enterpriseName"),
        "expiresAt": display_value(acc, "expiresAt"),
        "refreshExpiresAt": display_value(acc, "refreshExpiresAt"),
        "refreshedAt": display_value(acc, "refreshedAt"),
        "createdAt": display_value(acc, "createdAt"),
        "needsRelogin": acc.get("needs_relogin").and_then(|v| v.as_bool()) == Some(true),
        "needsReloginReason": display_value(acc, "needs_relogin_reason"),
        // 刷新瞬态结果只存在于本次返回对象；落库前已剥离，列表读取时为 null。
        "refreshOutcome": display_value(acc, "refresh_outcome"),
        "refreshError": display_value(acc, "refresh_error"),
        // 企业版标记（issue #167）：读取时判定，供前端展示「企业版」徽标，历史数据零迁移。
        "isEnterprise": is_enterprise_account(acc),
        // 档位随元数据下发，供宿主按档位过滤列表（缺省国内版，历史数据零迁移）。
        "variant": variant_of(acc).as_str(),
        // 双凭据标记（工具明文族 + 客户端快照族并行）：只读元数据，供后续展示/诊断。
        "dualCredentials": has_dual_credentials(acc),
    })
}

/// 取非空字符串字段；空/缺失返回 None。
pub fn get_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 展示型字段安全读取：标量原样返回；对象/数组（如 WorkBuddy 5.6 引入的
/// `{$wbEncrypted, envelope}` 加密信封）折叠为 Null，避免对象漏进前端
/// 被当作 React 子节点渲染导致整树卸载（白屏）。
pub fn display_value(acc: &Value, key: &str) -> Value {
    match acc.get(key) {
        Some(v @ (Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null)) => v.clone(),
        _ => Value::Null,
    }
}

/// 字段值读取：接受明文字符串或 WorkBuddy 5.6 加密信封对象，其他类型返回 None。
/// 信封在本机同一 keyblob 下可由 WorkBuddy 自行解密，导入与切换写回时需原样保留。
/// 空白字符串按「没有值」处理（与 `get_str` 的空值语义一致）：否则 auth 文件里的
/// `"accessToken": ""` 会被判为已有 token，导入一条空凭据账号。
pub fn secret_value(v: &Value, key: &str) -> Option<Value> {
    match v.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(Value::String(s.clone())),
        Some(o @ Value::Object(map)) if map.contains_key("$wbEncrypted") => Some(o.clone()),
        _ => None,
    }
}

/// 账号档位：显式 `variant` 字段优先，缺失时按 `domain` 后缀兜底，缺省国内版。
pub fn variant_of(acc: &Value) -> WbVariant {
    WbVariant::from_account(acc)
}

/// 企业 ID 字段读取（兼容 camelCase `enterpriseId` 与 snake_case `enterprise_id`）。
///
/// 官方客户端以该字段是否存在分流个人版 / 企业版积分接口（issue #167）；
/// 请求头（[`build_auth_headers`]）与积分查询共用同一字段口径，不要各写一份。
pub fn enterprise_id_of(account: &Value) -> Option<String> {
    get_str(account, "enterpriseId").or_else(|| get_str(account, "enterprise_id"))
}

/// 是否企业版账号：有企业 ID 直接命中；历史备份可能只带
/// `type ∈ {ultimate, exclusive}` 而缺 ID（对齐 WorkDaddy 兜底判定），
/// 这类账号仍需走企业分流，取数前补拉企业 ID。
pub fn is_enterprise_account(account: &Value) -> bool {
    enterprise_id_of(account).is_some()
        || matches!(
            get_str(account, "type").as_deref(),
            Some("ultimate" | "exclusive")
        )
}

/// 合并采集结果时保留已有档位：已入库的档位不得因再次采集而丢失。
/// 采集结果自带档位时以它为准（记录里的凭据来自该档位）。
fn inherit_existing_variant(existing: &Value, collected: &mut Value) {
    if get_str(collected, "variant").is_none() {
        if let Some(variant) = get_str(existing, "variant") {
            collected["variant"] = Value::String(variant);
        }
    }
}

/// 返回可用于 UID 缺失场景的真实邮箱。历史展示占位值不参与身份匹配。
fn identity_email(account: &Value) -> Option<String> {
    let email = get_str(account, "email")?;
    if !email.contains('@')
        || email.eq_ignore_ascii_case("unknown")
        || email == "手动添加"
        || get_str(account, "nickname").as_deref() == Some(email.as_str())
        || get_str(account, "uid").as_deref() == Some(email.as_str())
    {
        return None;
    }
    Some(email.to_ascii_lowercase())
}

/// 按稳定身份将采集结果合并到账号列表，并返回最终持久化的账号。
///
/// 非空 UID 始终优先；仅当新账号没有 UID 时，才使用真实邮箱兜底。
/// 命中已有身份时保留本地 id，避免调用方持有的账号引用失效。
pub fn upsert_collected_account(accounts: &mut Vec<Value>, mut collected: Value) -> Value {
    let collected_uid = get_str(&collected, "uid");
    let collected_email = identity_email(&collected);
    let matches_identity = |existing: &Value| {
        if let Some(uid) = collected_uid.as_deref() {
            return get_str(existing, "uid").as_deref() == Some(uid);
        }
        collected_email
            .as_deref()
            .is_some_and(|email| identity_email(existing).as_deref() == Some(email))
    };

    let matching_indexes: Vec<usize> = accounts
        .iter()
        .enumerate()
        .filter_map(|(index, existing)| matches_identity(existing).then_some(index))
        .collect();

    if let Some(&first_index) = matching_indexes.first() {
        let existing = &accounts[first_index];

        // WorkBuddy 5.6 加密态保护：本机重导入得到的是加密信封 token；若已有
        // 记录持有明文 API 凭据（OAuth 扫码所得，不论是否过期），不得让信封
        // 覆盖明文——否则 UI 每次自动 importLocal 都会把扫码凭据冲掉，签到/积分
        // 等需要明文 token 的功能随之失效。桌面信封只进 `desktop_credentials`
        // 快照（供切号写 live 取最新一代），API 字段与失效标记一律不动。
        if is_envelope(&collected, "access_token") && has_plaintext_credentials(existing) {
            let mut preserved = existing.clone();
            if let Some(snapshot) = snapshot_replaces_desktop(&collected, existing) {
                preserved["desktop_credentials"] = snapshot;
            }
            if get_str(&preserved, "id").is_none() {
                // 凭据保护短路时也修复缺失的本地 id，但不动任何 token 或展示字段。
                preserved["id"] = get_str(&collected, "id")
                    .map(Value::String)
                    .unwrap_or_else(|| Value::String(uuid::Uuid::new_v4().to_string()));
            }
            accounts[first_index] = preserved.clone();
            return preserved;
        }
        // 以凭据是否真的变化（新 token）判定「新凭据」：同一份凭据重复采集
        // 不得洗掉已落库的失效标记（否则被吊销的同一 token 会被永久当新凭据）。
        let credentials_changed = secret_value(&collected, "access_token")
            != secret_value(existing, "access_token")
            || secret_value(&collected, "refresh_token") != secret_value(existing, "refresh_token");
        let collected_has_plaintext = has_plaintext_credentials(&collected);
        if let Some(obj) = collected.as_object_mut() {
            if credentials_changed {
                // 新采集/扫码登录代表拿到了一份新凭据：清掉旧的失效标记，
                // 否则重新登录后的账号仍会被历史 needs_relogin 挡住保活。
                for key in [
                    "needs_relogin",
                    "needs_relogin_reason",
                    "session_revoked",
                    "refresh_failed_at",
                    "refresh_failed_reason",
                    "chat_auto_disabled",
                    "chat_auto_disabled_at",
                    "chat_auto_disabled_reason",
                ] {
                    obj.remove(key);
                }
                // 双凭据：重新扫码只换工具明文族，客户端快照族（信封）原样保留，
                // 两族此后各自刷新、互不覆盖。没有可用快照、或本次采集本身只有
                // 信封（无工具明文族）时退回单持有者语义，不得凭历史快照置 dual。
                let preserved_snapshot = (desktop_snapshot_has_credentials(existing)
                    && collected_has_plaintext)
                .then(|| existing.get("desktop_credentials").cloned())
                .flatten();
                match preserved_snapshot {
                    Some(snapshot) => {
                        obj.insert("desktop_credentials".to_string(), snapshot);
                        obj.insert("dual_credentials".to_string(), json!(true));
                    }
                    None => {
                        obj.remove("dual_credentials");
                    }
                }
            } else {
                // 凭据未变：保留已有记录的失效状态，不让重复导入把它抹掉。
                for key in [
                    "needs_relogin",
                    "needs_relogin_reason",
                    "session_revoked",
                    "refresh_failed_at",
                    "refresh_failed_reason",
                    "chat_auto_disabled",
                    "chat_auto_disabled_at",
                    "chat_auto_disabled_reason",
                ] {
                    if let Some(value) = existing.get(key) {
                        obj.insert(key.to_string(), value.clone());
                    }
                }
                // 凭据未变也不是新登录：保留原有刷新基线，不丢 20h 间隔与阈值证据。
                if obj.get("refreshedAt").is_none() {
                    if let Some(value) = existing.get("refreshedAt").filter(|value| !value.is_null())
                    {
                        obj.insert("refreshedAt".to_string(), value.clone());
                    }
                }
                // 凭据未变且采集自身未带快照：保留已有桌面快照。
                if obj.get("desktop_credentials").is_none() {
                    if let Some(snapshot) = existing.get("desktop_credentials") {
                        obj.insert("desktop_credentials".to_string(), snapshot.clone());
                    }
                }
                // 双凭据标记随记录继承：重复采集不得把它洗回单持有者。
                if !obj.contains_key("dual_credentials") && has_dual_credentials(existing) {
                    obj.insert("dual_credentials".to_string(), json!(true));
                }
            }
        }
        if credentials_changed && collected.get("refreshedAt").is_none() {
            // 新凭据入库补刷新基线，供 live 更新判定与 20h 最小间隔使用。
            collected["refreshedAt"] = json!(now_ms());
        }
        // 展示字段兜底：新采集为信封时保留已有记录的明文展示值。
        for key in ["nickname", "email", "enterpriseName"] {
            if is_envelope(&collected, key) {
                if let Some(v) = existing.get(key) {
                    collected[key] = v.clone();
                }
            }
        }
        // 本地展示字段（备注 / 显示选择）不来自官方采集：采集结果缺失时保留已有值。
        for key in ["note", "displayField"] {
            if collected.get(key).is_none() {
                if let Some(v) = existing.get(key) {
                    collected[key] = v.clone();
                }
            }
        }

        if let Some(existing_id) = get_str(existing, "id") {
            collected["id"] = Value::String(existing_id);
        } else if get_str(&collected, "id").is_none() {
            // 同 uid 的历史记录也可能缺 id；命中覆盖分支时同样维持账号库不变量。
            collected["id"] = Value::String(uuid::Uuid::new_v4().to_string());
        }
        if get_str(&collected, "uid").is_none() {
            if let Some(existing_uid) = existing.get("uid").cloned() {
                collected["uid"] = existing_uid;
            }
        }
        if let Some(created_at) = existing.get("createdAt").cloned() {
            collected["createdAt"] = created_at;
        }
        inherit_existing_variant(existing, &mut collected);

        for index in matching_indexes.into_iter().rev() {
            accounts.remove(index);
        }
        accounts.insert(first_index.min(accounts.len()), collected.clone());
    } else {
        // 追加分支同样保证入库记录带 id（账号库不允许无 id 记录）。
        if get_str(&collected, "id").is_none() {
            collected["id"] = Value::String(uuid::Uuid::new_v4().to_string());
        }
        if collected.get("refreshedAt").is_none() {
            // 新账号补刷新基线，避免首次采集后无标记被旧 live 凭据反向覆盖。
            collected["refreshedAt"] = json!(now_ms());
        }
        accounts.push(collected.clone());
    }

    collected
}

/// 使用统一身份规则保存采集到的账号。
pub fn save_collected_account(collected: Value) -> std::io::Result<Value> {
    with_accounts_write(&accounts_file(), |accounts| {
        Ok(upsert_collected_account(accounts, collected))
    })
    .map_err(as_io_error)
}

/// 按 id 覆盖；id 缺失或未命中时按 uid 回退覆盖，仍未命中则补 id 追加。
pub fn upsert_account(updated: &Value) -> std::io::Result<()> {
    with_accounts_write(&accounts_file(), |accounts| {
        upsert_account_in(accounts, updated);
        Ok(())
    })
    .map_err(as_io_error)
}

/// 备注长度上限（字符数），与前端输入框 maxLength 保持一致。
const NOTE_MAX_CHARS: usize = 24;

/// 更新账号的本地展示字段：`note`（字符串或 null=清空）与 `displayField`。
///
/// 只触碰本地展示字段，不修改 uid / token / profile_raw 等官方数据。
/// 先整体校验再写入，避免部分更新。返回更新后的 `account_meta`。
pub fn update_account_display(account_id: &str, patch: &Value) -> Result<Value, String> {
    let updated = with_accounts_write(&accounts_file(), |accounts| {
        update_account_display_in(accounts, account_id, patch)
    })?;
    Ok(account_meta(&updated))
}

/// 更新账号展示字段的内存实现（不落盘，便于单测）。
///
/// 校验失败时不修改任何记录；成功时返回更新后的完整记录。
pub fn update_account_display_in(
    accounts: &mut [Value],
    account_id: &str,
    patch: &Value,
) -> Result<Value, String> {
    let index = accounts
        .iter()
        .position(|a| get_str(a, "id").as_deref() == Some(account_id))
        .ok_or_else(|| "账号不存在".to_string())?;

    let note_update = match patch.get("note") {
        None => None,
        Some(Value::Null) => Some(Value::Null),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(Value::Null)
            } else if trimmed.chars().count() > NOTE_MAX_CHARS {
                return Err(format!("备注不能超过 {NOTE_MAX_CHARS} 个字符"));
            } else {
                Some(Value::String(trimmed.to_string()))
            }
        }
        Some(_) => return Err("备注格式无效".to_string()),
    };
    let field_update = match patch.get("displayField") {
        None => None,
        Some(value) => {
            let field = value.as_str().unwrap_or("");
            if !matches!(field, "nickname" | "phone" | "note") {
                return Err("显示字段无效".to_string());
            }
            Some(Value::String(field.to_string()))
        }
    };

    let obj = accounts[index]
        .as_object_mut()
        .ok_or_else(|| "账号记录损坏".to_string())?;
    if let Some(note) = note_update {
        obj.insert("note".to_string(), note);
    }
    if let Some(field) = field_update {
        obj.insert("displayField".to_string(), field);
    }

    Ok(accounts[index].clone())
}

/// 覆盖写入的内存实现：按 id 覆盖；id 缺失或未命中时回退按 uid 收敛到已有
/// 记录；仍无归属才追加，且追加前补 id。
///
/// 无 id 但有 uid 的历史记录按 uid 覆盖，并在原记录上补 id；新追加记录也补 id。
/// 两种身份都缺失的旧记录无法在此处安全关联到原行，导入入口会先生成 id。
fn upsert_account_in(accounts: &mut Vec<Value>, updated: &Value) {
    let id = get_str(updated, "id");
    let uid = get_str(updated, "uid");
    let id_matched_index = id.as_deref().and_then(|id| {
        accounts
            .iter()
            .position(|a| get_str(a, "id").as_deref() == Some(id))
    });
    let uid_matched_index = id_matched_index
        .is_none()
        .then(|| {
            uid.as_deref().and_then(|uid| {
                accounts
                    .iter()
                    .position(|a| get_str(a, "uid").as_deref() == Some(uid))
            })
        })
        .flatten();
    let matched_index = id_matched_index.or(uid_matched_index);

    if let Some(index) = matched_index {
        let mut next = updated.clone();
        inherit_existing_variant(&accounts[index], &mut next);
        // 本地展示字段（备注 / 显示选择）不从官方数据来：updated 缺失时保留已有值。
        if let Some(obj) = next.as_object_mut() {
            for key in ["note", "displayField"] {
                if !obj.contains_key(key) {
                    if let Some(v) = accounts[index].get(key) {
                        obj.insert(key.to_string(), v.clone());
                    }
                }
            }
        }
        // uid 回退时保留本地稳定 id，即使刷新对象携带了另一 id；历史脏数据
        // 的空 id 不继承，优先保留刷新对象的有效 id，否则生成新 id。
        if uid_matched_index.is_some() {
            if let Some(existing_id) = get_str(&accounts[index], "id") {
                next["id"] = Value::String(existing_id);
            }
        }
        if get_str(&next, "id").is_none() {
            next["id"] = Value::String(uuid::Uuid::new_v4().to_string());
        }
        accounts[index] = next;
        return;
    }

    let mut appended = updated.clone();
    if get_str(&appended, "id").is_none() {
        appended["id"] = Value::String(uuid::Uuid::new_v4().to_string());
    }
    accounts.push(appended);
}

/// 明文凭据不可用于 API 的统一拦截：`access_token` 为加密信封，或明文代次已落后于
/// 桌面快照（被 WorkBuddy 客户端刷新轮换）时，返回可读错误文案；否则 `None`。
///
/// 信封 token 无法解出明文，不能用于签到 / 积分 / 旅行等 API 请求；此前会经
/// [`build_auth_headers`] 的 `unwrap_or_default()` 兜底成空 `Bearer`，被网关
/// 401 后再把 HTML 错误页原样回显到界面（issue #94）。明文代次落后于桌面快照时，
/// 旧令牌已被客户端轮换作废，继续使用不仅会 401，还可能让服务端把重放判作会话
/// 吊销（波及当前登录代次）。需要账号身份的请求发出前应先用本函数短路。
pub fn envelope_token_error(account: &Value) -> Option<String> {
    if is_envelope(account, "access_token") {
        return Some(
            "该账号凭据为 WorkBuddy 加密信封态，无法直接调用签到 / 积分 / Token 统计等接口；\
             切换功能不受影响，如需上述功能请删除该账号后改用「OAuth 扫码添加」获取明文凭据。"
                .to_string(),
        );
    }
    if desktop_snapshot_is_newer(account) {
        return Some(
            "该账号最新凭据由 WorkBuddy 客户端刷新并加密托管，账号库里的旧明文凭据已失效；\
             为避免旧令牌触发会话吊销，已暂停积分 / 签到等接口调用。\
             切换账号与客户端登录不受影响，如需恢复请在账号页重新扫码登录。"
                .to_string(),
        );
    }
    None
}

/// 判断响应是否属于「鉴权 token 失效」（需要刷新 token 后重试）。
///
/// 只认精确鉴权信号，避免业务提示（如「活动已过期」「token 数量已达上限」「4010 错误」）
/// 或权限拒绝（`403`）触发无意义的 RT 刷新（12153 误标吊销）：
/// - `code == 10085`（含字符串 `"10085"`，顶层 `code` 或 `data.code`）→ `false`（网关 WAF 指纹拦截）；
/// - `auth_invalid_token == true`（网关 `WWW-Authenticate: Bearer invalid_token` 提升标记）→ `true`；
/// - `html_response == true` 或 `message` 含 `服务端返回 HTML 错误页`（未提升的裸 HTML 风控页，
///   如 APISIX/openresty 裸 401）→ `false`，不触发刷 RT，也不让 `daily_chat` 误判鉴权失效停用对话；
/// - `code == 12153`（顶层或 `data.code`，明确会话吊销业务码）→ `true`；
/// - `http_status == 401` 或 `code == 401`（数值或字符串，顶层 `code` 或 `data.code`）→ `true`；
/// - message / msg / data.message / data.msg 第一个非空字符串（转小写）包含精确短语：
///   `invalid_token` / `expired_token` / `token expired` / `token is expired` /
///   `token invalid` / `invalid access token` / `session has been revoked` → `true`；
/// - 其余一律 `false`（含 `code == 403` / `http_status == 403`）。
pub fn is_auth_token_invalid(resp: &Value) -> bool {
    fn parse_code(v: &Value) -> Option<i64> {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    }

    let codes = [
        resp.get("code"),
        resp.get("data").and_then(|data| data.get("code")),
    ];
    if codes.iter().flatten().filter_map(|v| parse_code(v)).any(|c| c == 10085) {
        return false;
    }
    if resp.get("auth_invalid_token").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let data = resp.get("data");
    let raw_message = [
        resp.get("message").and_then(Value::as_str),
        resp.get("msg").and_then(Value::as_str),
        data.and_then(|d| d.get("message")).and_then(Value::as_str),
        data.and_then(|d| d.get("msg")).and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or("");
    let is_html_response = resp.get("html_response").and_then(Value::as_bool) == Some(true)
        || raw_message.contains("服务端返回 HTML 错误页");
    if is_html_response {
        return false;
    }
    let parsed_codes: Vec<i64> = codes.iter().flatten().filter_map(|v| parse_code(v)).collect();
    if parsed_codes.contains(&12153) {
        return true;
    }
    if resp.get("http_status").and_then(|v| parse_code(v)) == Some(401)
        || parsed_codes.contains(&401)
    {
        return true;
    }
    let message = raw_message.to_lowercase();
    [
        "invalid_token",
        "expired_token",
        "token expired",
        "token is expired",
        "token invalid",
        "invalid access token",
        "session has been revoked",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

/// 构造与官方对齐的请求头。对照 server.py `build_auth_headers`。
///
/// 注意：`access_token` 为加密信封对象时 `get_str` 取不到值，这里会产出空
/// `Bearer`——调用方必须先用 [`envelope_token_error`] 拦截，不要把空凭据
/// 真的发出去（issue #94）。
pub fn build_auth_headers(account: &Value) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        format!(
            "Bearer {}",
            get_str(account, "access_token").unwrap_or_default()
        ),
    );
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    if let Some(uid) = get_str(account, "uid") {
        headers.insert("X-User-Id".to_string(), uid);
    }
    if let Some(eid) = enterprise_id_of(account) {
        headers.insert("X-Enterprise-Id".to_string(), eid.clone());
        headers.insert("X-Tenant-Id".to_string(), eid);
    }
    if let Some(domain) = get_str(account, "domain") {
        headers.insert("X-Domain".to_string(), domain);
    }
    headers
}

/// 删除账号（按 id）。
pub fn delete_account(account_id: &str) -> Result<(), String> {
    delete_account_from_path(&accounts_file(), account_id)
}

/// 导入本机当前账号（从该档位的登录态文件读取）。
pub fn import_local(variant: WbVariant) -> Result<Value, String> {
    let acc = crate::modules::auth_file::import_from_auth_file(variant)
        .ok_or("未读取到本地 WorkBuddy 登录信息")?;
    let saved = save_collected_account(acc).map_err(|e| e.to_string())?;
    Ok(account_meta(&saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn is_auth_token_invalid_matches_only_precise_signals() {
        for positive in [
            json!({"code": 401}),
            json!({"code": "401"}),
            json!({"data": {"code": 401}}),
            json!({"data": {"code": "401"}}),
            json!({"http_status": 401}),
            json!({"http_status": "401"}),
            json!({"code": 0, "auth_invalid_token": true}),
            json!({"auth_invalid_token": true, "html_response": true, "http_status": 401, "code": 401}),
            json!({"code": 12153}),
            json!({"data": {"code": "12153"}}),
            json!({"message": "Invalid_Token"}),
            json!({"msg": "expired_token"}),
            json!({"data": {"message": "Token Expired"}}),
            json!({"data": {"msg": "token is expired"}}),
            json!({"message": "token invalid"}),
            json!({"message": "invalid access token"}),
            json!({"message": "Session has been revoked"}),
            json!({"message": "", "data": {"msg": "token expired"}}),
        ] {
            assert!(is_auth_token_invalid(&positive), "应判为 token 失效: {positive}");
        }

        for negative in [
            // 裸网关 HTML 401（无 WWW-Authenticate 提升标记）是风控/边缘故障，不刷 RT、不误停用。
            json!({"code": 401, "http_status": 401, "html_response": true}),
            json!({"code": 401, "http_status": 401, "html_response": true, "message": "服务端返回 HTML 错误页：401 Authorization Required"}),
            json!({"code": 401, "http_status": 401, "message": "服务端返回 HTML 错误页：401 Authorization Required"}),
            json!({"code": 502, "http_status": 502, "html_response": true, "message": "服务端返回 HTML 错误页：502 Bad Gateway"}),
            json!({"code": -1, "message": "error sending request"}),
            json!({"code": 10085, "html_response": true, "http_status": 401}),
            json!({"code": 10085, "msg": "请求不合法"}),
            json!({"code": "10085", "http_status": 401}),
            json!({"data": {"code": 10085}}),
            json!({"code": 403, "http_status": 403, "message": "forbidden"}),
            json!({"http_status": 403}),
            json!({"code": 10011, "message": "活动已过期"}),
            json!({"code": 1, "message": "签到活动已过期，请刷新"}),
            json!({"code": 1, "message": "token 数量已达上限"}),
            json!({"code": 1, "message": "4010 错误"}),
            json!({"code": 1, "message": "错误码 40181"}),
            json!({"code": 1, "message": "登录人数过多"}),
            json!({"code": 1, "message": "登录已失效"}),
            json!({"code": 1, "message": "token 过期"}),
            json!({"code": 1, "message": "unauthorized operation"}),
            json!({"code": 0, "message": "ok"}),
            json!({}),
        ] {
            assert!(
                !is_auth_token_invalid(&negative),
                "不应误判为 token 失效: {negative}"
            );
        }
    }

    /// 回归 issue #94：信封凭据要能被识别并给出可读错误，明文/缺字段不误报。
    #[test]
    fn envelope_token_error_only_fires_on_envelope_access_token() {
        let envelope = json!({
            "id": "a1",
            "access_token": {"$wbEncrypted": true, "envelope": "…"},
            "refresh_token": {"$wbEncrypted": true, "envelope": "…"},
        });
        let err = envelope_token_error(&envelope).expect("信封 access_token 应返回错误");
        assert!(err.contains("信封"), "错误文案应可读：{err}");
        assert!(err.contains("OAuth"), "应给出扫码重新添加的指引：{err}");

        let plain = json!({"id": "a2", "access_token": "SECRET", "refresh_token": "R"});
        assert!(envelope_token_error(&plain).is_none(), "明文凭据不应报错");

        let legacy = json!({"id": "a3"});
        assert!(
            envelope_token_error(&legacy).is_none(),
            "缺 access_token 的历史账号不在此拦截（保持既有行为）"
        );
    }

    /// 明文凭据代次落后于桌面快照（官方客户端已刷新轮换并加密托管）时，
    /// 也必须在发请求前短路，避免旧令牌触发 401 与会话吊销。
    #[test]
    fn envelope_token_error_blocks_plaintext_older_than_desktop_snapshot() {
        let api_marker = 1_700_000_000_000_i64;
        let snapshot_marker = api_marker + 60_000;
        let stale_plaintext = json!({
            "id": "stale-plain",
            "access_token": "OLD_AT",
            "refresh_token": "OLD_RT",
            "refreshedAt": api_marker,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": true, "envelope": "…"},
                "refreshedAt": snapshot_marker,
            },
        });
        let err = envelope_token_error(&stale_plaintext).expect("旧明文应被拦截");
        assert!(err.contains("托管"), "文案应说明已被客户端托管: {err}");
        assert!(err.contains("重新扫码"), "文案应给出恢复指引: {err}");

        // 明文更新（或刷新后标记追平）→ 不再拦截。
        let mut fresh_plaintext = stale_plaintext.clone();
        fresh_plaintext["refreshedAt"] = json!(snapshot_marker + 1);
        assert!(envelope_token_error(&fresh_plaintext).is_none());
        let mut equal_marker = stale_plaintext.clone();
        equal_marker["refreshedAt"] = json!(snapshot_marker);
        assert!(envelope_token_error(&equal_marker).is_none());

        // 无桌面快照 → 保持明文可用。
        let no_snapshot = json!({
            "id": "plain-only",
            "access_token": "AT",
            "refresh_token": "RT",
            "refreshedAt": api_marker,
        });
        assert!(envelope_token_error(&no_snapshot).is_none());

        // 信封仍优先走原有信封文案。
        let envelope_with_snapshot = json!({
            "id": "envelope",
            "access_token": {"$wbEncrypted": true, "envelope": "…"},
            "refresh_token": {"$wbEncrypted": true, "envelope": "…"},
            "refreshedAt": api_marker,
            "desktop_credentials": {"refreshedAt": snapshot_marker},
        });
        let envelope_err =
            envelope_token_error(&envelope_with_snapshot).expect("信封 access_token 应返回错误");
        assert!(envelope_err.contains("信封"), "信封走原文案: {envelope_err}");
        assert!(!envelope_err.contains("重新扫码"), "信封不混入托管文案: {envelope_err}");
    }

    #[test]
    fn account_meta_strips_tokens() {
        let acc = json!({
            "id": "a1",
            "uid": "u1",
            "email": "x@y.z",
            "nickname": "小明",
            "enterpriseName": "某公司",
            "access_token": "SECRET_ACCESS",
            "refresh_token": "SECRET_REFRESH",
            "expiresAt": 123456,
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败",
        });
        let meta = account_meta(&acc);
        assert_eq!(meta["id"], "a1");
        assert_eq!(meta["needsRelogin"], true);
        assert_eq!(meta["needsReloginReason"], "刷新失败");
        assert!(meta.get("access_token").is_none(), "不得泄露 token");
        assert!(meta.get("refresh_token").is_none(), "不得泄露 token");
    }

    #[test]
    fn account_meta_exposes_refresh_outcome_and_error() {
        let meta = account_meta(&json!({
            "id": "a1",
            "refresh_outcome": "refreshed",
            "refresh_error": "刷新暂时失败(code=503): 网关错误",
        }));
        assert_eq!(meta["refreshOutcome"], "refreshed");
        assert_eq!(meta["refreshError"], "刷新暂时失败(code=503): 网关错误");
        // 落库账号没有瞬态字段时前端拿到 null，而不是缺失键。
        let plain = account_meta(&json!({"id": "a2"}));
        assert!(plain["refreshOutcome"].is_null());
        assert!(plain["refreshError"].is_null());
        // 非标量（对象）不直接透传进前端，避免 React 渲染崩溃。
        let malformed = account_meta(&json!({"id": "a3", "refresh_error": {"x": 1}}));
        assert!(malformed["refreshError"].is_null());
    }

    #[test]
    fn collected_reimport_clears_stale_refresh_failure_markers() {
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "old-token",
            "refresh_token": "old-rt",
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153): revoked",
            "session_revoked": true,
            "refresh_failed_at": 123,
            "refresh_failed_reason": "刷新失败(code=12153): revoked",
        })];
        let saved = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "new-token",
                "refresh_token": "new-rt",
                "needs_relogin": true,
                "needs_relogin_reason": "历史脏数据",
                "session_revoked": true,
                "refresh_failed_at": 456,
                "refresh_failed_reason": "历史脏数据",
            }),
        );

        assert_eq!(accounts.len(), 1);
        for key in [
            "needs_relogin",
            "needs_relogin_reason",
            "session_revoked",
            "refresh_failed_at",
            "refresh_failed_reason",
        ] {
            assert!(
                saved.get(key).is_none(),
                "新凭据导入后旧失效标记必须清除: {key}"
            );
            assert!(accounts[0].get(key).is_none(), "落库记录同样不得保留 {key}");
        }
        assert_eq!(saved["access_token"], "new-token");
        assert_eq!(saved["refresh_token"], "new-rt");
    }

    #[test]
    fn set_chat_auto_disabled_in_writes_only_three_keys_and_matches_uid() {
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "test-at-001",
            "refresh_token": "test-rt-001",
            "refreshedAt": 111,
            "needs_relogin": true,
        })];

        assert!(set_chat_auto_disabled_in(&mut accounts, "a-1", "对话后吊销").is_ok());
        assert_eq!(accounts[0]["chat_auto_disabled"], true);
        assert_eq!(accounts[0]["chat_auto_disabled_reason"], "对话后吊销");
        assert!(accounts[0]["chat_auto_disabled_at"]
            .as_i64()
            .is_some_and(|ts| ts > 0));
        assert_eq!(accounts[0]["access_token"], "test-at-001");
        assert_eq!(accounts[0]["refresh_token"], "test-rt-001");
        assert_eq!(accounts[0]["refreshedAt"], 111);
        assert_eq!(accounts[0]["needs_relogin"], true);

        // 按 uid 命中另一个账号
        accounts.push(json!({"id": "a-2", "uid": "uid-2", "access_token": "test-at-002"}));
        assert!(set_chat_auto_disabled_in(&mut accounts, "uid-2", "uid 命中").is_ok());
        assert_eq!(accounts[1]["chat_auto_disabled"], true);
        assert_eq!(accounts[1]["chat_auto_disabled_reason"], "uid 命中");
        assert_eq!(accounts[1]["access_token"], "test-at-002");

        // 未命中返回 Err 且不改动现有记录
        let snapshot = accounts.clone();
        assert_eq!(
            set_chat_auto_disabled_in(&mut accounts, "missing", "x"),
            Err("账号不存在".to_string())
        );
        assert_eq!(accounts, snapshot);
    }

    #[test]
    fn upsert_same_token_preserves_chat_auto_disabled_keys() {
        let mut accounts = vec![json!({
            "id": "a-1", "uid": "uid-1",
            "access_token": "same-at", "refresh_token": "same-rt",
        })];
        set_chat_auto_disabled_in(&mut accounts, "a-1", "保留我").unwrap();
        let saved = upsert_collected_account(&mut accounts, json!({
            "uid": "uid-1", "access_token": "same-at", "refresh_token": "same-rt",
        }));
        assert_eq!(saved["chat_auto_disabled"], true);
        assert_eq!(saved["chat_auto_disabled_reason"], "保留我");
        assert!(saved.get("chat_auto_disabled_at").is_some());
    }

    #[test]
    fn upsert_envelope_over_plaintext_short_circuit_preserves_chat_auto_disabled_keys() {
        let mut accounts = vec![json!({
            "id": "a-1", "uid": "uid-1",
            "access_token": "plain-at", "refresh_token": "plain-rt",
        })];
        set_chat_auto_disabled_in(&mut accounts, "a-1", "信封短路保留").unwrap();
        let saved = upsert_collected_account(&mut accounts, json!({
            "uid": "uid-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "a"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "b"},
            "refreshedAt": now_ms() + 60_000,
        }));
        assert_eq!(saved["access_token"], "plain-at");
        assert_eq!(saved["chat_auto_disabled"], true);
        assert_eq!(saved["chat_auto_disabled_reason"], "信封短路保留");
        assert!(saved.get("chat_auto_disabled_at").is_some());
    }

    #[test]
    fn upsert_new_credentials_clears_chat_auto_disabled_keys() {
        let mut accounts = vec![json!({
            "id": "a-1", "uid": "uid-1",
            "access_token": "old-at", "refresh_token": "old-rt",
        })];
        set_chat_auto_disabled_in(&mut accounts, "a-1", "重新登录前应停用").unwrap();
        // 模拟 oauth.rs 扫码登录构造的新登录 JSON（不含停用三键）
        let saved = upsert_collected_account(&mut accounts, json!({
            "uid": "uid-1", "access_token": "oauth-new-at", "refresh_token": "oauth-new-rt",
        }));
        for key in [
            "chat_auto_disabled",
            "chat_auto_disabled_at",
            "chat_auto_disabled_reason",
        ] {
            assert!(
                saved.get(key).is_none(),
                "新登录凭据必须清除 {key}: {saved}"
            );
            assert!(accounts[0].get(key).is_none());
        }
        assert_eq!(saved["access_token"], "oauth-new-at");
    }

    #[test]
    fn collected_reimport_with_same_credentials_keeps_failure_markers() {
        let failure_reason = "刷新失败(code=12153): revoked";
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "same-token",
            "refresh_token": "same-rt",
            "refreshedAt": 111,
            "needs_relogin": true,
            "needs_relogin_reason": failure_reason,
            "session_revoked": true,
            "refresh_failed_at": 123,
            "refresh_failed_reason": failure_reason,
        })];

        // 同一份（已吊销）凭据重复采集，且采集结果不含失效字段：
        // 必须保留原记录上的失效标记与刷新基线，不得当「新凭据」洗掉。
        let saved = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "same-token",
                "refresh_token": "same-rt",
            }),
        );
        assert_eq!(saved["needs_relogin"], true);
        assert_eq!(saved["needs_relogin_reason"], failure_reason);
        assert_eq!(saved["session_revoked"], true);
        assert_eq!(saved["refresh_failed_at"], 123);
        assert_eq!(saved["refresh_failed_reason"], failure_reason);
        assert_eq!(
            saved["refreshedAt"], 111,
            "凭据未变不得写新 refreshedAt，但必须保留原基线: {saved}"
        );
        assert_eq!(accounts[0]["needs_relogin"], true);

        // 只换 refresh_token 也属凭据变化：清 5 个失效键并写新 refreshedAt。
        let before = now_ms();
        let rotated = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "same-token",
                "refresh_token": "rotated-rt",
            }),
        );
        for key in [
            "needs_relogin",
            "needs_relogin_reason",
            "session_revoked",
            "refresh_failed_at",
            "refresh_failed_reason",
        ] {
            assert!(
                rotated.get(key).is_none(),
                "新凭据必须清掉旧失效标记: {key}"
            );
            assert!(accounts[0].get(key).is_none(), "落库记录同样清掉 {key}");
        }
        assert_eq!(rotated["refresh_token"], "rotated-rt");
        assert!(
            rotated["refreshedAt"]
                .as_i64()
                .is_some_and(|ts| ts >= before),
            "新凭据入库必须补 refreshedAt 基线: {rotated}"
        );
    }

    #[test]
    fn collected_reimport_keeps_desktop_snapshot_and_marks_dual_on_new_credentials() {
        let snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "refreshedAt": 222,
            "auth_raw": {"auth": {"lastRefreshTime": 222}},
        });
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "plain-at",
            "refresh_token": "plain-rt",
            "refreshedAt": 111,
            "desktop_credentials": snapshot.clone(),
        })];

        // 凭据未变：重复采集（自身不带快照）必须保留已有桌面快照，且不开启双凭据。
        let unchanged = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "plain-at",
                "refresh_token": "plain-rt",
            }),
        );
        assert_eq!(unchanged["desktop_credentials"], snapshot);
        assert_eq!(accounts[0]["desktop_credentials"], snapshot);
        assert!(!has_dual_credentials(&unchanged), "凭据未变不产生双凭据标记");

        // 凭据变化：旧桌面快照不再随旧凭据作废，而是作为独立的客户端快照族保留，
        // 账号转为双凭据（工具明文族由本次新凭据接管）。
        let rotated = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "plain-at",
                "refresh_token": "rotated-rt",
            }),
        );
        assert_eq!(rotated["refresh_token"], "rotated-rt");
        assert_eq!(
            rotated["desktop_credentials"], snapshot,
            "新登录只换工具明文族，客户端快照族原样保留: {rotated}"
        );
        assert_eq!(accounts[0]["desktop_credentials"], snapshot);
        assert!(has_dual_credentials(&rotated), "两族并存即双凭据: {rotated}");
        assert!(has_dual_credentials(&accounts[0]));
    }

    /// 双凭据：重新扫码只换工具明文族，客户端快照族与失效标记清理、刷新基线各归各位。
    #[test]
    fn dual_credentials_new_oauth_login_preserves_client_snapshot() {
        let snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "refreshedAt": 222,
            "auth_raw": {"auth": {"lastRefreshTime": 222}},
        });
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "plain-at",
            "refresh_token": "plain-rt",
            "refreshedAt": 111,
            "needs_relogin": true,
            "needs_relogin_reason": "刷新失败(code=12153): revoked",
            "session_revoked": true,
            "refresh_failed_at": 100,
            "refresh_failed_reason": "刷新失败(code=12153): revoked",
            "desktop_credentials": snapshot.clone(),
        })];
        let before = now_ms();
        let saved = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "new-plain-at",
                "refresh_token": "new-plain-rt",
            }),
        );

        assert!(has_dual_credentials(&saved), "新旧两族并存即双凭据: {saved}");
        assert!(has_dual_credentials(&accounts[0]), "落库记录同样带双凭据标记");
        assert_eq!(saved["desktop_credentials"], snapshot, "客户端快照族原样保留");
        assert_eq!(accounts[0]["desktop_credentials"], snapshot);
        assert_eq!(saved["access_token"], "new-plain-at", "工具明文族换成新凭据");
        assert_eq!(saved["refresh_token"], "new-plain-rt");
        for key in [
            "needs_relogin",
            "needs_relogin_reason",
            "session_revoked",
            "refresh_failed_at",
            "refresh_failed_reason",
        ] {
            assert!(saved.get(key).is_none(), "新明文凭据入库后旧失效标记必须清除: {key}");
            assert!(accounts[0].get(key).is_none(), "落库记录同样不得保留 {key}");
        }
        assert!(
            saved["refreshedAt"].as_i64().is_some_and(|ts| ts >= before),
            "新凭据入库必须补 refreshedAt 基线: {saved}"
        );

        // 无可用桌面快照的账号重扫：退回单持有者，不写 dual_credentials。
        for snapshot_value in [Value::Null, json!({"refreshedAt": 222})] {
            let mut single = vec![json!({
                "id": "a-2",
                "uid": "uid-2",
                "access_token": "old-at",
                "refresh_token": "old-rt",
                "refreshedAt": 111,
                "dual_credentials": true,
                "desktop_credentials": snapshot_value,
            })];
            let rescanned = upsert_collected_account(
                &mut single,
                json!({
                    "uid": "uid-2",
                    "access_token": "newer-at",
                    "refresh_token": "newer-rt",
                }),
            );
            assert_eq!(rescanned["access_token"], "newer-at");
            assert!(
                rescanned.get("dual_credentials").is_none(),
                "没有可用客户端快照必须退回单持有者: {rescanned}"
            );
            assert!(single[0].get("dual_credentials").is_none());
        }
    }

    /// 双凭据切号写 live：即使工具明文族标记更新，也必须整组写回客户端快照。
    #[test]
    fn dual_credentials_effective_auth_prefers_client_snapshot() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let api_marker = snapshot_marker + 60_000;
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "ENV-RT"});
        let dual = json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "TOOL-AT",
            "refresh_token": "TOOL-RT",
            "expiresAt": api_marker + 3_600_000,
            "refreshedAt": api_marker,
            "token_type": "Bearer",
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": envelope_at,
                "refresh_token": envelope_rt,
                "expiresAt": snapshot_marker + 3_600_000,
                "refreshedAt": snapshot_marker,
                "token_type": "Bearer",
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        let effective = effective_auth_account(&dual);
        assert_eq!(effective["access_token"], envelope_at, "双凭据写 live 用客户端快照");
        assert_eq!(effective["refresh_token"], envelope_rt);
        assert_eq!(effective["expiresAt"], snapshot_marker + 3_600_000);
        assert_eq!(effective["refreshedAt"], snapshot_marker);
        assert!(
            effective.get("refreshExpiresAt").is_none(),
            "快照缺的键不得回退工具明文: {effective}"
        );
        assert_eq!(effective["auth_raw"]["auth"]["lastRefreshTime"], snapshot_marker);
        assert_eq!(effective["uid"], "uid-1", "非凭据字段仍来自账号记录");
        assert_eq!(dual["access_token"], "TOOL-AT", "源记录不得被改写");

        // 同一数据去掉 dual：工具明文标记更新 → 仍用明文（旧逻辑不回归）。
        let mut single = dual.clone();
        single.as_object_mut().unwrap().remove("dual_credentials");
        assert_eq!(effective_auth_account(&single), single);

        // dual 但快照只有空壳（无凭据）→ 不替换，仍用工具明文。
        let mut shell_snapshot = dual.clone();
        shell_snapshot["desktop_credentials"] = json!({"refreshedAt": snapshot_marker});
        assert_eq!(effective_auth_account(&shell_snapshot)["access_token"], "TOOL-AT");
    }

    /// 双凭据不被判「托管失效」：工具明文族的积分/签到/每日对话守卫必须放行。
    #[test]
    fn dual_credentials_not_treated_as_stale_managed() {
        let api_marker = 1_700_000_000_000_i64;
        let snapshot_marker = api_marker + 60_000;
        let dual = json!({
            "id": "dual",
            "uid": "uid-1",
            "access_token": "TOOL-AT",
            "refresh_token": "TOOL-RT",
            "refreshedAt": api_marker,
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
                "refreshedAt": snapshot_marker,
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        assert!(
            !desktop_snapshot_is_newer(&dual),
            "双凭据两族独立：快照更新不代表工具明文失效"
        );
        assert!(
            envelope_token_error(&dual).is_none(),
            "双凭据的工具明文仍可用，积分/签到不得被停掉"
        );
        assert_eq!(account_meta(&dual)["dualCredentials"], true);

        // 同一数据去掉 dual：旧单持有者语义不得回归（快照更新 → 判托管失效）。
        let mut single = dual.clone();
        single.as_object_mut().unwrap().remove("dual_credentials");
        assert!(desktop_snapshot_is_newer(&single));
        let managed = envelope_token_error(&single).expect("旧单持有者语义仍判托管");
        assert!(managed.contains("托管"), "文案应说明已被客户端托管: {managed}");
        assert_eq!(account_meta(&single)["dualCredentials"], false);

        // 纯信封（无工具明文）：即使带 dual 标记，仍走信封文案。
        let envelope_only = json!({
            "id": "envelope",
            "uid": "uid-2",
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "dual_credentials": true,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
                "refreshedAt": snapshot_marker,
            },
        });
        let envelope_err =
            envelope_token_error(&envelope_only).expect("纯信封凭据仍不可用于 API");
        assert!(envelope_err.contains("信封"), "信封走原文案: {envelope_err}");
    }

    /// 凭据未变的重复采集（含客户端信封重导入）必须保留双凭据标记与客户端快照。
    #[test]
    fn dual_credentials_preserved_on_unchanged_reimport() {
        let snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "refreshedAt": 222,
            "auth_raw": {"auth": {"lastRefreshTime": 222}},
        });
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "tool-at",
            "refresh_token": "tool-rt",
            "refreshedAt": 111,
            "dual_credentials": true,
            "desktop_credentials": snapshot.clone(),
        })];

        // 同一份凭据重复采集：双凭据标记与客户端快照都保留。
        let unchanged = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": "tool-at",
                "refresh_token": "tool-rt",
            }),
        );
        assert!(has_dual_credentials(&unchanged), "重复采集不得洗掉双凭据标记: {unchanged}");
        assert_eq!(unchanged["desktop_credentials"], snapshot);
        assert_eq!(accounts[0]["dual_credentials"], true);
        assert_eq!(accounts[0]["desktop_credentials"], snapshot);

        // 客户端信封重导入：保护分支原样保留工具明文与 dual 标记，只更新客户端快照族。
        let newer_marker = 1_700_000_001_000_i64;
        let saved = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": {"$wbEncrypted": 1, "envelope": "NEWER-ENV"},
                "refresh_token": {"$wbEncrypted": 1, "envelope": "NEWER-ENV-RT"},
                "refreshedAt": newer_marker,
            }),
        );
        assert_eq!(saved["access_token"], "tool-at", "工具明文不得被信封覆盖");
        assert_eq!(saved["refresh_token"], "tool-rt");
        assert_eq!(saved["dual_credentials"], true, "信封保护分支保留双凭据标记");
        assert_eq!(
            saved["desktop_credentials"]["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "NEWER-ENV"}),
            "更新的客户端快照替换旧快照: {}",
            saved["desktop_credentials"]
        );
        assert_eq!(saved["desktop_credentials"]["refreshedAt"], newer_marker);
    }

    #[test]
    fn new_collected_account_gets_refreshed_at_baseline() {
        let mut accounts: Vec<Value> = vec![];
        let before = now_ms();
        let saved = upsert_collected_account(
            &mut accounts,
            json!({"uid": "uid-new", "access_token": "t-new", "refresh_token": "r-new"}),
        );
        assert!(
            saved["refreshedAt"].as_i64().is_some_and(|ts| ts >= before),
            "新账号入库必须带 refreshedAt 基线: {saved}"
        );
        assert_eq!(accounts[0]["refreshedAt"], saved["refreshedAt"]);
    }

    #[test]
    fn envelope_protection_branch_still_skips_marker_clearing() {
        // 信封保护短路分支语义不变：原样返回已有记录（不清标记，也不替换 token）。
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "plain-token",
            "refresh_token": "plain-rt",
            "expiresAt": crate::modules::config::now_ms() + 86_400_000_i64,
            "needs_relogin": true,
            "needs_relogin_reason": "将被信封保护分支原样保留",
        })];
        let saved = upsert_collected_account(
            &mut accounts,
            json!({
                "uid": "uid-1",
                "access_token": {"$wbEncrypted": 1, "envelope": "a"},
            }),
        );
        assert_eq!(saved["access_token"], "plain-token");
        assert_eq!(saved["needs_relogin"], true);
        assert_eq!(saved["needs_relogin_reason"], "将被信封保护分支原样保留");
    }

    #[test]
    fn account_meta_carries_variant_for_filtering() {
        // 无字段的历史账号按国内版解释，前端仍能按 variant 过滤。
        assert_eq!(account_meta(&json!({"id": "a1"}))["variant"], "cn");
        assert_eq!(
            account_meta(&json!({"id": "a2", "variant": "ai"}))["variant"],
            "ai"
        );
        // 域名为空的账号同样落回国内版（domain 兜底见 variant 单测）。
        assert_eq!(
            account_meta(&json!({"id": "a3", "domain": "", "variant": ""}))["variant"],
            "cn"
        );
    }

    /// 回归 issue #167：企业版判定矩阵（enterpriseId / type 兜底 / 普通账号不命中）。
    #[test]
    fn enterprise_account_detection_matrix() {
        assert!(is_enterprise_account(&json!({"enterpriseId": "e-1"})));
        assert!(is_enterprise_account(&json!({"enterprise_id": "e-2"})));
        assert_eq!(
            enterprise_id_of(&json!({"enterpriseId": "  e-3  "})),
            Some("e-3".to_string()),
            "企业 ID 应 trim"
        );
        // 老备份可能只带 type 而缺 ID：仍判定为企业版（取数前补拉 ID）。
        assert!(is_enterprise_account(&json!({"type": "ultimate"})));
        assert!(is_enterprise_account(&json!({"type": "exclusive"})));
        // 普通个人版账号不命中。
        assert!(!is_enterprise_account(&json!({"type": "personal"})));
        assert!(!is_enterprise_account(&json!({"type": ""})));
        assert!(!is_enterprise_account(&json!({})));
        // 空串企业 ID 不算命中。
        assert!(!is_enterprise_account(&json!({"enterpriseId": "  "})));
        assert_eq!(enterprise_id_of(&json!({"enterprise_id": ""})), None);
    }

    /// account_meta 下发企业标记，供前端展示「企业版」徽标。
    #[test]
    fn account_meta_exposes_enterprise_flag() {
        assert_eq!(
            account_meta(&json!({"id": "a1", "enterpriseId": "e-1"}))["isEnterprise"],
            true
        );
        assert_eq!(
            account_meta(&json!({"id": "a2", "type": "ultimate"}))["isEnterprise"],
            true
        );
        assert_eq!(
            account_meta(&json!({"id": "a3", "type": "personal"}))["isEnterprise"],
            false
        );
        assert_eq!(account_meta(&json!({"id": "a4"}))["isEnterprise"], false);
    }

    #[test]
    fn account_display_name_priority() {
        assert_eq!(
            account_display_name(&json!({"email": "a@b.c", "nickname": "n"})),
            "a@b.c"
        );
        assert_eq!(
            account_display_name(&json!({"nickname": "n", "uid": "u"})),
            "n"
        );
        assert_eq!(account_display_name(&json!({"uid": "u"})), "u");
        assert_eq!(account_display_name(&json!({})), "unknown");
    }

    #[test]
    fn get_str_trims_and_filters_empty() {
        assert_eq!(get_str(&json!({"k": "  v  "}), "k"), Some("v".to_string()));
        assert_eq!(get_str(&json!({"k": "  "}), "k"), None);
        assert_eq!(get_str(&json!({"k": 123}), "k"), None);
    }

    fn account(id: &str, uid: Option<&str>, nickname: &str, email: Option<&str>) -> Value {
        json!({
            "id": id,
            "uid": uid,
            "nickname": nickname,
            "email": email,
            "access_token": format!("token-{id}"),
            "createdAt": 1,
        })
    }

    #[test]
    fn same_nickname_with_different_uids_is_retained() {
        let mut accounts = vec![account("old", Some("uid-1"), "同名", Some("同名"))];
        let saved =
            upsert_collected_account(&mut accounts, account("new", Some("uid-2"), "同名", None));

        assert_eq!(accounts.len(), 2);
        assert_eq!(saved["id"], "new");
    }

    #[test]
    fn same_uid_refresh_preserves_local_id_and_removes_duplicates() {
        let mut accounts = vec![
            account("stable", Some("uid-1"), "旧名称", Some("old@example.com")),
            account("duplicate", Some("uid-1"), "重复记录", None),
        ];
        let saved = upsert_collected_account(
            &mut accounts,
            account("generated", Some("uid-1"), "新名称", None),
        );

        assert_eq!(accounts.len(), 1);
        assert_eq!(saved["id"], "stable");
        assert_eq!(saved["nickname"], "新名称");
        assert_eq!(saved["access_token"], "token-generated");
    }

    #[test]
    fn different_uids_with_same_real_email_are_retained() {
        let mut accounts = vec![account(
            "old",
            Some("uid-1"),
            "账号一",
            Some("shared@example.com"),
        )];
        upsert_collected_account(
            &mut accounts,
            account("new", Some("uid-2"), "账号二", Some("shared@example.com")),
        );

        assert_eq!(accounts.len(), 2);
    }

    #[test]
    fn real_email_is_fallback_only_when_collected_uid_is_missing() {
        let mut accounts = vec![account("stable", None, "旧名称", Some("user@example.com"))];
        let saved = upsert_collected_account(
            &mut accounts,
            account("generated", None, "新名称", Some("USER@example.com")),
        );

        assert_eq!(accounts.len(), 1);
        assert_eq!(saved["id"], "stable");
        assert_eq!(saved["nickname"], "新名称");
    }

    #[test]
    fn legacy_synthetic_email_does_not_merge_accounts() {
        let mut accounts = vec![account("old", None, "同名", Some("同名"))];
        upsert_collected_account(&mut accounts, account("new", None, "同名", Some("同名")));

        assert_eq!(accounts.len(), 2);
    }

    #[test]
    fn variant_of_defaults_to_cn_and_reads_domain_fallback() {
        assert_eq!(variant_of(&json!({"uid": "u-1"})), WbVariant::Cn);
        assert_eq!(
            variant_of(&json!({"uid": "u-1", "variant": "ai"})),
            WbVariant::Ai
        );
        assert_eq!(
            variant_of(&json!({"uid": "u-1", "domain": "www.workbuddy.ai"})),
            WbVariant::Ai
        );
    }

    #[test]
    fn upsert_keeps_variant_of_recollected_account() {
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "variant": "ai",
            "access_token": "old-token",
        })];
        // 不含档位字段的再次采集（如刷新）不得丢掉已入库档位
        let saved =
            upsert_collected_account(&mut accounts, account("a-1", Some("uid-1"), "新名称", None));

        assert_eq!(accounts.len(), 1);
        assert_eq!(saved["variant"], "ai");
        assert_eq!(accounts[0]["variant"], "ai");
    }

    #[test]
    fn envelope_reimport_keeps_unexpired_plain_oauth_token() {
        let envelope = json!({"$wbEncrypted": 1, "envelope": "enc"});
        let marker = 1_700_000_000_000_i64;
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "nickname": "明文昵称",
            "access_token": "plain-token",
            "refresh_token": "plain-refresh",
            "expiresAt": crate::modules::config::now_ms() + 86_400_000_i64,
        })];
        // UI 自动 importLocal 会拿本机加密态重采集同一 uid：
        // 不得让信封覆盖仍未过期的明文 token（否则签到/积分失效），
        // 信封只作为桌面快照落库供切号写 live 用。
        let collected = json!({
            "uid": "uid-1",
            "nickname": envelope,
            "access_token": {"$wbEncrypted": 1, "envelope": "a"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "r"},
            "auth_raw": {"auth": {"lastRefreshTime": marker}},
        });
        let saved = upsert_collected_account(&mut accounts, collected);

        assert_eq!(accounts.len(), 1);
        assert_eq!(saved["access_token"], "plain-token");
        assert_eq!(saved["refresh_token"], "plain-refresh");
        assert_eq!(saved["nickname"], "明文昵称");
        assert_eq!(
            saved["desktop_credentials"]["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "a"})
        );
        assert_eq!(
            saved["desktop_credentials"]["refresh_token"],
            json!({"$wbEncrypted": 1, "envelope": "r"})
        );
        assert_eq!(
            saved["desktop_credentials"]["auth_raw"]["auth"]["lastRefreshTime"],
            marker
        );
        assert_eq!(credentials_marker(&saved["desktop_credentials"]), Some(marker));
        assert_eq!(accounts[0], saved, "返回对象与落库记录必须一致");
    }

    #[test]
    fn protected_envelope_reimport_repairs_missing_local_id_without_changing_tokens() {
        let mut accounts = vec![json!({
            "uid": "uid-1",
            "access_token": "plain-token",
            "refresh_token": "plain-refresh",
            "expiresAt": crate::modules::config::now_ms() + 86_400_000_i64,
        })];
        let collected = json!({
            "uid": "uid-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "a"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "r"},
        });

        let saved = upsert_collected_account(&mut accounts, collected);

        assert!(get_str(&saved, "id").is_some());
        assert_eq!(saved["access_token"], "plain-token");
        assert_eq!(saved["refresh_token"], "plain-refresh");
        assert_eq!(accounts[0]["id"], saved["id"]);
    }

    /// 明文即使已过期也属于「API 凭据」：信封不得接管 API 字段，只写桌面快照。
    #[test]
    fn envelope_reimport_preserves_expired_plaintext_and_stores_desktop_snapshot() {
        let marker = 1_700_000_000_000_i64;
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "stale-plain",
            "expiresAt": crate::modules::config::now_ms() - 1_000_i64,
        })];
        let collected = json!({
            "uid": "uid-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "a"},
            "refreshedAt": marker,
        });
        let saved = upsert_collected_account(&mut accounts, collected);

        assert_eq!(accounts.len(), 1);
        assert_eq!(
            saved["access_token"], "stale-plain",
            "过期明文仍是 API 凭据，不得被信封覆盖"
        );
        assert_eq!(accounts[0]["access_token"], "stale-plain");
        assert_eq!(
            saved["desktop_credentials"]["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "a"})
        );
        assert_eq!(saved["desktop_credentials"]["refreshedAt"], marker);
        assert_eq!(
            saved["desktop_credentials"]["auth_raw"]["auth"]["lastRefreshTime"], marker,
            "无 auth_raw 时快照必须带最小代次标记"
        );
    }

    #[test]
    fn effective_auth_account_prefers_newer_desktop_snapshot() {
        let api_marker = 1_700_000_000_000_i64;
        let snapshot_marker = api_marker + 60_000;
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "domain": "www.codebuddy.cn",
            "access_token": "API-AT",
            "refresh_token": "API-RT",
            "expiresAt": api_marker + 3_600_000,
            "refreshExpiresAt": api_marker + 86_400_000,
            "refreshedAt": api_marker,
            "token_type": "Bearer",
            "profile_raw": {"nickname": "API 昵称"},
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
                "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
                "expiresAt": snapshot_marker + 3_600_000,
                "refreshedAt": snapshot_marker,
                "token_type": "Bearer",
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        assert!(desktop_snapshot_is_newer(&account));
        let effective = effective_auth_account(&account);
        assert_eq!(
            effective["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "ENV-AT"})
        );
        assert_eq!(
            effective["refresh_token"],
            json!({"$wbEncrypted": 1, "envelope": "ENV-RT"})
        );
        assert_eq!(effective["expiresAt"], snapshot_marker + 3_600_000);
        assert!(
            effective.get("refreshExpiresAt").is_none(),
            "快照缺的键不得回退旧 API 值: {effective}"
        );
        assert_eq!(effective["refreshedAt"], snapshot_marker);
        assert_eq!(effective["token_type"], "Bearer");
        assert_eq!(
            effective["auth_raw"]["auth"]["lastRefreshTime"],
            snapshot_marker
        );
        // 非凭据字段（uid/profile/domain）仍来自账号记录。
        assert_eq!(effective["uid"], "uid-1");
        assert_eq!(effective["domain"], "www.codebuddy.cn");
        assert_eq!(effective["profile_raw"]["nickname"], "API 昵称");
        assert_eq!(account["access_token"], "API-AT", "源记录不得被改写");
    }

    #[test]
    fn effective_auth_account_uses_plaintext_when_newer() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let api_marker = snapshot_marker + 60_000;
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "NEWER-PLAIN-AT",
            "refresh_token": "NEWER-PLAIN-RT",
            "refreshedAt": api_marker,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV-AT"},
                "refreshedAt": snapshot_marker,
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        assert!(!desktop_snapshot_is_newer(&account));
        assert_eq!(effective_auth_account(&account), account, "API 明文更新时整份沿用账号记录");

        // 标记相等（非严格更新）→ 仍用 API 明文。
        let mut equal = account.clone();
        equal["refreshedAt"] = json!(snapshot_marker);
        assert!(!desktop_snapshot_is_newer(&equal));
        assert_eq!(effective_auth_account(&equal)["access_token"], "NEWER-PLAIN-AT");

        // 快照无标记 → 永不判更新。
        let mut no_marker = account.clone();
        no_marker["desktop_credentials"] =
            json!({"access_token": {"$wbEncrypted": 1, "envelope": "x"}});
        assert!(!desktop_snapshot_is_newer(&no_marker));
        assert_eq!(effective_auth_account(&no_marker)["access_token"], "NEWER-PLAIN-AT");

        // API 无标记而快照有 → 快照更新。
        let mut api_without_marker = account.clone();
        api_without_marker.as_object_mut().unwrap().remove("refreshedAt");
        assert!(desktop_snapshot_is_newer(&api_without_marker));
        assert_eq!(
            effective_auth_account(&api_without_marker)["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "OLD-ENV-AT"})
        );
    }

    #[test]
    fn snapshot_from_record_requires_access_token_and_keeps_marker() {
        // access_token 是必备项：缺失/空串/普通对象都不构成快照。
        for record in [
            json!({"uid": "uid-1", "refresh_token": "RT", "refreshedAt": 123}),
            json!({"uid": "uid-1", "access_token": "  ", "refreshedAt": 123}),
            json!({"uid": "uid-1", "access_token": {"value": "not-envelope"}, "refreshedAt": 123}),
        ] {
            assert!(
                snapshot_from_record(&record).is_null(),
                "不得凭空构造快照: {record}"
            );
        }

        // 只取 7 个凭据键，不把 uid/nickname/id 等账号字段带进快照；
        // 无 auth_raw 时用 refreshedAt 生成最小代次标记。
        let marker = 1_700_000_000_000_i64;
        let snapshot = snapshot_from_record(&json!({
            "id": "a-1",
            "uid": "uid-1",
            "nickname": "不落快照",
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "expiresAt": marker + 3_600_000,
            "refreshExpiresAt": marker + 86_400_000,
            "refreshedAt": marker,
            "token_type": "Bearer",
        }));
        assert_eq!(
            snapshot["access_token"],
            json!({"$wbEncrypted": 1, "envelope": "ENV-AT"})
        );
        assert_eq!(
            snapshot["refresh_token"],
            json!({"$wbEncrypted": 1, "envelope": "ENV-RT"})
        );
        assert_eq!(snapshot["expiresAt"], marker + 3_600_000);
        assert_eq!(snapshot["refreshExpiresAt"], marker + 86_400_000);
        assert_eq!(snapshot["refreshedAt"], marker);
        assert_eq!(snapshot["token_type"], "Bearer");
        assert_eq!(
            snapshot["auth_raw"],
            json!({"auth": {"lastRefreshTime": marker}})
        );
        assert!(snapshot.get("uid").is_none());
        assert!(snapshot.get("nickname").is_none());
        assert!(snapshot.get("id").is_none());
        assert_eq!(credentials_marker(&snapshot), Some(marker));

        // refreshedAt<=0 不写入；已有 auth_raw 原样保留（代次标记来自它）。
        let snapshot = snapshot_from_record(&json!({
            "uid": "uid-1",
            "access_token": "PLAIN-AT",
            "refreshedAt": 0,
            "auth_raw": {"auth": {"lastRefreshTime": marker}},
        }));
        assert!(snapshot.get("refreshedAt").is_none(), "0 不得写入快照: {snapshot}");
        assert_eq!(
            snapshot["auth_raw"],
            json!({"auth": {"lastRefreshTime": marker}})
        );
        assert_eq!(credentials_marker(&snapshot), Some(marker));

        // 既无 auth_raw 又无 refreshedAt：不伪造 auth_raw。
        let snapshot = snapshot_from_record(&json!({"access_token": "AT"}));
        assert!(snapshot.get("auth_raw").is_none());
        assert_eq!(snapshot["access_token"], "AT");
    }

    #[test]
    fn fresh_plain_oauth_token_replaces_envelope_record() {
        let mut accounts = vec![json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "old"},
        })];
        // 重新扫码得到新明文：应正常替换。
        let collected = json!({
            "uid": "uid-1",
            "access_token": "fresh-plain",
            "expiresAt": crate::modules::config::now_ms() + 86_400_000_i64,
        });
        let saved = upsert_collected_account(&mut accounts, collected);

        assert_eq!(accounts.len(), 1);
        assert_eq!(saved["access_token"], "fresh-plain");
    }

    #[test]
    fn upsert_accepts_caller_supplied_variant_for_new_account() {
        let mut accounts = vec![];
        let saved = upsert_collected_account(
            &mut accounts,
            json!({"id": "a-ai", "uid": "uid-ai", "variant": "ai", "access_token": "t"}),
        );

        assert_eq!(saved["variant"], "ai");
        assert_eq!(variant_of(&accounts[0]), WbVariant::Ai);
    }

    #[test]
    fn upsert_account_keeps_existing_variant_when_updated_lacks_it() {
        let mut accounts =
            vec![json!({"id": "a-1", "uid": "uid-1", "variant": "ai", "access_token": "old"})];

        let mut refreshed = accounts[0].clone();
        refreshed["access_token"] = json!("new");
        refreshed.as_object_mut().unwrap().remove("variant");
        upsert_account_in(&mut accounts, &refreshed);

        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["access_token"], "new");
        assert_eq!(accounts[0]["variant"], "ai", "覆盖写入不得丢档位");

        // 追加新账号时按调用方给定的档位入库
        upsert_account_in(
            &mut accounts,
            &json!({"id": "a-2", "uid": "uid-2", "variant": "cn", "access_token": "t2"}),
        );
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[1]["variant"], "cn");
    }

    /// 回归 issue #111：无 id 记录刷新回写时按 uid 收敛，不得追加副本。
    #[test]
    fn upsert_without_id_falls_back_to_uid_and_keeps_store_size() {
        let mut accounts = vec![json!({
            "id": "local-id",
            "uid": "uid-1",
            "access_token": "old",
        })];
        let mut refreshed = accounts[0].clone();
        refreshed.as_object_mut().unwrap().remove("id");
        refreshed["access_token"] = json!("new");

        upsert_account_in(&mut accounts, &refreshed);

        assert_eq!(accounts.len(), 1, "缺 id 刷新不得追加副本");
        assert_eq!(accounts[0]["id"], "local-id", "按 uid 命中时保留库中 id");
        assert_eq!(accounts[0]["access_token"], "new");
    }

    #[test]
    fn uid_fallback_keeps_local_id_when_updated_has_a_different_id() {
        let mut accounts = vec![json!({
            "id": "local-id",
            "uid": "uid-1",
            "access_token": "old",
        })];

        upsert_account_in(
            &mut accounts,
            &json!({
                "id": "foreign-id",
                "uid": "uid-1",
                "access_token": "new",
            }),
        );

        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["id"], "local-id");
        assert_eq!(accounts[0]["access_token"], "new");
    }

    #[test]
    fn uid_fallback_repairs_empty_local_id() {
        let mut accounts = vec![json!({
            "id": "  ",
            "uid": "uid-1",
            "access_token": "old",
        })];

        upsert_account_in(
            &mut accounts,
            &json!({
                "id": "",
                "uid": "uid-1",
                "access_token": "new",
            }),
        );

        assert_eq!(accounts.len(), 1);
        assert!(get_str(&accounts[0], "id").is_some());
        assert_eq!(accounts[0]["access_token"], "new");
    }

    #[test]
    fn collected_uid_match_repairs_missing_local_id() {
        let mut accounts = vec![json!({
            "id": "",
            "uid": "uid-1",
            "access_token": "old",
        })];

        let saved = upsert_collected_account(
            &mut accounts,
            json!({"uid": "uid-1", "access_token": "new"}),
        );

        assert_eq!(accounts.len(), 1);
        assert!(get_str(&saved, "id").is_some());
        assert_eq!(accounts[0]["id"], saved["id"]);
    }

    /// 既无 id 也无 uid 的记录：首次追加时补 id，之后按 id 覆盖不追加。
    #[test]
    fn upsert_without_id_or_uid_appends_once_with_generated_id() {
        let mut accounts: Vec<Value> = vec![];
        upsert_account_in(&mut accounts, &json!({"access_token": "t1"}));

        assert_eq!(accounts.len(), 1);
        let id = accounts[0]["id"].as_str().unwrap_or_default().to_string();
        assert!(!id.is_empty(), "追加时必须补 id");

        let mut again = accounts[0].clone();
        again["access_token"] = json!("t2");
        upsert_account_in(&mut accounts, &again);

        assert_eq!(accounts.len(), 1, "补 id 后必须按 id 覆盖");
        assert_eq!(accounts[0]["access_token"], "t2");
        assert_eq!(accounts[0]["id"], id, "覆盖不得改变 id");
    }

    /// 回归 issue #111 的增长曲线：模拟刷新回写循环，无 id 记录连续多轮
    /// upsert 后账号库长度恒为 1，且首轮即自愈出 id。
    #[test]
    fn repeated_refresh_upsert_of_id_less_record_does_not_grow_store() {
        let mut accounts = vec![json!({"uid": "uid-1", "access_token": "t0"})];
        for round in 0..5 {
            let mut refreshed = accounts[0].clone();
            refreshed["access_token"] = json!(format!("t{round}"));
            upsert_account_in(&mut accounts, &refreshed);
        }

        assert_eq!(accounts.len(), 1, "刷新循环不得复制无 id 记录");
        assert!(
            accounts[0]["id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty()),
            "首轮覆盖后必须自愈出 id"
        );
        assert_eq!(accounts[0]["access_token"], "t4");
    }

    /// 采集路径的追加分支同样保证入库记录带 id（纵深防御）。
    #[test]
    fn collected_account_without_identity_gets_generated_id() {
        let mut accounts: Vec<Value> = vec![];
        let saved = upsert_collected_account(&mut accounts, json!({"access_token": "t"}));

        assert_eq!(accounts.len(), 1);
        let id = saved["id"].as_str().unwrap_or_default();
        assert!(!id.is_empty(), "采集追加分支必须补 id");
        assert_eq!(accounts[0]["id"], saved["id"], "返回值与库中记录一致");
    }

    #[test]
    fn persisted_same_name_accounts_can_be_found_and_deleted_independently() {
        let test_dir = std::env::temp_dir().join(format!(
            "wb-switch-same-name-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let path = test_dir.join("accounts.json");
        let mut accounts = vec![];
        upsert_collected_account(
            &mut accounts,
            account("account-1", Some("uid-1"), "同名用户", None),
        );
        upsert_collected_account(
            &mut accounts,
            account("account-2", Some("uid-2"), "同名用户", None),
        );
        save_accounts_to_path(&path, &accounts).expect("same-name accounts should persist");

        let persisted = load_accounts_from_path(&path);
        assert_eq!(
            find_account_in(&persisted, "account-1").unwrap()["uid"],
            "uid-1"
        );
        assert_eq!(
            find_account_in(&persisted, "account-2").unwrap()["uid"],
            "uid-2"
        );

        delete_account_from_path(&path, "account-1").expect("first account should delete");
        let after_first_delete = load_accounts_from_path(&path);
        assert!(find_account_in(&after_first_delete, "account-1").is_none());
        assert_eq!(
            find_account_in(&after_first_delete, "account-2").unwrap()["uid"],
            "uid-2"
        );

        delete_account_from_path(&path, "account-2").expect("second account should delete");
        assert!(load_accounts_from_path(&path).is_empty());
        std::fs::remove_dir_all(&test_dir).expect("temporary account store should clean up");
    }

    // -----------------------------------------------------------------------
    // 本地展示字段：备注与显示字段选择
    // -----------------------------------------------------------------------

    /// displayField 缺失时展示名保持改造前行为（email → nickname → uid）。
    #[test]
    fn display_name_without_display_field_keeps_legacy_fallback() {
        let with_email = account("a-1", Some("uid-1"), "小明", Some("a@b.c"));
        assert_eq!(account_display_name(&with_email), "a@b.c");
        let no_email = account("a-2", Some("uid-2"), "小明", None);
        assert_eq!(account_display_name(&no_email), "小明");
    }

    /// displayField = note / phone 时优先取对应字段，取不到回退原兜底链。
    #[test]
    fn display_name_follows_display_field_with_fallback() {
        let mut acc = account("a-1", Some("uid-1"), "小明", None);
        acc["note"] = json!("工作号");
        acc["displayField"] = json!("note");
        assert_eq!(account_display_name(&acc), "工作号");

        acc["note"] = Value::Null;
        assert_eq!(account_display_name(&acc), "小明", "备注为空应回退昵称");

        acc["displayField"] = json!("phone");
        assert_eq!(account_display_name(&acc), "小明", "无手机号应回退昵称");
        acc["profile_raw"] = json!({"phoneNumber": "13800138000"});
        assert_eq!(account_display_name(&acc), "13800138000");

        acc["displayField"] = json!("nickname");
        assert_eq!(account_display_name(&acc), "小明");
    }

    /// account_meta 下发手机号（实时读 profile_raw）、备注与显示字段。
    #[test]
    fn account_meta_exposes_phone_note_and_display_field() {
        let mut acc = account("a-1", Some("uid-1"), "小明", None);
        acc["profile_raw"] = json!({"phoneNumber": "13800138000"});
        acc["note"] = json!("工作号");
        acc["displayField"] = json!("phone");
        let meta = account_meta(&acc);
        assert_eq!(meta["phoneNumber"], "13800138000");
        assert_eq!(meta["note"], "工作号");
        assert_eq!(meta["displayField"], "phone");

        // profile_raw 缺失或异常形态：手机号折叠为 null，不泄露对象。
        let bare = account("a-2", Some("uid-2"), "小红", None);
        let meta = account_meta(&bare);
        assert!(meta["phoneNumber"].is_null());
        assert!(meta["note"].is_null());
        assert!(meta["displayField"].is_null());
    }

    /// 更新接口：设置 / 清空备注、切换显示字段、只更新传入项。
    #[test]
    fn update_account_display_sets_note_and_field() {
        let mut accounts = vec![account("a-1", Some("uid-1"), "小明", None)];

        let updated = update_account_display_in(
            &mut accounts,
            "a-1",
            &json!({"note": "  工作号  ", "displayField": "note"}),
        )
        .expect("valid patch should apply");
        assert_eq!(updated["note"], "工作号", "备注应 trim");
        assert_eq!(updated["displayField"], "note");

        // 只改显示字段：备注保持。
        update_account_display_in(&mut accounts, "a-1", &json!({"displayField": "nickname"}))
            .expect("field-only patch should apply");
        assert_eq!(accounts[0]["note"], "工作号");
        assert_eq!(accounts[0]["displayField"], "nickname");

        // 显式 null 与纯空白都等价于清空。
        update_account_display_in(&mut accounts, "a-1", &json!({"note": null}))
            .expect("null note should clear");
        assert!(accounts[0]["note"].is_null());
        update_account_display_in(&mut accounts, "a-1", &json!({"note": "   "}))
            .expect("blank note should clear");
        assert!(accounts[0]["note"].is_null());
    }

    /// 更新接口的校验：非法字段 / 未知 id / 超长备注都不写入。
    #[test]
    fn update_account_display_rejects_invalid_patch() {
        let mut accounts = vec![account("a-1", Some("uid-1"), "小明", None)];

        assert!(
            update_account_display_in(&mut accounts, "a-1", &json!({"displayField": "email"}))
                .is_err(),
            "非白名单显示字段应拒绝"
        );
        assert!(
            update_account_display_in(&mut accounts, "a-1", &json!({"note": 42})).is_err(),
            "非字符串备注应拒绝"
        );
        assert!(
            update_account_display_in(&mut accounts, "missing", &json!({"note": "x"})).is_err(),
            "未知账号应报错"
        );
        let long = "字".repeat(NOTE_MAX_CHARS + 1);
        assert!(
            update_account_display_in(&mut accounts, "a-1", &json!({"note": long})).is_err(),
            "超长备注应拒绝"
        );
        // 任一失败都不应留下部分更新。
        assert!(accounts[0].get("note").is_none());
        assert!(accounts[0].get("displayField").is_none());
    }

    /// 采集合并（扫码重登）保留本地备注与显示选择。
    #[test]
    fn collected_upsert_preserves_local_display_fields() {
        let mut existing = account("a-1", Some("uid-1"), "小明", None);
        existing["note"] = json!("工作号");
        existing["displayField"] = json!("note");
        let mut accounts = vec![existing];

        let collected = account("a-1", Some("uid-1"), "小明（官方更新）", None);
        let saved = upsert_collected_account(&mut accounts, collected);
        assert_eq!(saved["note"], "工作号");
        assert_eq!(saved["displayField"], "note");
        assert_eq!(saved["nickname"], "小明（官方更新）");
    }

    /// token 刷新路径（upsert_account_in）保留本地展示字段。
    #[test]
    fn refresh_upsert_preserves_local_display_fields() {
        let mut existing = account("a-1", Some("uid-1"), "小明", None);
        existing["note"] = json!("工作号");
        existing["displayField"] = json!("phone");
        let mut accounts = vec![existing];

        let refreshed = account("a-1", Some("uid-1"), "小明", None);
        upsert_account_in(&mut accounts, &refreshed);
        assert_eq!(accounts[0]["note"], "工作号");
        assert_eq!(accounts[0]["displayField"], "phone");
    }

    // -----------------------------------------------------------------------
    // T1：持久化落盘 / 并发锁 / 写入前校验（真实磁盘回归，禁止只断言 is_ok）
    // -----------------------------------------------------------------------

    fn account_store_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-switch-accounts-t1-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("temp store root should be creatable");
        dir
    }

    fn store_path(dir: &Path) -> std::path::PathBuf {
        dir.join("accounts.json")
    }

    fn read_raw(path: &Path) -> String {
        std::fs::read_to_string(path).expect("accounts.json should be readable")
    }

    fn tmp_residue(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .expect("store dir should be readable")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".tmp-"))
            })
            .collect()
    }

    /// 五义归三态：空串 / 半截 JSON / 非数组 / 权限失败一律 Unavailable，
    /// 合法数组（含 `[]`）一律 Ready，仅文件不存在是 Missing。
    #[test]
    fn accounts_state_matrix_distinguishes_missing_ready_and_unavailable() {
        let dir = account_store_dir("state-matrix");
        let path = store_path(&dir);

        assert!(
            matches!(read_accounts_state(&path), AccountsState::Missing),
            "文件不存在 = Missing（允许初始化）"
        );

        let cases: &[(&str, &str, bool)] = &[
            ("合法数组", r#"[{"id":"a"}]"#, true),
            ("合法空数组", "[]", true),
            ("空串", "", false),
            ("半截 JSON", r#"[{"id":"a""#, false),
            ("合法但非数组", r#"{"id":"a"}"#, false),
            ("空白串", "   \n", false),
        ];
        for (label, text, expect_ready) in cases {
            std::fs::write(&path, text).unwrap();
            let is_ready = matches!(read_accounts_state(&path), AccountsState::Ready(_));
            assert_eq!(is_ready, *expect_ready, "{label} 的三态判定错误");
        }

        // 权限/目录形态同样归入 Unavailable，而不是 Missing（不得重建空表）。
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            matches!(read_accounts_state(&path), AccountsState::Unavailable(_)),
            "主文件不可读必须 Unavailable，不得当成首次使用"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 合法 `[]` 不误伤；损坏库拒绝写入且主文件逐字节保留（零数据丢失）。
    #[test]
    fn empty_store_is_valid_and_corrupt_store_is_never_overwritten() {
        let dir = account_store_dir("empty-and-corrupt");
        let path = store_path(&dir);

        std::fs::write(&path, "[]").unwrap();
        let added = with_accounts_write(&path, |accounts| {
            accounts.push(account("fresh", Some("uid-fresh"), "新账号", None));
            Ok(())
        });
        assert!(added.is_ok(), "合法空库不得被判为损坏");
        assert_eq!(load_accounts_from_path(&path).len(), 1);

        let corrupt = r#"[{"id":"half""#;
        std::fs::write(&path, corrupt).unwrap();
        let rejected = with_accounts_write(&path, |accounts| {
            accounts.push(account("intruder", Some("uid-intruder"), "入侵", None));
            Ok(())
        });
        assert!(rejected.is_err(), "损坏库必须拒绝写入");
        assert_eq!(read_raw(&path), corrupt, "拒绝写入时原文件必须原样保留");
        assert!(tmp_residue(&dir).is_empty(), "拒绝写入不应产生 tmp 残留");
        assert!(
            load_accounts_from_path(&path).is_empty(),
            "展示读仍安全降级为空，不因损坏崩溃"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 崩在 rename 之前：主文件完好、仅残留 `.tmp-*`；残留不得当损坏信号。
    #[test]
    fn tmp_residue_is_not_a_corruption_signal_and_main_file_stays_readable() {
        let dir = account_store_dir("tmp-residue");
        let path = store_path(&dir);
        let valid = serde_json::to_string_pretty(&[account(
            "kept",
            Some("uid-kept"),
            "保留账号",
            None,
        )])
        .unwrap();
        std::fs::write(&path, &valid).unwrap();
        std::fs::write(dir.join("accounts.json.tmp-deadbeef"), r#"[{"id":"half""#).unwrap();

        assert_eq!(
            load_accounts_from_path(&path).len(),
            1,
            "tmp 残留不得影响展示读"
        );

        let result = with_accounts_write(&path, |accounts| {
            accounts.push(account("added", Some("uid-added"), "新账号", None));
            Ok(())
        });
        assert!(result.is_ok(), "存在 tmp 残留但主文件合法时应正常可写");
        let persisted = load_accounts_from_path(&path);
        assert_eq!(persisted.len(), 2, "崩溃后 accounts.json 必须完整可读");
        assert!(find_account_in(&persisted, "kept").is_some());
        assert!(find_account_in(&persisted, "added").is_some());
        assert!(
            tmp_residue(&dir).len() == 1,
            "历史 tmp 残留保留，不作损坏信号也不被误删"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 注入写失败（互斥不可用 / rename 被目录占据）：绝不报告成功，主文件完好，
    /// 无半写 tmp 残留，故障排除后写路径可恢复。
    #[test]
    fn injected_write_failure_never_reports_success_and_leaves_main_file_intact() {
        let dir = account_store_dir("write-failure");
        let path = store_path(&dir);
        let original =
            serde_json::to_string_pretty(&[account("kept", Some("uid-kept"), "保留账号", None)])
                .unwrap();
        std::fs::write(&path, &original).unwrap();

        std::fs::create_dir(accounts_lock_file(&path)).unwrap();
        let blocked = with_accounts_write(&path, |accounts| {
            accounts.push(account("ghost", Some("uid-ghost"), "幽灵", None));
            Ok(())
        });
        assert!(blocked.is_err(), "拿不到互斥时不得报告成功");
        assert_eq!(read_raw(&path), original, "写失败不得触碰主文件");
        std::fs::remove_dir(accounts_lock_file(&path)).unwrap();

        let blocked_path = dir.join("blocked/accounts.json");
        std::fs::create_dir_all(blocked_path.parent().unwrap()).unwrap();
        std::fs::create_dir(&blocked_path).unwrap();
        let failed = save_accounts_to_path(&blocked_path, &[account("x", None, "x", None)]);
        assert!(failed.is_err(), "rename 失败不得报告成功");
        assert!(
            tmp_residue(blocked_path.parent().unwrap()).is_empty(),
            "失败后 tmp 必须清理"
        );
        assert!(blocked_path.is_dir(), "目标目录形态未被破坏");

        let recovered = with_accounts_write(&path, |accounts| {
            accounts.push(account("recovered", Some("uid-recovered"), "恢复", None));
            Ok(())
        });
        assert!(recovered.is_ok(), "故障排除后写路径必须可用");
        assert_eq!(load_accounts_from_path(&path).len(), 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 落盘内容逐条一致、是合法 JSON 数组、成功写入不留 tmp 残留。
    #[test]
    fn persisted_store_is_exact_json_with_no_tmp_residue() {
        let dir = account_store_dir("durable");
        let path = store_path(&dir);
        let records = vec![
            account("a", Some("uid-a"), "甲", None),
            account("b", Some("uid-b"), "乙", None),
        ];
        save_accounts_to_path(&path, &records).expect("durable write should succeed");

        assert_eq!(load_accounts_from_path(&path), records, "落盘内容必须逐条一致");
        assert!(tmp_residue(&dir).is_empty(), "成功写入不得留下 tmp 残留");
        assert!(serde_json::from_str::<Value>(&read_raw(&path))
            .unwrap()
            .is_array());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 并发 Lost Update：6 个写者在同一把锁下串行提交，一条更新都不能丢。
    #[test]
    fn concurrent_writers_do_not_lose_updates() {
        use std::sync::{Arc, Barrier};

        let dir = account_store_dir("concurrent");
        let path = store_path(&dir);
        std::fs::write(&path, "[]").unwrap();

        const WRITERS: usize = 6;
        let start = Arc::new(Barrier::new(WRITERS + 1));
        let handles: Vec<_> = (0..WRITERS)
            .map(|index| {
                let path = path.clone();
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    with_accounts_write(&path, |accounts| {
                        // 放大 RMW 窗口：无锁实现必然在这里互相覆盖。
                        std::thread::sleep(Duration::from_millis(2));
                        let id = format!("writer-{index}");
                        let uid = format!("uid-{index}");
                        accounts.push(account(&id, Some(&uid), "并发写", None));
                        Ok(())
                    })
                })
            })
            .collect();
        start.wait();
        for handle in handles {
            let outcome = handle.join().unwrap();
            assert!(outcome.is_ok(), "并发写者不得被误拒：{outcome:?}");
        }

        let persisted = load_accounts_from_path(&path);
        assert_eq!(persisted.len(), WRITERS, "并发 RMW 不得丢任何一条更新");
        for index in 0..WRITERS {
            assert!(
                find_account_in(&persisted, &format!("writer-{index}")).is_some(),
                "writer-{index} 的更新丢失"
            );
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 外部进程持有 accounts.lock 时：所有写者（含删除）有界失败、不绕过锁，
    /// 主文件逐字节不动；释放后立即恢复。
    #[test]
    fn externally_held_lock_blocks_every_writer_without_bypassing() {
        let dir = account_store_dir("held-lock");
        let path = store_path(&dir);
        let original =
            serde_json::to_string_pretty(&[account("kept", Some("uid-kept"), "保留账号", None)])
                .unwrap();
        std::fs::write(&path, &original).unwrap();

        let held = crate::modules::session_link::try_lock_file(&accounts_lock_file(&path))
            .expect("test should be able to hold the accounts lock");
        let blocked = with_accounts_write(&path, |accounts| {
            accounts.push(account("ghost", Some("uid-ghost"), "幽灵", None));
            Ok(())
        });
        assert!(blocked.is_err(), "锁被占用时不得绕过互斥");
        assert!(
            delete_account_from_path(&path, "kept").is_err(),
            "删除同样不得绕过锁"
        );
        assert_eq!(read_raw(&path), original, "被阻塞的写不得改动主文件");
        drop(held);

        let released = with_accounts_write(&path, |accounts| {
            accounts.push(account("after", Some("uid-after"), "后续", None));
            Ok(())
        });
        assert!(released.is_ok(), "锁释放后必须立即恢复可写");
        assert_eq!(load_accounts_from_path(&path).len(), 2);
        delete_account_from_path(&path, "kept").expect("锁释放后删除应成功");
        assert_eq!(load_accounts_from_path(&path).len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 纯信封采集（本次没有任何工具明文族）不得因历史客户端快照被标成双凭据：
    /// 只有本次确实采到明文工具凭据时，才保留客户端快照并开启 dual_credentials。
    #[test]
    fn dual_credentials_not_set_for_envelope_only_collected() {
        let snapshot = json!({
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
            "refresh_token": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
            "refreshedAt": 222,
            "auth_raw": {"auth": {"lastRefreshTime": 222}},
        });
        // 已有记录只有客户端快照族，顶层没有可用明文：缺字段 / 空串 / 旧信封三种历史形态。
        for top_level in [
            json!({}),
            json!({"access_token": "", "refresh_token": ""}),
            json!({
                "access_token": {"$wbEncrypted": 1, "envelope": "OLD-TOP-AT"},
                "refresh_token": {"$wbEncrypted": 1, "envelope": "OLD-TOP-RT"},
            }),
        ] {
            let mut existing = json!({
                "id": "a-env",
                "uid": "uid-env",
                "refreshedAt": 111,
                "desktop_credentials": snapshot.clone(),
            });
            for (key, value) in top_level.as_object().unwrap() {
                existing[key] = value.clone();
            }
            let mut accounts = vec![existing];
            assert!(!has_plaintext_credentials(&accounts[0]));

            let new_at = json!({"$wbEncrypted": 1, "envelope": "NEW-ENV-AT"});
            let new_rt = json!({"$wbEncrypted": 1, "envelope": "NEW-ENV-RT"});
            let saved = upsert_collected_account(
                &mut accounts,
                json!({
                    "uid": "uid-env",
                    "access_token": new_at,
                    "refresh_token": new_rt,
                    "refreshedAt": 333,
                }),
            );

            for record in [&saved, &accounts[0]] {
                assert!(
                    record.get("dual_credentials").and_then(Value::as_bool) != Some(true),
                    "纯信封采集不得被标成双凭据: {record}"
                );
                assert!(!has_dual_credentials(record));
                assert!(
                    !has_plaintext_credentials(record),
                    "不得把信封落成明文顶层凭据: {record}"
                );
                assert_eq!(record["access_token"], new_at, "顶层仍为本次信封原样");
                assert_eq!(record["refresh_token"], new_rt);
                assert_eq!(record["refreshedAt"], 333);
            }
        }
    }
}

// 手动添加账号（token 方式）已随 UI 入口「手动添加」一并下线；
// `identity_email` 中的 "手动添加" 占位过滤保留，用于兼容历史手动添加的旧账号。
