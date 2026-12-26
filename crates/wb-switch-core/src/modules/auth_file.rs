//! 官方认证文件 `workbuddy-desktop.info` 的路径与读写（四段 JSON）。
//!
//! 对照 server.py `auth_file_path` / `workbuddy_app_path` / `read_auth_file` /
//! `import_from_auth_file`。切换写入（build_account_obj / build_auth_obj /
//! write_account_to_auth_file）在阶段 2 随 switch.rs 落地。

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::modules::account::{get_str, secret_value};
use crate::modules::config::{atomic_write, backup_dir, now_ms, utc_iso};
use crate::modules::session_backup;
use crate::modules::variant::WbVariant;

/// WorkBuddy 官方认证文件路径（按档位，与 cockpit 一致）。
pub fn auth_file_path(variant: WbVariant) -> PathBuf {
    variant.auth_file_path()
}

/// WorkBuddy 应用路径（按档位）。
pub fn workbuddy_app_path(variant: WbVariant) -> PathBuf {
    #[cfg(target_os = "macos")]
    return crate::modules::process::macos_workbuddy_app_path(variant);

    #[cfg(target_os = "windows")]
    {
        // 探测顺序：运行进程 Path → 缓存 → 注册表 → 环境变量/盘符扫描。
        // 都找不到时返回 LOCALAPPDATA 默认路径，供启动失败文案写出尝试路径。
        if let Some(exe) = crate::modules::process::windows_workbuddy_exe_path(variant) {
            return exe;
        }
        return crate::modules::process::windows_default_app_path(variant);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return variant.linux_app_path();
}

/// 读取认证文件 JSON；不存在或解析失败返回 None。
pub fn read_auth_file(variant: WbVariant) -> Option<Value> {
    read_auth_file_at(&auth_file_path(variant))
}

/// 读取指定路径的认证文件（单测注入临时登录态文件用）。
///
/// 退出标记优先：WorkBuddy 先写 `<auth>.logged-out` 再移走认证文件，标记存在时
/// 即使认证文件内容仍在也视为未登录（与官方客户端语义一致）。
pub fn read_auth_file_at(path: &Path) -> Option<Value> {
    if is_logged_out_path(path) || !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 官方退出标记是否存在（`auth_file.rs` 与 `refresh.rs` 共用同一判定，避免各写一份后缀拼接）。
pub(crate) fn is_logged_out_path(auth_path: &Path) -> bool {
    logout_marker_path(auth_path).exists()
}

/// 首屏账号快照缓存文件名（WorkBuddy 5.13.2 起，位于数据根 `storage/skeleton/` 下）。
const FIRST_SCREEN_ACCOUNT_SNAPSHOT: &str = "account-snapshot.json";

/// 清理首屏账号快照缓存。
///
/// 新版客户端启动首屏会读取这份缓存；切号后不清会先闪出旧账号身份/外观。
/// 删除失败不阻断切换：缓存只是首屏优化，认证文件才是登录态的唯一事实来源。
pub fn clear_first_screen_account_snapshot(variant: WbVariant) {
    clear_first_screen_account_snapshot_at(&variant.data_root());
}

fn clear_first_screen_account_snapshot_at(data_root: &Path) {
    let snapshot = data_root
        .join("storage")
        .join("skeleton")
        .join(FIRST_SCREEN_ACCOUNT_SNAPSHOT);
    match std::fs::remove_file(&snapshot) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "[auth] 清理首屏账号快照失败（{}）：{error}",
            snapshot.display()
        ),
    }
}

/// 切换前备份当前认证文件。对照 server.py `backup_auth_file`。
///
/// 三态语义不可合并：旧实现把「文件不存在」与「复制失败」都吞成 `None`，
/// 导致磁盘满/权限受限时仍继续覆盖认证文件，切号失败再也回不到原账号。
/// - `Ok(Some(dest))`：原文件存在且已可靠复制，可作为人工恢复依据；
/// - `Ok(None)`：原文件本就不存在，无可备份内容——允许继续，如实上报；
/// - `Err(reason)`：目录创建或复制失败——调用方必须中止，绝不写认证。
pub fn backup_auth_file(variant: WbVariant) -> Result<Option<PathBuf>, String> {
    backup_auth_file_at(&auth_file_path(variant), &backup_dir(), variant)
}

/// 路径注入的备份接缝：真实落盘的失败分支无需改动全局 HOME 即可测试。
fn backup_auth_file_at(
    path: &Path,
    dir: &Path,
    variant: WbVariant,
) -> Result<Option<PathBuf>, String> {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "检查认证文件失败（{}）：{error}，已中止切换，未写入目标账号",
                path.display()
            ));
        }
    }
    std::fs::create_dir_all(dir).map_err(|error| {
        format!(
            "创建认证备份目录失败（{}）：{error}，已中止切换，未写入目标账号",
            dir.display()
        )
    })?;
    let dest = dir.join(variant.backup_file_name(&utc_iso()));
    std::fs::copy(path, &dest).map_err(|error| {
        format!(
            "备份认证文件失败（{} → {}）：{error}，已中止切换，未写入目标账号",
            path.display(),
            dest.display()
        )
    })?;
    Ok(Some(dest))
}

/// 从账号库记录构造官方 account 字段。对照 server.py `build_account_obj`。
pub fn build_account_obj(acc: &Value) -> Value {
    let mut obj: Map<String, Value> = match acc.get("profile_raw") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    obj.insert(
        "uid".to_string(),
        acc.get("uid").cloned().unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "nickname".to_string(),
        acc.get("nickname").cloned().unwrap_or_else(|| json!("")),
    );
    setdefault(&mut obj, "type", json!("personal"));
    setdefault(&mut obj, "accountType", json!(""));
    setdefault(&mut obj, "idp", json!(""));
    setdefault(&mut obj, "oneidAccountId", json!(""));
    setdefault(&mut obj, "areaInfoComplete", json!(false));
    setdefault(&mut obj, "isCurrentOneIdEnterprise", json!(false));
    setdefault(&mut obj, "isCurrentOneIdPersonal", json!(false));
    setdefault(&mut obj, "isFirstLogin", json!(false));
    setdefault(&mut obj, "isCreator", json!(false));
    setdefault(&mut obj, "isAdmin", json!(false));
    setdefault(&mut obj, "uin", json!(""));
    setdefault(&mut obj, "phoneNumber", json!(""));
    setdefault(&mut obj, "lastLogin", json!(true));
    setdefault(&mut obj, "pluginEnabled", json!(true));
    setdefault(
        &mut obj,
        "deployStatus",
        json!({"statusCode": 0, "statusMsg": "", "detailMsg": ""}),
    );
    setdefault(
        &mut obj,
        "sso",
        json!({"domain": "", "domainModifiedTimes": 0}),
    );
    Value::Object(obj)
}

/// Export is not a refresh. Retain the newest recorded refresh time, allowing
/// both Switch refreshes and subsequently collected native refresh metadata.
/// Unknown/invalid times stay zero instead of starting a new native cooldown.
fn recorded_refresh_time(acc: &Value, auth: &Map<String, Value>, now: i64) -> i64 {
    let normalize = |value: &Value| -> Option<i64> {
        let timestamp = value
            .as_i64()
            .or_else(|| value.as_str()?.trim().parse::<i64>().ok())?;
        if timestamp <= 0 {
            return None;
        }
        let timestamp = if timestamp < 10_000_000_000 {
            timestamp.checked_mul(1000)?
        } else {
            timestamp
        };
        (timestamp <= now).then_some(timestamp)
    };
    [acc.get("refreshedAt"), auth.get("lastRefreshTime")]
        .into_iter()
        .flatten()
        .filter_map(normalize)
        .max()
        .unwrap_or(0)
}

/// 从账号库记录构造官方 auth 字段。对照 server.py `build_auth_obj`。
///
/// 凭据相关字段全部取自 `account::effective_auth_account`：桌面快照作凭据源时
/// （单持有者下快照比明文更新，或双凭据账号始终给客户端写客户端快照）写 live 用快照，
/// 否则用账号 API 明文。
pub fn build_auth_obj(acc: &Value) -> Value {
    let effective = crate::modules::account::effective_auth_account(acc);
    let acc = &effective;
    let mut obj: Map<String, Value> = Map::new();
    let raw = acc.get("auth_raw");
    if let Some(Value::Object(m)) = raw {
        let inner = match m.get("auth") {
            Some(Value::Object(im)) => im.clone(),
            _ => m.clone(),
        };
        obj.extend(inner);
    }
    let token_type = acc
        .get("token_type")
        .and_then(|v| v.as_str())
        .unwrap_or("Bearer")
        .to_string();
    let expires_at = acc.get("expiresAt").and_then(|v| v.as_i64());
    let now = now_ms();

    // token 可能是明文字符串或 WorkBuddy 5.6 加密信封：信封必须原样写回，
    // 由 WorkBuddy 读取时自行解密（同一 keyblob）。降级为空串会静默毁掉登录态。
    obj.insert(
        "accessToken".to_string(),
        secret_value(acc, "access_token").unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "refreshToken".to_string(),
        secret_value(acc, "refresh_token").unwrap_or_else(|| json!("")),
    );
    obj.insert("tokenType".to_string(), token_type.into());
    obj.insert(
        "domain".to_string(),
        get_str(acc, "domain").unwrap_or_default().into(),
    );
    let last_refresh_time = recorded_refresh_time(acc, &obj, now);
    obj.insert("lastRefreshTime".to_string(), json!(last_refresh_time));
    setdefault(
        &mut obj,
        "scope",
        json!("openid profile offline_access email"),
    );

    if let Some(expires_at) = expires_at {
        obj.insert("expiresAt".to_string(), json!(expires_at));
        obj.insert(
            "expiresIn".to_string(),
            json!(((expires_at - now) / 1000).max(0)),
        );
        let refresh_exp = raw
            .and_then(|r| r.get("refreshExpiresAt"))
            .and_then(|v| v.as_i64())
            .unwrap_or(expires_at);
        if !obj.contains_key("refreshExpiresAt") {
            obj.insert("refreshExpiresAt".to_string(), json!(refresh_exp));
        }
        obj.insert(
            "refreshExpiresIn".to_string(),
            json!(((refresh_exp - now) / 1000).max(0)),
        );
    } else {
        setdefault(&mut obj, "expiresIn", json!(0));
        setdefault(&mut obj, "refreshExpiresIn", json!(0));
    }
    setdefault(&mut obj, "notBeforePolicy", json!(0));
    setdefault(&mut obj, "sessionState", json!(""));
    Value::Object(obj)
}

/// 把账号写入官方认证文件（原子写 + 写后校验 + 失败自动回滚）。
/// 对外签名保持不变：`switch.rs` 与集成测试仍只用 `(acc, variant)`。
/// 对照 server.py `write_account_to_auth_file`。
pub fn write_account_to_auth_file(acc: &Value, variant: WbVariant) -> Result<(), String> {
    write_account_to_auth_file_at(acc, &auth_file_path(variant))
}

fn write_account_to_auth_file_at(acc: &Value, path: &Path) -> Result<(), String> {
    commit_auth_write_with(acc, path, atomic_write, finalize_auth_write)
}

/// 认证写入事务：写前快照 → 写盘 → 写后收尾 → 任一阶段失败自动回滚。
///
/// `write` 与 `finalize` 是可注入接缝：生产传入 `atomic_write` 与「读回校验 +
/// 清理退出标记」，测试可注入失败钩子，真实落盘验证任意阶段的失败都被回滚。
/// 绝不假设「写盘返回 Err ⇒ 文件未被改动」：config::atomic_write 会在 rename
/// 已成功后因父目录 fsync 失败返回 Err，此时主文件已是新内容。
fn commit_auth_write_with<F>(
    acc: &Value,
    path: &Path,
    write: fn(&Path, &str) -> std::io::Result<()>,
    finalize: F,
) -> Result<(), String>
where
    F: FnOnce(&Path, &Value) -> Result<(), String>,
{
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    // 边界一次性归一化：整份原文件字节同时充当回滚源与 allAccounts 解析源，
    // 避免两次读取之间出现不一致；「不存在」与「读失败」严格区分。
    let original = snapshot_auth_bytes(path)?;
    let existing = original
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .unwrap_or_else(|| json!({}));
    eprintln!(
        "[auth] write_account: existing is_object={} allAccounts_len={}",
        existing.is_object(),
        existing
            .get("allAccounts")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    );

    let (content, expect_token) = build_session_content(acc, &existing)?;
    let outcome = match write(path, &content) {
        Ok(()) => finalize(path, &expect_token),
        Err(error) => {
            eprintln!("[auth] atomic_write FAILED: {error}");
            Err(write_failure_message(error))
        }
    };

    // 写盘可能在 rename 已成功后才返回 Err（父目录 fsync 失败），因此不能按
    // 「哪个阶段失败」决定是否回滚：只要 commit 未成功，一律恢复到写前字节。
    match outcome {
        Ok(()) => Ok(()),
        Err(reason) => Err(rollback_auth_file(path, &original, reason)),
    }
}

/// 写前快照：不存在 → None（允许继续）；读失败 → Err（绝不误判为无文件后覆盖）。
fn snapshot_auth_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "读取当前认证文件失败（{}）：{error}",
            path.display()
        )),
    }
}

/// 纯业务计算：合并 allAccounts 并序列化，返回写盘内容与期望的 accessToken。
fn build_session_content(acc: &Value, existing: &Value) -> Result<(String, Value), String> {
    let all_accounts = existing
        .get("allAccounts")
        .cloned()
        .or_else(|| existing.get("accounts").cloned())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let account_obj = build_account_obj(acc);
    let auth_obj = build_auth_obj(acc);

    // 把目标账号并入 allAccounts（去重：按 uid 或 id）
    let target_uid = get_str(acc, "uid").unwrap_or_default();
    let mut all: Vec<Value> = all_accounts.as_array().cloned().unwrap_or_default();
    all.retain(|a| {
        let primary = a
            .get("uid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                a.get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        primary != target_uid
    });
    all.push(account_obj.clone());
    eprintln!("[auth] write_account: merged allAccounts len={}", all.len());

    let session = json!({
        "account": &account_obj,
        "auth": &auth_obj,
        "accounts": &all,
        "allAccounts": &all,
    });
    let content = serde_json::to_string_pretty(&session).map_err(|e| e.to_string())?;
    let expect_token = auth_obj.get("accessToken").cloned().unwrap_or(Value::Null);
    Ok((content, expect_token))
}

fn write_failure_message(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return "无权限写入认证文件：请打开 系统设置→隐私与安全性→App 管理，允许本 App 控制 WorkBuddy 的数据（或为其开启『完全磁盘访问』后重试）"
            .to_string();
    }
    error.to_string()
}

/// 写后校验按值比较：accessToken 可能是明文字符串，也可能是 WorkBuddy 5.6 加密信封。
fn verify_written_token(written: &Value, expect_token: &Value) -> Result<(), String> {
    let written_token = written
        .get("auth")
        .and_then(|a| a.get("accessToken"))
        .cloned()
        .unwrap_or(Value::Null);
    if written_token != *expect_token {
        return Err("认证文件写后校验失败，未写入目标账号".to_string());
    }
    Ok(())
}

/// 写后收尾：读回校验 → 清理官方退出标记。任一失败都由事务统一回滚。
fn finalize_auth_write(path: &Path, expect_token: &Value) -> Result<(), String> {
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    verify_written_token(&written, expect_token)?;

    // WorkBuddy 优先读取退出标记：即使认证文件已有凭据，标记仍存在时也视为未登录。
    // 清理失败时标记保持原样，配合认证文件回滚即可完整复原切换前状态。
    let marker = logout_marker_path(path);
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "清理 WorkBuddy 退出标记失败（{}）：{error}",
                marker.display()
            ));
        }
    }
    Ok(())
}

/// 把认证文件恢复到写前字节；原文件本就不存在时恢复为「不存在」。
///
/// 回滚写回复用 `durable_write`（sync_all + 原子 rename + 同步父目录），
/// 让「回滚过程中断电」也不会留下半写入的认证文件。回滚失败必须如实上报，
/// 绝不假装已经回到原账号。
fn rollback_auth_file(path: &Path, original: &Option<Vec<u8>>, reason: String) -> String {
    let restored = match original {
        Some(bytes) => session_backup::durable_write(path, bytes),
        None => remove_auth_file_if_present(path),
    };
    // durable_write 与 atomic_write 一样，可能在 rename 已成功后因父目录 fsync
    // 失败返回 Err（保守误报，数据其实已落盘）。唯一可信判据是落盘字节是否
    // 真的回到写前状态，而不是写操作的返回值。
    if auth_file_matches_snapshot(path, original) {
        return format!("{reason}；已自动回滚认证文件到切换前的账号");
    }
    let detail = restored
        .err()
        .map(|error| error.to_string())
        .unwrap_or_else(|| "回滚后内容仍与切换前不符".to_string());
    // 无原文件时本就没有磁盘备份，不能给出「从备份恢复」的误导指引。
    let recovery = match original {
        Some(_) => format!("请从 {} 中的备份手动恢复", backup_dir().display()),
        None => "切换前无认证文件，请手动删除该认证文件后重试".to_string(),
    };
    format!(
        "{reason}；但回滚认证文件失败（{detail}）：当前认证文件可能仍为目标账号，{recovery}"
    )
}

/// 回滚是否成功的唯一判据：认证文件当前字节与写前快照逐字节一致。
fn auth_file_matches_snapshot(path: &Path, original: &Option<Vec<u8>>) -> bool {
    match (original, std::fs::read(path)) {
        (Some(expected), Ok(actual)) => actual == *expected,
        (None, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => true,
        _ => false,
    }
}

/// 定义错误出局：文件已不存在就是回滚目标已达成，无需报错。
fn remove_auth_file_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// 官方退出标记是在完整认证文件名后追加后缀，不能替换 `.info` 扩展名。
fn logout_marker_path(auth_path: &Path) -> PathBuf {
    let mut marker = auth_path.as_os_str().to_os_string();
    marker.push(".logged-out");
    PathBuf::from(marker)
}

fn setdefault(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !map.contains_key(key) {
        map.insert(key.to_string(), value);
    }
}

/// 从当前 WorkBuddy 登录态导入账号。对照 server.py `import_from_auth_file`。
pub fn import_from_auth_file(variant: WbVariant) -> Option<Value> {
    imported_account_from_root(read_auth_file(variant)?, variant)
}

fn imported_account_from_root(root: Value, variant: WbVariant) -> Option<Value> {
    let account_obj = root
        .get("account")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let auth_obj = root
        .get("auth")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    let uid = get_str(&root, "uid").or_else(|| get_str(&account_obj, "uid"));
    let uid = uid.or_else(|| get_str(&account_obj, "id"));
    // WorkBuddy 5.6 起 nickname/accessToken/refreshToken 可能是 `{$wbEncrypted, envelope}`
    // 加密信封：这里必须原样保留（secret_value），不能 get_str 强转字符串——
    // 否则 accessToken 取不到导致导入恒 400，切换写回时也会把信封覆盖成空串。
    let nickname = secret_value(&root, "nickname")
        .or_else(|| secret_value(&root, "name"))
        .or_else(|| secret_value(&account_obj, "nickname"))
        .or_else(|| secret_value(&account_obj, "label"));
    let email = get_str(&root, "email")
        .or_else(|| get_str(&account_obj, "email"))
        .or_else(|| get_str(&auth_obj, "email"));
    let access_token = secret_value(&auth_obj, "accessToken")
        .or_else(|| secret_value(&auth_obj, "access_token"))
        .or_else(|| secret_value(&root, "accessToken"))
        .or_else(|| secret_value(&root, "access_token"));
    let refresh_token = secret_value(&auth_obj, "refreshToken")
        .or_else(|| secret_value(&auth_obj, "refresh_token"))
        .or_else(|| secret_value(&root, "refreshToken"))
        .or_else(|| secret_value(&root, "refresh_token"));
    let token_type = get_str(&auth_obj, "tokenType")
        .or_else(|| get_str(&auth_obj, "token_type"))
        .unwrap_or_else(|| "Bearer".to_string());
    let domain = get_str(&root, "domain").or_else(|| get_str(&auth_obj, "domain"));
    let expires_at = parse_ts(root.get("expiresAt").or_else(|| auth_obj.get("expiresAt")));
    let refresh_expires_at = parse_ts(
        root.get("refreshExpiresAt")
            .or_else(|| auth_obj.get("refreshExpiresAt")),
    );

    access_token.as_ref()?;

    Some(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "uid": uid,
        "nickname": nickname,
        "email": email,
        "variant": variant.as_str(),
        "enterpriseName": get_str(&root, "enterpriseName")
            .or_else(|| get_str(&root, "enterprise_name"))
            .or_else(|| get_str(&account_obj, "enterpriseName"))
            .or_else(|| get_str(&account_obj, "enterprise_name")),
        "enterpriseId": get_str(&root, "enterpriseId")
            .or_else(|| get_str(&root, "enterprise_id"))
            .or_else(|| get_str(&account_obj, "enterpriseId"))
            .or_else(|| get_str(&account_obj, "enterprise_id")),
        "access_token": access_token,
        "refresh_token": refresh_token,
        "token_type": token_type,
        "domain": domain,
        "expiresAt": expires_at,
        "refreshExpiresAt": refresh_expires_at,
        "auth_raw": root,
        "profile_raw": account_obj,
        "createdAt": now_ms(),
    }))
}

/// 字符串时间戳转 i64（数字原样保留，不做秒/毫秒换算）。
/// 对照 server.py `import_from_auth_file` 的 str→int 逻辑。
fn parse_ts(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|f| f as i64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TempAuthDir(PathBuf);

    impl TempAuthDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wb-switch-auth-file-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn auth_path(&self, variant: WbVariant) -> PathBuf {
            self.0.join(auth_file_path(variant).file_name().unwrap())
        }

        fn marker_path(&self, variant: WbVariant) -> PathBuf {
            // 独立指定官方文件名，避免测试与生产实现共享错误的后缀拼接规则。
            self.0.join(match variant {
                WbVariant::Cn => "workbuddy-desktop.info.logged-out",
                WbVariant::Ai => "workbuddy-desktop-ai.info.logged-out",
            })
        }
    }

    impl Drop for TempAuthDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn successful_auth_write_clears_only_target_logout_marker() {
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            for token in [
                json!("test-access-token"),
                json!({"$wbEncrypted": 1, "envelope": {"v": 1, "wrapped": "test"}}),
            ] {
                let dir = TempAuthDir::new();
                let path = dir.auth_path(variant);
                let marker = dir.marker_path(variant);
                let other_variant = match variant {
                    WbVariant::Cn => WbVariant::Ai,
                    WbVariant::Ai => WbVariant::Cn,
                };
                let other_path = dir.auth_path(other_variant);
                let other_marker = dir.marker_path(other_variant);
                std::fs::write(&marker, "logged-out").unwrap();
                std::fs::write(&other_marker, "other-logout").unwrap();
                std::fs::write(&other_path, "other-session").unwrap();
                let account = json!({"uid": "target", "access_token": token});

                write_account_to_auth_file_at(&account, &path).unwrap();

                assert!(
                    !marker.exists(),
                    "WorkBuddy 会忽略带退出标记的认证文件，切换成功必须清理标记"
                );
                let written = read_auth_file_at(&path).unwrap();
                assert_eq!(written["auth"]["accessToken"], token);
                assert_eq!(written["account"]["uid"], "target");
                assert_eq!(
                    std::fs::read_to_string(other_marker).unwrap(),
                    "other-logout"
                );
                assert_eq!(
                    std::fs::read_to_string(other_path).unwrap(),
                    "other-session"
                );
            }
        }
    }

    #[test]
    fn auth_write_without_logout_marker_remains_idempotent() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        write_account_to_auth_file_at(&account, &path).unwrap();
        write_account_to_auth_file_at(&account, &path).unwrap();

        assert!(!dir.marker_path(WbVariant::Cn).exists());
        let written = read_auth_file_at(&path).unwrap();
        assert_eq!(written["auth"]["accessToken"], "test-access-token");
        assert_eq!(written["allAccounts"].as_array().unwrap().len(), 1);
    }

    /// 退出标记优先：标记存在时即使认证文件内容合法也读不到登录态。
    #[test]
    fn logout_marker_takes_priority_over_auth_file_contents() {
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let dir = TempAuthDir::new();
            let path = dir.auth_path(variant);
            let marker = dir.marker_path(variant);
            write_account_to_auth_file_at(
                &json!({"uid": "u-1", "access_token": "AT-1"}),
                &path,
            )
            .unwrap();
            assert!(read_auth_file_at(&path).is_some());
            assert!(!is_logged_out_path(&path));

            std::fs::write(&marker, "logged-out").unwrap();

            assert!(is_logged_out_path(&path));
            assert!(
                read_auth_file_at(&path).is_none(),
                "退出标记存在时必须视为未登录（{variant:?}）"
            );
            assert_eq!(
                crate::modules::session::current_user_uid_at(&path),
                None,
                "当前用户 uid 同样必须受退出标记约束（{variant:?}）"
            );

            std::fs::remove_file(&marker).unwrap();
            assert_eq!(
                crate::modules::session::current_user_uid_at(&path),
                Some("u-1".to_string())
            );
        }
    }

    #[test]
    fn failed_auth_write_preserves_logout_marker() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let marker = dir.marker_path(WbVariant::Cn);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "existing-data").unwrap();
        std::fs::write(&marker, "logged-out").unwrap();
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        let error = write_account_to_auth_file_at(&account, &path).unwrap_err();
        assert!(
            error.contains("读取当前认证文件失败"),
            "读失败不得被误判为『原文件不存在』而继续覆盖：{error}"
        );

        assert_eq!(std::fs::read_to_string(marker).unwrap(), "logged-out");
        assert_eq!(
            std::fs::read_to_string(path.join("keep")).unwrap(),
            "existing-data"
        );
    }

    /// 退出标记清理失败：不报成功、标记原样保留、认证文件回到切换前的账号。
    #[test]
    fn failed_logout_marker_removal_rolls_back_auth_file() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let marker = dir.marker_path(WbVariant::Cn);

        let original = json!({"uid": "original", "access_token": "OLD-AT"});
        write_account_to_auth_file_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();

        // 用同名非空目录模拟无法 remove_file 的标记，不依赖平台权限行为。
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("keep"), "existing-data").unwrap();
        let account = json!({"uid": "target", "access_token": "test-access-token"});

        let error = write_account_to_auth_file_at(&account, &path).unwrap_err();

        assert!(
            error.contains("退出标记"),
            "错误应说明未清理退出标记：{error}"
        );
        assert!(error.contains("回滚"), "错误应说明已自动回滚：{error}");
        assert!(marker.exists(), "标记清理失败必须保留退出状态");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "认证文件必须逐字节回到原账号"
        );
    }

    #[test]
    fn auth_file_path_is_expected_location() {
        for (variant, expected_name) in [
            (WbVariant::Cn, "workbuddy-desktop.info"),
            (WbVariant::Ai, "workbuddy-desktop-ai.info"),
        ] {
            let path = auth_file_path(variant);
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(expected_name),
                "认证文件名固定（{variant:?}）: {path:?}"
            );
            // 现代（~/.workbuddy{,-ai}/auth）与旧（CodeBuddyExtension/.../auth）都以 auth
            // 为父目录名，不再断言必须落在旧 CodeBuddyExtension 位置。
            assert_eq!(
                path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()),
                Some("auth"),
                "认证文件位于 auth 子目录（{variant:?}）: {path:?}"
            );
        }
    }

    /// 首屏账号快照清理：只删 `storage/skeleton/account-snapshot.json`，不误删同目录其它文件；
    /// 文件本就不存在时静默通过（不得阻断切换）。
    #[test]
    fn clears_only_first_screen_account_snapshot() {
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let dir = TempAuthDir::new();
            let data_root = dir.0.join(match variant {
                WbVariant::Cn => ".workbuddy",
                WbVariant::Ai => ".workbuddy-ai",
            });
            let skeleton = data_root.join("storage").join("skeleton");
            std::fs::create_dir_all(&skeleton).unwrap();
            let snapshot = skeleton.join("account-snapshot.json");
            let sibling = skeleton.join("other-skeleton.json");
            let storage_file = data_root.join("storage").join("session.json");
            std::fs::write(&snapshot, r#"{"account":{"uid":"old"}}"#).unwrap();
            std::fs::write(&sibling, "keep").unwrap();
            std::fs::write(&storage_file, "keep").unwrap();

            clear_first_screen_account_snapshot_at(&data_root);

            assert!(!snapshot.exists(), "首屏快照必须被删除（{variant:?}）");
            assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "keep");
            assert_eq!(std::fs::read_to_string(&storage_file).unwrap(), "keep");

            // 缓存本就不存在（或已清过）：再清一次不得报错、不得删目录。
            clear_first_screen_account_snapshot_at(&data_root);
            assert!(skeleton.is_dir());
        }
    }

    #[test]
    fn auth_export_keeps_latest_known_refresh_time() {
        let old = 1_700_000_000_000_i64;
        let recent = old + 3_600_000;
        for raw in [
            json!({"lastRefreshTime":old}),
            json!({"auth":{"lastRefreshTime":old}}),
        ] {
            let account = json!({"access_token":"FAKE-AT","refresh_token":"FAKE-RT",
                "refreshedAt":recent,"auth_raw":raw});
            let original = account.clone();
            for _ in 0..2 {
                assert_eq!(build_auth_obj(&account)["lastRefreshTime"], recent);
            }
            assert_eq!(
                account, original,
                "Export must not rewrite account metadata"
            );
        }
        // A native refresh collected after a Switch refresh can be newer than
        // the top-level timestamp; keep that known time instead of moving back.
        let account = json!({"refreshedAt":old,"auth_raw":{"auth":{"lastRefreshTime":recent}}});
        assert_eq!(build_auth_obj(&account)["lastRefreshTime"], recent);
    }

    #[test]
    fn auth_export_normalizes_existing_refresh_metadata() {
        let expected = 1_700_000_000_000_i64;
        for value in [
            json!(expected),
            json!(expected.to_string()),
            json!(expected / 1000),
            json!(format!(" {} ", expected / 1000)),
        ] {
            for account in [
                json!({"refreshedAt":value}),
                json!({"auth_raw":{"lastRefreshTime":value}}),
                json!({"auth_raw":{"auth":{"lastRefreshTime":value}}}),
            ] {
                assert_eq!(build_auth_obj(&account)["lastRefreshTime"], expected);
            }
        }
    }

    /// 桌面快照比 API 明文更新：写 live 取快照（客户端轮换出的最新一代信封），
    /// 旧 API 明文/旧过期时间/旧刷新标记不得被导出进 live。
    #[test]
    fn build_auth_obj_prefers_newer_desktop_snapshot_over_plaintext() {
        let api_marker = 1_700_000_000_000_i64;
        let snapshot_marker = api_marker + 60_000;
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "ENV-RT"});
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "nickname": "明文账号",
            "access_token": "API-AT",
            "refresh_token": "API-RT",
            "expiresAt": api_marker + 3_600_000,
            "refreshExpiresAt": api_marker + 86_400_000,
            "refreshedAt": api_marker,
            "auth_raw": {"auth": {"accessToken": "API-AT", "lastRefreshTime": api_marker}},
            "desktop_credentials": {
                "access_token": envelope_at,
                "refresh_token": envelope_rt,
                "expiresAt": snapshot_marker + 3_600_000,
                "refreshExpiresAt": snapshot_marker + 86_400_000,
                "refreshedAt": snapshot_marker,
                "token_type": "Bearer",
                "auth_raw": {
                    "account": {"uid": "uid-1"},
                    "auth": {
                        "accessToken": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
                        "refreshToken": {"$wbEncrypted": 1, "envelope": "ENV-RT"},
                        "expiresAt": snapshot_marker + 3_600_000,
                        "refreshExpiresAt": snapshot_marker + 86_400_000,
                        "lastRefreshTime": snapshot_marker,
                        "tokenType": "Bearer",
                    },
                },
            },
        });
        let auth = build_auth_obj(&account);
        assert_eq!(auth["accessToken"], envelope_at);
        assert_eq!(auth["refreshToken"], envelope_rt);
        assert_eq!(auth["lastRefreshTime"], snapshot_marker);
        assert_eq!(auth["expiresAt"], snapshot_marker + 3_600_000);
        assert_eq!(auth["refreshExpiresAt"], snapshot_marker + 86_400_000);
        assert_eq!(auth["tokenType"], "Bearer");
        // 非凭据字段仍来自账号记录，且导出不改写源记录。
        assert_eq!(build_account_obj(&account)["nickname"], "明文账号");
        assert_eq!(build_account_obj(&account)["uid"], "uid-1");
        assert_eq!(account["access_token"], "API-AT", "导出不得改写账号记录");
    }

    /// 双凭据账号：工具明文族标记更新、客户端快照族较旧，写 live 仍必须整组取客户端
    /// 快照（切号不把工具明文写给客户端），明文 token 一个都不得漏进 live。
    #[test]
    fn build_auth_obj_dual_credentials_writes_desktop_envelope() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let api_marker = snapshot_marker + 60_000;
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "DUAL-ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "DUAL-ENV-RT"});
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "nickname": "双凭据账号",
            "access_token": "TOOL-PLAIN-AT",
            "refresh_token": "TOOL-PLAIN-RT",
            "expiresAt": api_marker + 3_600_000,
            "refreshedAt": api_marker,
            "dual_credentials": true,
            "auth_raw": {
                "auth": {"accessToken": "TOOL-PLAIN-AT", "lastRefreshTime": api_marker},
            },
            "desktop_credentials": {
                "access_token": envelope_at,
                "refresh_token": envelope_rt,
                "expiresAt": snapshot_marker + 3_600_000,
                "refreshedAt": snapshot_marker,
                "token_type": "Bearer",
                "auth_raw": {
                    "account": {"uid": "uid-1"},
                    "auth": {
                        "accessToken": {"$wbEncrypted": 1, "envelope": "DUAL-ENV-AT"},
                        "refreshToken": {"$wbEncrypted": 1, "envelope": "DUAL-ENV-RT"},
                        "expiresAt": snapshot_marker + 3_600_000,
                        "lastRefreshTime": snapshot_marker,
                        "tokenType": "Bearer",
                    },
                },
            },
        });
        let auth = build_auth_obj(&account);
        assert_eq!(auth["accessToken"], envelope_at);
        assert_eq!(auth["refreshToken"], envelope_rt);
        assert_eq!(auth["lastRefreshTime"], snapshot_marker);
        assert_eq!(auth["expiresAt"], snapshot_marker + 3_600_000);
        assert_eq!(auth["tokenType"], "Bearer");
        let text = auth.to_string();
        assert!(
            !text.contains("TOOL-PLAIN-AT"),
            "工具明文 access token 不得写进客户端 live: {text}"
        );
        assert!(
            !text.contains("TOOL-PLAIN-RT"),
            "工具明文 refresh token 不得写进客户端 live: {text}"
        );
        // 非凭据字段仍来自账号记录，且导出不改写源记录。
        assert_eq!(build_account_obj(&account)["nickname"], "双凭据账号");
        assert_eq!(account["access_token"], "TOOL-PLAIN-AT", "导出不得改写账号记录");
    }

    /// API 明文比桌面快照更新：写 live 必须用明文，不能把旧信封写回。
    #[test]
    fn build_auth_obj_uses_plaintext_when_newer_than_snapshot() {
        let snapshot_marker = 1_700_000_000_000_i64;
        let api_marker = snapshot_marker + 60_000;
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "access_token": "NEWER-PLAIN-AT",
            "refresh_token": "NEWER-PLAIN-RT",
            "expiresAt": api_marker + 3_600_000,
            "refreshedAt": api_marker,
            "auth_raw": {"auth": {"lastRefreshTime": api_marker}},
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV-AT"},
                "refresh_token": {"$wbEncrypted": 1, "envelope": "OLD-ENV-RT"},
                "refreshedAt": snapshot_marker,
                "auth_raw": {"auth": {"lastRefreshTime": snapshot_marker}},
            },
        });
        let auth = build_auth_obj(&account);
        assert_eq!(auth["accessToken"], "NEWER-PLAIN-AT");
        assert_eq!(auth["refreshToken"], "NEWER-PLAIN-RT");
        assert_eq!(auth["lastRefreshTime"], api_marker);
        assert_eq!(auth["expiresAt"], api_marker + 3_600_000);
    }

    #[test]
    fn auth_export_unknown_or_invalid_refresh_time_is_not_export_time() {
        for invalid in [
            Value::Null,
            json!(true),
            json!("bad"),
            json!(""),
            json!(-1),
            json!(0),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(now_ms() + 86_400_000),
            json!("1844674407370955161600000"),
            json!({"value":123}),
        ] {
            let account = json!({"createdAt":now_ms(),"refreshedAt":invalid,
                "auth_raw":{"lastRefreshTime":invalid}});
            assert_eq!(build_auth_obj(&account)["lastRefreshTime"], 0);
        }
        assert_eq!(
            build_auth_obj(&json!({"createdAt":now_ms()}))["lastRefreshTime"],
            0
        );
        let account = json!({"refreshedAt":now_ms()+86_400_000,
            "auth_raw":{"lastRefreshTime":1_700_000_000_000_i64}});
        assert_eq!(
            build_auth_obj(&account)["lastRefreshTime"],
            1_700_000_000_000_i64
        );
    }

    #[test]
    fn auth_export_preserves_envelopes_without_fabricating_refresh_time() {
        let access = json!({"$wbEncrypted":1,"envelope":"FAKE-ENCRYPTED-AT"});
        let refresh = json!({"$wbEncrypted":1,"envelope":"FAKE-ENCRYPTED-RT"});
        let account = json!({"access_token":access,"refresh_token":refresh,
            "auth_raw":{"auth":{"lastRefreshTime":"1700000000"}}});
        let auth = build_auth_obj(&account);
        assert_eq!(auth["accessToken"], access);
        assert_eq!(auth["refreshToken"], refresh);
        assert_eq!(auth["lastRefreshTime"], 1_700_000_000_000_i64);
    }

    #[test]
    fn auth_write_does_not_make_expired_credentials_look_just_refreshed() {
        let dir = TempAuthDir::new();
        let current = now_ms();
        let refreshed = current - 6 * 3_600_000;
        let account = json!({"uid":"FAKE-LOCAL-ONLY", "access_token":"FAKE-AT", "refresh_token":"FAKE-RT",
            "refreshedAt":refreshed,"expiresAt":current-60_000});
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let path = dir.auth_path(variant);
            for _ in 0..2 {
                write_account_to_auth_file_at(&account, &path).unwrap();
                let written = read_auth_file_at(&path).unwrap();
                let auth = &written["auth"];
                assert_eq!(auth["lastRefreshTime"], refreshed);
                assert!(
                    current - auth["lastRefreshTime"].as_i64().unwrap() >= 30_000,
                    "Export must not create a new native success-cooldown window"
                );
                assert_eq!(auth["expiresAt"], current - 60_000);
                assert_eq!(auth["expiresIn"], 0);
                assert_eq!(auth["accessToken"], "FAKE-AT");
                assert_eq!(auth["refreshToken"], "FAKE-RT");
            }
        }
    }

    #[test]
    fn backup_file_name_is_distinguishable_per_variant() {
        let ts = "2026-09-15T00-00-00Z";
        assert_eq!(
            WbVariant::Cn.backup_file_name(ts),
            "workbuddy-desktop.2026-09-15T00-00-00Z.info"
        );
        assert_eq!(
            WbVariant::Ai.backup_file_name(ts),
            "workbuddy-desktop-ai.2026-09-15T00-00-00Z.info"
        );
    }

    #[test]
    fn import_from_auth_file_extracts_fields() {
        let root = json!({
            "account": {"uid": "u-1", "nickname": "小明", "email": "a@b.c"},
            "auth": {
                "accessToken": "AT-1",
                "refreshToken": "RT-1",
                "tokenType": "Bearer",
                "domain": "www.codebuddy.cn",
                "expiresAt": "1791912333558",
            },
            "domain": "www.codebuddy.cn",
        });
        // import_from_auth_file 从真实认证文件读取，此处直接测 parse_ts 与字段提取逻辑
        assert_eq!(parse_ts(root["auth"].get("expiresAt")), Some(1791912333558));
        assert_eq!(parse_ts(root["auth"].get("refreshToken")), None);
        assert_eq!(parse_ts(Some(&json!("1786728333"))), Some(1786728333));
    }

    #[test]
    fn import_without_email_does_not_synthesize_one() {
        let account = imported_account_from_root(
            json!({
                "account": {"uid": "u-1", "nickname": "同名用户"},
                "auth": {"accessToken": "test-token"}
            }),
            WbVariant::Cn,
        )
        .expect("auth payload should import");

        assert_eq!(account["uid"], "u-1");
        assert_eq!(account["nickname"], "同名用户");
        assert!(account["email"].is_null());
        assert_eq!(account["variant"], "cn");
    }

    /// 回归：`"accessToken": ""`（含纯空白）的登录态必须判为「没有 token」。
    /// 修复前 `secret_value` 对空串返回 `Some("")`，`imported_account_from_root` 里
    /// `access_token.is_none()` 的检查拦不住，导入会落库一条空凭据账号；
    /// `/api/import-local` 也因此不再返回 400「未读取到本地 WorkBuddy 登录信息」。
    #[test]
    fn blank_access_token_is_not_imported() {
        for blank in ["", "   ", "\t\n"] {
            let imported = imported_account_from_root(
                json!({
                    "account": {"uid": "u-1", "nickname": "小明"},
                    "auth": {"accessToken": blank, "refreshToken": "RT-1"}
                }),
                WbVariant::Cn,
            );
            assert!(imported.is_none(), "空 accessToken（{blank:?}）不得被导入");
        }

        // 加密信封不受影响：仍原样保留，切换写回依赖它。
        let envelope = json!({"$wbEncrypted": 1, "envelope": "enc"});
        let imported = imported_account_from_root(
            json!({
                "account": {"uid": "u-1"},
                "auth": {"accessToken": envelope.clone()}
            }),
            WbVariant::Cn,
        )
        .expect("加密信封 accessToken 必须可导入");
        assert_eq!(imported["access_token"], envelope);
    }

    #[test]
    fn imported_account_records_source_variant() {
        let account = imported_account_from_root(
            json!({
                "account": {"uid": "u-ai"},
                "auth": {"accessToken": "at-ai", "domain": "www.workbuddy.ai"}
            }),
            WbVariant::Ai,
        )
        .expect("auth payload should import");

        assert_eq!(account["variant"], "ai");
        assert_eq!(
            crate::modules::account::variant_of(&account),
            WbVariant::Ai,
            "导入账号自带档位，无需依赖域名兜底"
        );
    }

    /// P0 回归：写后阶段失败时认证文件必须逐字节回到切换前。
    /// 修复前 atomic_write 已把新账号落盘，marker 清理失败只返回 Err，
    /// 用户看到「切换失败」但客户端已是目标账号，重试会造成二次切换。
    #[test]
    fn failed_post_write_step_restores_auth_file_byte_for_byte() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let marker = dir.marker_path(WbVariant::Cn);

        let original = json!({"uid": "original", "access_token": "OLD-AT"});
        write_account_to_auth_file_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(read_auth_file_at(&path).unwrap()["account"]["uid"], "original");

        // 同名非空目录占住退出标记：remove_file 必失败，跨平台且不依赖权限位。
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("keep"), "existing-data").unwrap();

        let target = json!({"uid": "target", "access_token": "NEW-AT"});
        let error = write_account_to_auth_file_at(&target, &path).unwrap_err();

        assert!(error.contains("退出标记"), "{error}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "写后失败必须把认证文件逐字节恢复到切换前，不能停留在目标账号"
        );
    }

    /// 模拟 config::atomic_write 的新持久化语义：rename 已成功、主文件已是新内容，
    /// 随后父目录 fsync 才失败返回 Err（Unix 卷不支持 dir-fsync 时的保守误报）。
    fn write_then_fail_parent_sync(path: &Path, content: &str) -> std::io::Result<()> {
        atomic_write(path, content)?;
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "模拟父目录 fsync 失败（rename 已成功）",
        ))
    }

    /// P0 回归：写盘阶段在 rename 已成功后返回 Err，认证文件也必须被回滚。
    /// 修复前该分支直接 return Err 不回滚，正是「报错但已切」的新触发路径；
    /// Windows 上 sync_parent_dir 为 no-op，故必须靠注入接缝才能稳定复现。
    #[test]
    fn write_failure_after_rename_still_rolls_back_auth_file() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let original = json!({"uid": "original", "access_token": "OLD-AT"});
        write_account_to_auth_file_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let target = json!({"uid": "target", "access_token": "NEW-AT"});
        let error = commit_auth_write_with(
            &target,
            &path,
            write_then_fail_parent_sync,
            |_, _| Ok(()),
        )
        .unwrap_err();

        assert!(error.contains("fsync"), "{error}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "写盘阶段在 rename 成功后返回 Err，认证文件必须逐字节回滚到切换前"
        );
    }

    /// 注入写后校验失败钩子：真实落盘串起「校验不符 → 逐字节回滚」的因果链。
    #[test]
    fn failed_write_verification_rolls_back_auth_file() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let original = json!({"uid": "original", "access_token": "OLD-AT"});
        write_account_to_auth_file_at(&original, &path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let target = json!({"uid": "target", "access_token": "NEW-AT"});
        let error = commit_auth_write_with(&target, &path, atomic_write, |_, _| {
            Err("认证文件写后校验失败，未写入目标账号".to_string())
        })
        .unwrap_err();

        assert!(error.contains("写后校验"), "{error}");
        assert!(error.contains("回滚"), "{error}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "写后校验失败必须把认证文件逐字节回滚到切换前"
        );
    }

    /// 写后校验按值比较：明文与加密信封都要能识别不符。
    #[test]
    fn verify_written_token_rejects_mismatches_for_plain_and_envelope_tokens() {
        for token in [
            json!("plain-token"),
            json!({"$wbEncrypted": 1, "envelope": {"v": 1, "wrapped": "enc"}}),
        ] {
            let written = json!({"auth": {"accessToken": token}});
            let expect = written["auth"]["accessToken"].clone();
            assert!(verify_written_token(&written, &expect).is_ok());

            let mut wrong = written.clone();
            wrong["auth"]["accessToken"] = json!("TAMPERED");
            let error = verify_written_token(&wrong, &expect).unwrap_err();
            assert!(error.contains("写后校验"), "{error}");
        }
    }

    /// 原认证文件本就不存在：写后失败必须恢复成「不存在」，不留目标账号残留。
    #[test]
    fn rollback_when_original_absent_restores_absent_auth_file() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        assert!(!path.exists());

        let target = json!({"uid": "target", "access_token": "NEW-AT"});
        let error = commit_auth_write_with(&target, &path, atomic_write, |_, _| {
            Err("模拟写后失败".to_string())
        })
        .unwrap_err();

        assert!(error.contains("回滚"), "{error}");
        assert!(
            !path.exists(),
            "切换前无认证文件，回滚后也不得残留目标账号文件"
        );
    }

    /// 回滚本身失败必须如实上报，不能让用户误以为已回到原账号。
    #[test]
    fn rollback_failure_is_reported_with_recovery_hint() {
        let dir = TempAuthDir::new();
        // 父目录不存在 → durable_write 无法创建临时文件，回滚必然失败。
        let unreachable = dir.0.join("missing-parent").join("auth.info");
        let message = rollback_auth_file(
            &unreachable,
            &Some(b"original-bytes".to_vec()),
            "模拟写后失败".to_string(),
        );

        assert!(message.contains("回滚认证文件失败"), "{message}");
        assert!(message.contains("备份"), "{message}");
        assert!(!message.contains("已自动回滚"), "{message}");
    }

    /// 无磁盘备份时的回滚失败指引必须准确，不能误导用户去找备份。
    #[test]
    fn rollback_failure_without_original_points_to_manual_removal() {
        let dir = TempAuthDir::new();
        let blocked = dir.0.join("blocked-auth.info");
        // 目录无法被 remove_file 删除 → 回滚必失败（跨平台可靠）。
        std::fs::create_dir(&blocked).unwrap();

        let message = rollback_auth_file(&blocked, &None, "模拟写后失败".to_string());

        assert!(message.contains("回滚认证文件失败"), "{message}");
        assert!(message.contains("手动删除"), "{message}");
        assert!(!message.contains("备份恢复"), "{message}");
    }

    /// 回滚成功与否只认落盘字节，不认写操作返回值（规避 fsync 保守误报）。
    #[test]
    fn rollback_confirmation_uses_on_disk_bytes_not_return_value() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let bytes = b"{\"uid\":\"original\"}".to_vec();
        std::fs::write(&path, &bytes).unwrap();

        assert!(auth_file_matches_snapshot(&path, &Some(bytes.clone())));
        assert!(!auth_file_matches_snapshot(&path, &Some(b"other".to_vec())));
        assert!(!auth_file_matches_snapshot(&path, &None));

        std::fs::remove_file(&path).unwrap();
        assert!(auth_file_matches_snapshot(&path, &None));
        assert!(!auth_file_matches_snapshot(&path, &Some(bytes)));
    }

    /// 三态之一：原文件不存在 → Ok(None)，且不得凭空创建备份目录。
    #[test]
    fn backup_when_auth_missing_returns_none_without_creating_backup_dir() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let backups = dir.0.join("backups");
        assert!(!path.exists());

        assert!(backup_auth_file_at(&path, &backups, WbVariant::Cn)
            .unwrap()
            .is_none());
        assert!(!backups.exists(), "无原文件时不应产生空备份目录");
    }

    /// 三态之二：原文件存在 → Ok(Some(dest))，备份逐字节等于原文件。
    #[test]
    fn backup_copies_existing_auth_byte_for_byte() {
        let raw = b"{\"account\":{\"uid\":\"original\"},\"auth\":{\"accessToken\":\"OLD\"}}".to_vec();
        for variant in [WbVariant::Cn, WbVariant::Ai] {
            let dir = TempAuthDir::new();
            let path = dir.auth_path(variant);
            let backups = dir.0.join("backups");
            std::fs::write(&path, &raw).unwrap();

            let dest = backup_auth_file_at(&path, &backups, variant)
                .unwrap()
                .expect("原文件存在必须产生备份");

            assert_eq!(std::fs::read(&dest).unwrap(), raw);
            assert!(dest.starts_with(&backups));
            assert_eq!(std::fs::read(&path).unwrap(), raw, "备份不得改动原文件");
        }
    }

    /// 三态之三（目录创建失败，等价磁盘满/权限受限）：必须 Err 并中止，不得再吞成 None。
    #[test]
    fn backup_dir_failure_is_reported_instead_of_silently_ignored() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let raw = b"original-auth".to_vec();
        std::fs::write(&path, &raw).unwrap();
        // 用文件占住备份目录的祖先，create_dir_all 必失败。
        let blocker = dir.0.join("blocker");
        std::fs::write(&blocker, "not a directory").unwrap();
        let backups = blocker.join("backups");

        let error = backup_auth_file_at(&path, &backups, WbVariant::Cn).unwrap_err();

        assert!(error.contains("备份"), "{error}");
        assert!(error.contains("未写入目标账号"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), raw);
    }

    /// 三态之三（复制失败）：必须 Err，不得静默忽略后覆盖认证。
    #[test]
    fn backup_copy_failure_is_reported_instead_of_silently_ignored() {
        let dir = TempAuthDir::new();
        let path = dir.auth_path(WbVariant::Cn);
        let backups = dir.0.join("backups");
        // metadata 判定存在，但 fs::copy 无法复制目录，跨平台可靠。
        std::fs::create_dir(&path).unwrap();

        let error = backup_auth_file_at(&path, &backups, WbVariant::Cn).unwrap_err();

        assert!(error.contains("备份认证文件失败"), "{error}");
        assert!(error.contains("未写入目标账号"), "{error}");
    }
}
