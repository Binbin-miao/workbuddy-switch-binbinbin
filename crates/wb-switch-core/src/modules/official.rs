//! 官方桌面端身份构件：版本探测、三段式 UA、API 域名与 OTel trace 头族。
//!
//! 官方 WorkBuddy 5.14.x 桌面端在 OAuth 登录链路（`/auth/state`、`/auth/token`、
//! `/login/account`）和 token 刷新链路（`/auth/token/refresh`）都会带三段式 UA
//! （`WorkBuddy/{本机版本} WorkBuddy/{本机版本} CLI/2.191.1`）与 trace 头族
//! （`traceparent` / `b3` / `X-B3-*` / `X-Trace-ID`）。工具此前用共享客户端的
//! Chrome UA、也没有 trace 头，上游会把会话判成非官方客户端并在首条对话后吊销
//! 整个 token family。
//!
//! 这里只放无状态纯函数与带缓存的版本探测，登录 / 刷新 / 设备令牌共用同一份口径，
//! 避免三处各写一份之后又漂移。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::modules::variant::WbVariant;

/// 探测不到本机安装版本时的桌面端版本兜底值。
pub const FALLBACK_DESKTOP_VERSION: &str = "5.14.2";
/// 官方桌面端内置 CLI 版本号兜底值（UA 第三段，严禁填 npm 独立 CLI 版本）。
pub const DESKTOP_CLI_VERSION: &str = "2.191.1";
/// 桌面与 CLI 版本缓存有效期。
const IDENTITY_CACHE_TTL: Duration = Duration::from_secs(300);

/// 官方 API 域名（`X-Domain` 头用）。
pub fn api_domain(variant: WbVariant) -> &'static str {
    match variant {
        WbVariant::Cn => "www.codebuddy.cn",
        WbVariant::Ai => "www.workbuddy.ai",
    }
}

/// 本档位 Windows 客户端映像主名（不含 `.exe`）。
fn brand_main_name(variant: WbVariant) -> &'static str {
    match variant {
        WbVariant::Cn => "WorkBuddy",
        WbVariant::Ai => "WorkBuddyAI",
    }
}

/// 版本化运行体文件名：`<Brand>-app.exe`（5.13+ 布局）。
pub(crate) fn brand_app_exe_name(variant: WbVariant) -> String {
    format!("{}-app.exe", brand_main_name(variant))
}

/// 版本目录名是否合法：非空、长度 ≤ 32、只允许数字 / `.` / `-`。
fn version_dir_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
}

/// 把版本目录名拆成数值段。非法名（含字母，如 `5.13.2-beta`）或含非数字段
/// （如 `5..1`、`5-1`）→ `None`。
fn version_segments(name: &str) -> Option<Vec<u64>> {
    if !version_dir_name_is_valid(name) {
        return None;
    }
    let mut segments = Vec::new();
    for part in name.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        segments.push(part.parse::<u64>().ok()?);
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments)
}

/// 按数值段比较版本号；缺段按 0 补齐（`5.13` 与 `5.13.0` 视为相等）。
fn compare_version_segments(left: &[u64], right: &[u64]) -> std::cmp::Ordering {
    let len = left.len().max(right.len());
    for index in 0..len {
        match left
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&right.get(index).copied().unwrap_or(0))
        {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// 从目录名列表里选最高合法版本号（如 `5.13.10` > `5.13.2` > `5.9.3`）；非法名忽略。
///
/// 比较按数值段而不是字典序：字典序会把 `5.9.3` 排在 `5.13.2` 前面。
pub(crate) fn pick_highest_version_dir(names: &[String]) -> Option<String> {
    let mut best: Option<(Vec<u64>, &str)> = None;
    for name in names {
        let Some(segments) = version_segments(name) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((best_segments, _)) => {
                compare_version_segments(&segments, best_segments) == std::cmp::Ordering::Greater
            }
        };
        if replace {
            best = Some((segments, name.as_str()));
        }
    }
    best.map(|(_, name)| name.to_string())
}

/// 由已知 exe 路径推导安装根（`versions/` 的父目录）。纯路径运算，不访问磁盘。
///
/// 兼容三种来源：安装根下的启动器 `<root>\<Brand>.exe`、版本化运行体
/// `<root>\versions\<ver>\<Brand>-app.exe`、以及 `<root>\versions\<Brand>.exe`。
pub(crate) fn install_root_for_exe(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent()?;
    let parent_name = parent
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if parent_name.eq_ignore_ascii_case("versions") {
        return parent.parent().map(Path::to_path_buf);
    }
    if let Some(versions) = parent.parent() {
        if versions
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("versions"))
        {
            return versions.parent().map(Path::to_path_buf);
        }
    }
    Some(parent.to_path_buf())
}

/// 在 `<root>/versions/<ver>/<app_exe_name>` 中找最高版本目录名。
///
/// 只认同时满足「目录名合法」与「目录内存在运行体文件」的版本，避免残留空目录
/// 把版本号抬高；`versions/` 不存在时返回 `None`。
fn highest_installed_version(root: &Path, app_exe_name: &str) -> Option<String> {
    let entries = std::fs::read_dir(root.join("versions")).ok()?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if version_dir_name_is_valid(name) && path.join(app_exe_name).is_file() {
            names.push(name.to_string());
        }
    }
    pick_highest_version_dir(&names)
}

/// 最高版本的版本化运行体完整路径（`<root>/versions/<ver>/<Brand>-app.exe`）。
pub(crate) fn highest_versioned_app_exe(root: &Path, variant: WbVariant) -> Option<PathBuf> {
    let app_exe_name = brand_app_exe_name(variant);
    let version = highest_installed_version(root, &app_exe_name)?;
    let exe = root.join("versions").join(version).join(&app_exe_name);
    exe.is_file().then_some(exe)
}

/// CLI 版本字符串白名单：1..=32 位 ASCII 字母数字或 `.` `-` `+`，且至少含一个数字。
pub(crate) fn cli_version_str_is_valid(s: &str) -> bool {
    s.len() >= 1
        && s.len() <= 32
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// 从版本目录 `resources/app.asar.unpacked/cli/package.json` 读取 `version`。
fn read_cli_version_from_dir(version_dir: &Path) -> Option<String> {
    let path = version_dir.join("resources/app.asar.unpacked/cli/package.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let version = value.get("version")?.as_str()?.trim();
    if cli_version_str_is_valid(version) {
        Some(version.to_string())
    } else {
        None
    }
}

/// 读取安装目录内置 CLI 版本；读不到或形状非法回落 [`DESKTOP_CLI_VERSION`]。
/// （纯目录接缝：供已知版本目录的调用方与单测直接注入目录使用。）
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn cli_version_from_dir(version_dir: &Path) -> String {
    read_cli_version_from_dir(version_dir).unwrap_or_else(|| DESKTOP_CLI_VERSION.to_string())
}

/// 本机正在使用的官方桌面端内置 CLI 版本号（300s TTL 缓存）。
pub fn desktop_cli_version(variant: WbVariant) -> String {
    identity_entry(variant).cli
}

fn detect_cli_version(variant: WbVariant) -> String {
    #[cfg(windows)]
    if let Some(exe) = crate::modules::process::windows_workbuddy_exe_path(variant) {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(root) = install_root_for_exe(&exe) {
            if let Some(ver) = highest_installed_version(&root, &brand_app_exe_name(variant)) {
                candidates.push(root.join("versions").join(ver));
            }
        }
        if let Some(parent) = exe.parent() {
            candidates.push(parent.to_path_buf());
        }
        if let Some(found) = candidates
            .iter()
            .find_map(|dir| read_cli_version_from_dir(dir))
        {
            return found;
        }
    }
    let _ = variant;
    DESKTOP_CLI_VERSION.to_string()
}

/// TTL 缓存纯函数：未过期直接返回缓存值，否则调用 `produce` 并刷新槽位。
/// （注入 `Instant` 的 TTL 判定纯接缝，供单测确定性验证 300s 边界。）
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn cached_value<T: Clone>(
    slot: &mut Option<(T, Instant)>,
    now: Instant,
    ttl: Duration,
    produce: impl FnOnce() -> T,
) -> T {
    if let Some((value, at)) = slot.as_ref() {
        if now.saturating_duration_since(*at) < ttl {
            return value.clone();
        }
    }
    let value = produce();
    *slot = Some((value.clone(), now));
    value
}

#[derive(Clone)]
struct IdentityEntry {
    desktop: String,
    cli: String,
    at: Instant,
}

#[derive(Default)]
struct IdentitySlots {
    cn: Option<IdentityEntry>,
    ai: Option<IdentityEntry>,
}

static IDENTITY_CACHE: OnceLock<Mutex<IdentitySlots>> = OnceLock::new();

fn identity_entry(variant: WbVariant) -> IdentityEntry {
    let cache = IDENTITY_CACHE.get_or_init(|| Mutex::new(IdentitySlots::default()));
    let mut slots = cache.lock().unwrap_or_else(|poison| poison.into_inner());
    let slot = match variant {
        WbVariant::Cn => &mut slots.cn,
        WbVariant::Ai => &mut slots.ai,
    };
    let now = Instant::now();
    if let Some(entry) = slot.as_ref() {
        if now.saturating_duration_since(entry.at) < IDENTITY_CACHE_TTL {
            return entry.clone();
        }
    }
    let entry = IdentityEntry {
        desktop: detect_desktop_version(variant),
        cli: detect_cli_version(variant),
        at: now,
    };
    *slot = Some(entry.clone());
    entry
}

/// 本机正在使用的官方桌面端版本号。
///
/// Windows 下从已安装的版本化运行体 `...\versions\<ver>\<Brand>-app.exe` 的
/// `<ver>` 目录名探测（遍历 `versions/*/<Brand>-app.exe` 取最高合法版本号）；
/// 探测不到回落 [`FALLBACK_DESKTOP_VERSION`]。结果按档位缓存 300s，非 Windows 直接回落。
pub fn desktop_version(variant: WbVariant) -> String {
    identity_entry(variant).desktop
}

fn detect_desktop_version(variant: WbVariant) -> String {
    #[cfg(windows)]
    if let Some(version) = installed_desktop_version(variant) {
        return version;
    }
    let _ = variant;
    FALLBACK_DESKTOP_VERSION.to_string()
}

#[cfg(windows)]
fn installed_desktop_version(variant: WbVariant) -> Option<String> {
    let exe = crate::modules::process::windows_workbuddy_exe_path(variant)?;
    let app_exe_name = brand_app_exe_name(variant);
    let root = install_root_for_exe(&exe)?;
    highest_installed_version(&root, &app_exe_name)
}

/// 纯模板三段式 UA。
pub(crate) fn desktop_user_agent_for(variant: WbVariant, version: &str, cli: &str) -> String {
    let product = match variant {
        WbVariant::Cn => "WorkBuddy",
        WbVariant::Ai => "workbuddy-ai",
    };
    format!("{product}/{version} {product}/{version} CLI/{cli}")
}

/// 官方桌面端三段式 UA：Cn=`WorkBuddy/{ver} WorkBuddy/{ver} CLI/{cli}`；
/// Ai=`workbuddy-ai/{ver} workbuddy-ai/{ver} CLI/{cli}`。
///
/// 上游按 UA 判渠道：刷新 / 登录链路拿浏览器 UA 去打会被风控连同 refresh token
/// 一起吊销。
pub fn desktop_user_agent(variant: WbVariant) -> String {
    let entry = identity_entry(variant);
    desktop_user_agent_for(variant, &entry.desktop, &entry.cli)
}

/// 官方 `injectOtelSpanHeaders` 的等价头族。
///
/// - `traceparent: 00-<32hex>-<16hex>-01`
/// - `b3: <32hex>-<16hex>-1`
/// - `X-B3-TraceId` / `X-B3-SpanId` / `X-B3-Sampled: 1` / `X-Trace-ID`
///
/// trace / span 用 `Uuid::new_v4()` 生成（trace 取 128 位全 32 hex，span 取前
/// 8 字节 16 hex，全小写），每次调用都是新的一组。
pub fn trace_headers() -> HashMap<String, String> {
    let trace = format!("{:032x}", uuid::Uuid::new_v4().as_u128());
    let span_id = uuid::Uuid::new_v4();
    let mut span = String::with_capacity(16);
    for byte in span_id.as_bytes().iter().take(8) {
        span.push_str(&format!("{byte:02x}"));
    }
    let mut headers = HashMap::new();
    headers.insert(
        "traceparent".to_string(),
        format!("00-{trace}-{span}-01"),
    );
    headers.insert("b3".to_string(), format!("{trace}-{span}-1"));
    headers.insert("X-B3-TraceId".to_string(), trace.clone());
    headers.insert("X-B3-SpanId".to_string(), span);
    headers.insert("X-B3-Sampled".to_string(), "1".to_string());
    headers.insert("X-Trace-ID".to_string(), trace);
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_lower_hex(value: &str, len: usize) -> bool {
        value.len() == len
            && value
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    }

    #[test]
    fn version_dir_names_validate_and_pick_highest_numerically() {
        assert!(version_dir_name_is_valid("5.13.2"));
        assert!(version_dir_name_is_valid("5.13.2-1"));
        assert!(
            !version_dir_name_is_valid("5.13.2-beta"),
            "目录名只允许数字 / `.` / `-`，含字母即非法"
        );
        assert!(!version_dir_name_is_valid(""));
        assert!(!version_dir_name_is_valid("5.13.2 "));
        assert!(!version_dir_name_is_valid("v5.13.2"));
        assert!(!version_dir_name_is_valid("5_13_2"));
        assert!(!version_dir_name_is_valid(&"1".repeat(33)));
        assert!(version_dir_name_is_valid(&"1".repeat(32)));

        let names: Vec<String> = [
            "5.9.3",
            "5.13.2",
            "5.13.10",
            "5.13.2-beta",
            "not-a-version",
            "",
            "v5.14.0",
            "5..1",
            "6",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        // 数值段比较：5.13.10 > 5.13.2 > 5.9.3；非法名（含非数字段）忽略。
        assert_eq!(pick_highest_version_dir(&names).as_deref(), Some("6"));
        let valid: Vec<String> = ["5.9.3", "5.13.2", "5.13.10"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(
            pick_highest_version_dir(&valid).as_deref(),
            Some("5.13.10")
        );
        assert_eq!(
            pick_highest_version_dir(&["5.9.3".to_string(), "5.13.2".to_string()]).as_deref(),
            Some("5.13.2")
        );
        // 只有非法名 → None。
        assert_eq!(
            pick_highest_version_dir(&["bad".to_string(), "5.x".to_string()]),
            None
        );
        assert_eq!(pick_highest_version_dir(&[]), None);
    }

    #[test]
    fn install_root_for_exe_handles_launcher_and_versioned_runtime() {
        let root = Path::new("wb-root");
        let launcher = root.join("WorkBuddy.exe");
        assert_eq!(install_root_for_exe(&launcher).as_deref(), Some(root));

        let runtime = root.join("versions").join("5.13.2").join("WorkBuddy-app.exe");
        assert_eq!(install_root_for_exe(&runtime).as_deref(), Some(root));

        let under_versions = root.join("versions").join("WorkBuddy.exe");
        assert_eq!(
            install_root_for_exe(&under_versions).as_deref(),
            Some(root)
        );
    }

    #[test]
    fn highest_versioned_app_exe_picks_highest_installed_runtime() {
        let root = std::env::temp_dir().join(format!(
            "wb-official-versions-{}",
            uuid::Uuid::new_v4().simple()
        ));
        for version in ["5.9.3", "5.13.2", "5.13.10"] {
            let dir = root.join("versions").join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("WorkBuddy-app.exe"), b"").unwrap();
        }
        // 空目录（无运行体）不得抬高版本号。
        std::fs::create_dir_all(root.join("versions").join("6.0.0")).unwrap();

        let picked = highest_versioned_app_exe(&root, WbVariant::Cn).unwrap();
        assert_eq!(
            picked,
            root.join("versions")
                .join("5.13.10")
                .join("WorkBuddy-app.exe")
        );
        assert!(
            highest_versioned_app_exe(&root, WbVariant::Ai).is_none(),
            "国际版运行体名不同，不得误命中"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn api_domains_match_variant() {
        assert_eq!(api_domain(WbVariant::Cn), "www.codebuddy.cn");
        assert_eq!(api_domain(WbVariant::Ai), "www.workbuddy.ai");
    }

    #[test]
    fn desktop_user_agent_matches_variant_template() {
        assert_eq!(FALLBACK_DESKTOP_VERSION, "5.14.2");
        assert_eq!(DESKTOP_CLI_VERSION, "2.191.1");

        assert_eq!(
            desktop_user_agent_for(WbVariant::Cn, "5.14.2", "2.191.1"),
            "WorkBuddy/5.14.2 WorkBuddy/5.14.2 CLI/2.191.1"
        );
        assert_eq!(
            desktop_user_agent_for(WbVariant::Ai, "5.14.2", "2.191.1"),
            "workbuddy-ai/5.14.2 workbuddy-ai/5.14.2 CLI/2.191.1"
        );

        let cn_version = desktop_version(WbVariant::Cn);
        let cn_cli = desktop_cli_version(WbVariant::Cn);
        assert_eq!(
            desktop_user_agent(WbVariant::Cn),
            format!("WorkBuddy/{cn_version} WorkBuddy/{cn_version} CLI/{cn_cli}")
        );
        let ai_version = desktop_version(WbVariant::Ai);
        let ai_cli = desktop_cli_version(WbVariant::Ai);
        assert_eq!(
            desktop_user_agent(WbVariant::Ai),
            format!("workbuddy-ai/{ai_version} workbuddy-ai/{ai_version} CLI/{ai_cli}")
        );
        // 探测结果被缓存：再次调用仍是同一值（且非空）。
        assert_eq!(desktop_version(WbVariant::Cn), cn_version);
        assert_eq!(desktop_cli_version(WbVariant::Cn), cn_cli);
        assert!(!cn_version.is_empty());
    }

    #[test]
    fn cli_version_from_dir_reads_valid_package_version_and_falls_back() {
        let root = std::env::temp_dir().join(format!(
            "wb-official-cli-ver-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let pkg = root.join("resources/app.asar.unpacked/cli/package.json");
        std::fs::create_dir_all(pkg.parent().unwrap()).unwrap();
        std::fs::write(&pkg, r#"{"version":"2.19.0"}"#).unwrap();
        assert_eq!(cli_version_from_dir(&root), "2.19.0");

        for bad in ["2.191.1/x", "beta", ""] {
            std::fs::write(
                &pkg,
                serde_json::json!({ "version": bad }).to_string(),
            )
            .unwrap();
            assert_eq!(
                cli_version_from_dir(&root),
                DESKTOP_CLI_VERSION,
                "非法版本 {bad:?} 必须回落兜底常量"
            );
        }
        std::fs::write(&pkg, b"{ not json").unwrap();
        assert_eq!(cli_version_from_dir(&root), DESKTOP_CLI_VERSION);
        std::fs::remove_file(&pkg).unwrap();
        assert_eq!(cli_version_from_dir(&root), DESKTOP_CLI_VERSION);

        assert!(cli_version_str_is_valid("2.192.0"), "白名单只校验字符形状");
        assert!(!cli_version_str_is_valid("2.191.1\n"));
        assert!(!cli_version_str_is_valid(&"1".repeat(33)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cached_value_refreshes_after_300s_ttl() {
        assert_eq!(IDENTITY_CACHE_TTL, Duration::from_secs(300));
        let base = Instant::now();
        let mut slot: Option<(String, Instant)> = None;
        let mut calls = 0usize;
        let first = cached_value(&mut slot, base, IDENTITY_CACHE_TTL, || {
            calls += 1;
            "old".to_string()
        });
        assert_eq!(first, "old");
        let within = cached_value(
            &mut slot,
            base + Duration::from_secs(299),
            IDENTITY_CACHE_TTL,
            || {
                calls += 1;
                "new".to_string()
            },
        );
        assert_eq!(within, "old");
        assert_eq!(calls, 1, "TTL 内不得重新调用 produce");

        let expired = cached_value(
            &mut slot,
            base + Duration::from_secs(301),
            IDENTITY_CACHE_TTL,
            || {
                calls += 1;
                "new".to_string()
            },
        );
        assert_eq!(expired, "new");
        assert_eq!(calls, 2, "超过 300s TTL 必须刷新");
    }

    #[test]
    fn trace_headers_are_w3c_and_b3_shaped() {
        let first = trace_headers();
        for key in [
            "traceparent",
            "b3",
            "X-B3-TraceId",
            "X-B3-SpanId",
            "X-B3-Sampled",
            "X-Trace-ID",
        ] {
            assert!(first.contains_key(key), "缺少 trace 头 {key}");
        }
        let trace = &first["X-B3-TraceId"];
        let span = &first["X-B3-SpanId"];
        assert!(is_lower_hex(trace, 32), "trace id 应为 32 位小写 hex: {trace}");
        assert!(is_lower_hex(span, 16), "span id 应为 16 位小写 hex: {span}");
        assert_eq!(first["traceparent"], format!("00-{trace}-{span}-01"));
        assert_eq!(first["b3"], format!("{trace}-{span}-1"));
        assert_eq!(first["X-Trace-ID"], *trace);
        assert_eq!(first["X-B3-Sampled"], "1");

        let second = trace_headers();
        assert_ne!(first["traceparent"], second["traceparent"], "每次请求应生成新 trace");
    }
}
