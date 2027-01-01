//! Turing 设备令牌（`X-Device-Token`）采集。
//!
//! ## 为什么需要它
//!
//! WorkBuddy 5.13.x 桌面端在官方登录链路（`/auth/state`、`/auth/token`、
//! `/login/account`）和 token 刷新（`/auth/token/refresh`）前都会通过内置的
//! `native/turing-sdk` 取一枚 `v3:` 开头的设备令牌，放进 `X-Device-Token`。
//! 工具此前的登录/刷新请求完全没有这个头，上游在「会话级风控」看来就是非官方
//! 客户端：会话签发或刷新后的首条对话即被吊销整个 token family
//! （`auth.session.revoked` → 401 / `12153 invalid_grant: refresh token revoked`）。
//!
//! ## 实现方式
//!
//! 官方 SDK 是 N-API 原生模块，Rust 不能直接调用。这里复用用户机器上已安装的
//! WorkBuddy 自带 Electron（`ELECTRON_RUN_AS_NODE=1` 时就是 Node），由一段几十行
//! 的辅助脚本加载 `turing-sdk/index.cjs` 并输出 JSON。这样不引入 Node 运行时依赖，
//! 不复制、不修改官方原生文件，只用 `CREATE_NO_WINDOW` 无窗口启动。
//!
//! 令牌只在内存中缓存 4 分钟，不落盘、不写日志正文、不写进账号库。取不到时调用方
//! 以 `X-Device-Token-Error: TURING_UNAVAILABLE` 降级（与官方超时降级一致）。

use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use serde_json::Value;

#[cfg(any(windows, test))]
use crate::modules::official;
#[cfg(any(windows, test))]
use crate::modules::variant::WbVariant;

/// 官方产品配置里的 `config.turingSdk.channelId`（WorkBuddy 国内版）。
#[cfg(windows)]
const DEFAULT_CHANNEL_ID: u64 = 109144;
/// 令牌在本地缓存多久。官方每 5 分钟刷新一次，这里留 1 分钟余量。
const CACHE_TTL: Duration = Duration::from_secs(240);
/// 取令牌子进程的硬超时。
#[cfg(windows)]
const FETCH_TIMEOUT: Duration = Duration::from_secs(12);
/// 失败后的熔断时间，避免每个请求都重新拉起子进程。
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Cache {
    token: Option<String>,
    at: Option<Instant>,
    failed_at: Option<Instant>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    token: None,
    at: None,
    failed_at: None,
});

static FETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 是否被环境变量显式禁用设备令牌（测试/离线排障开关）。
fn disabled_by_env() -> bool {
    std::env::var_os("WB_SWITCH_DISABLE_DEVICE_TOKEN").is_some()
}

/// 取当前可用的设备令牌；不可用时返回 `None`。失败时短路 `FAILURE_BACKOFF`
/// 避免每个请求都拉起子进程；错误只写 stderr，绝不包含令牌正文。
pub async fn current() -> Option<String> {
    current_inner(CACHE_TTL).await
}

/// 指定缓存有效期的令牌读取（本地接口传 120s 降低上游拒收过期票概率）。
pub async fn current_with_ttl(ttl: Duration) -> Option<String> {
    current_inner(ttl).await
}

async fn current_inner(ttl: Duration) -> Option<String> {
    if disabled_by_env() {
        return None;
    }
    if let Some(token) = fresh_cached_with_ttl(ttl) {
        return Some(token);
    }
    let _guard = FETCH_LOCK.lock().await;
    // 等锁期间别的请求可能已经刷新好了。
    if let Some(token) = fresh_cached_with_ttl(ttl) {
        return Some(token);
    }
    if in_failure_backoff() {
        return None;
    }
    match fetch().await {
        Ok(token) => {
            let mut cache = CACHE.lock().unwrap();
            cache.token = Some(token.clone());
            cache.at = Some(Instant::now());
            cache.failed_at = None;
            Some(token)
        }
        Err(error) => {
            let mut cache = CACHE.lock().unwrap();
            cache.failed_at = Some(Instant::now());
            cache.token = None;
            cache.at = None;
            drop(cache);
            eprintln!("[设备令牌] 获取失败，本请求降级为不带 X-Device-Token: {error}");
            None
        }
    }
}

#[cfg(test)]
fn fresh_cached() -> Option<String> {
    fresh_cached_with_ttl(CACHE_TTL)
}

fn fresh_cached_with_ttl(ttl: Duration) -> Option<String> {
    let cache = CACHE.lock().unwrap();
    let now = Instant::now();
    if is_token_fresh(cache.token.as_ref(), cache.at, ttl, now) {
        cache.token.clone()
    } else {
        None
    }
}

fn is_token_fresh(token: Option<&String>, at: Option<Instant>, ttl: Duration, now: Instant) -> bool {
    match (token, at) {
        (Some(_), Some(at)) => now.duration_since(at) < ttl,
        _ => false,
    }
}

fn in_failure_backoff() -> bool {
    let cache = CACHE.lock().unwrap();
    cache
        .failed_at
        .map(|at| at.elapsed() < FAILURE_BACKOFF)
        .unwrap_or(false)
}

/// 拉起 WorkBuddy 自带 Electron（Node 模式）加载 Turing SDK 取令牌。
#[cfg(windows)]
async fn fetch() -> Result<String, String> {
    let exe = workbuddy_node_exe()
        .ok_or_else(|| "未找到已安装的 WorkBuddy（无法加载 Turing SDK）".to_string())?;
    let module_dir = turing_sdk_dir(&exe)
        .ok_or_else(|| format!("{} 缺少 native/turing-sdk", exe.display()))?;
    let script = ensure_helper_script()?;
    let channel = turing_channel_id();
    let version = official::desktop_version(WbVariant::Cn);

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg(&script)
        .arg(&module_dir)
        .arg(channel.to_string())
        .arg("WorkBuddy")
        .arg(&version)
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env("ELECTRON_NO_ATTACH_CONSOLE", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // CREATE_NO_WINDOW：绝不弹控制台窗口。
    cmd.creation_flags(0x0800_0000);

    let output = tokio::time::timeout(FETCH_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("Turing SDK 辅助进程超时（{}s）", FETCH_TIMEOUT.as_secs()))?
        .map_err(|error| format!("拉起 Turing SDK 辅助进程失败: {error}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .ok_or_else(|| {
            let tail = stderr
                .chars()
                .rev()
                .take(300)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            format!(
                "辅助进程没有输出令牌（exit={:?}）: {tail}",
                output.status.code()
            )
        })?;
    let parsed: Value = serde_json::from_str(line.trim())
        .map_err(|error| format!("辅助进程输出不是合法 JSON: {error}"))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(format!("Turing SDK 返回错误: {reason}"));
    }
    let token = parsed
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Turing SDK 返回空令牌".to_string())?;
    if !token.starts_with("v3:") {
        // 只报前缀形态与长度，绝不把令牌正文写进错误。
        return Err(format!(
            "Turing SDK 返回的令牌前缀异常（应为 v3:，长度 {}）",
            token.len()
        ));
    }
    Ok(token.to_string())
}

/// 非 Windows 平台没有 WorkBuddy 自带的 Turing 原生模块：调用方降级为
/// `X-Device-Token-Error: TURING_UNAVAILABLE`。
#[cfg(not(windows))]
async fn fetch() -> Result<String, String> {
    Err("仅 Windows 桌面端提供 Turing SDK".to_string())
}

/// 解析指定档位可用于 `ELECTRON_RUN_AS_NODE` 的 WorkBuddy 运行体（`<Brand>-app.exe`）。
///
/// 先取本机该档位 WorkBuddy 路径：若本身就是存在的 `<Brand>-app.exe` 直接使用；否则在
/// 其安装根的 `versions/*/<Brand>-app.exe` 中取最高版本；再退 `<安装根>/<Brand>-app.exe`。
/// 该档位未安装时返回 `None`（不 panic）。
///
/// `pub(crate)`：`at_rest` 模块要复用同一份 exe 定位来取 at-rest 密钥，不要各写一份。
#[cfg(windows)]
pub(crate) fn workbuddy_node_exe_for(variant: WbVariant) -> Option<PathBuf> {
    let exe = crate::modules::process::windows_workbuddy_exe_path(variant)?;
    let file_name = exe.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_workbuddy_app_exe_name(file_name, variant) && exe.is_file() {
        return Some(exe);
    }
    let root = official::install_root_for_exe(&exe)?;
    if let Some(versioned) = official::highest_versioned_app_exe(&root, variant) {
        return Some(versioned);
    }
    let adjacent = root.join(official::brand_app_exe_name(variant));
    adjacent.is_file().then_some(adjacent)
}

/// 国内版运行体（保留旧签名/行为，等价于 [`workbuddy_node_exe_for`]`(WbVariant::Cn)`）。
#[cfg(windows)]
pub(crate) fn workbuddy_node_exe() -> Option<PathBuf> {
    workbuddy_node_exe_for(WbVariant::Cn)
}

#[cfg(any(windows, test))]
fn is_workbuddy_app_exe_name(name: &str, variant: WbVariant) -> bool {
    name.eq_ignore_ascii_case(&official::brand_app_exe_name(variant))
}

/// `<exe 父目录>/resources/app.asar.unpacked/native/turing-sdk`（要求 `index.cjs` 存在）。
#[cfg(windows)]
fn turing_sdk_dir(exe: &Path) -> Option<PathBuf> {
    let dir = exe
        .parent()?
        .join("resources")
        .join("app.asar.unpacked")
        .join("native")
        .join("turing-sdk");
    dir.join("index.cjs").is_file().then_some(dir)
}

/// `WB_SWITCH_TURING_CHANNEL_ID` 可覆盖官方默认 channel；非法值回落默认。
#[cfg(windows)]
fn turing_channel_id() -> u64 {
    std::env::var("WB_SWITCH_TURING_CHANNEL_ID")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CHANNEL_ID)
}

#[cfg(windows)]
fn helper_script_path() -> PathBuf {
    crate::modules::config::store_dir().join("turing_device_token.cjs")
}

/// 辅助脚本内容。参数：`<moduleDir> <channelId> <productName> <productVersion>`。
///
/// 只读加载官方 SDK、输出一枚令牌 JSON 后退出，不发网络请求、不写磁盘。
#[cfg(any(windows, test))]
const HELPER_SCRIPT: &str = r#"'use strict';
// 由 wb-switch 写入的只读辅助脚本：加载 WorkBuddy 自带的 Turing N-API 模块，
// 输出一枚 X-Device-Token。不要在这里做任何网络请求或磁盘写入。
const path = require('node:path');
const [, , moduleDir, channelId, productName, productVersion] = process.argv;

function finish(payload) {
  try { process.stdout.write(JSON.stringify(payload)); } catch {}
  process.exit(0);
}

(async () => {
  try {
    const binding = require(path.join(moduleDir, 'index.cjs'));
    if (!binding.isSupported || !binding.isSupported()) {
      finish({ ok: false, error: binding.getLoadError ? binding.getLoadError() : 'unsupported' });
      return;
    }
    binding.configure(Number(channelId), productName, productVersion);
    const token = await binding.fetchDeviceToken({
      usingCachedMessage: true,
      includesOutdatedMessage: false,
      includesDeviceInfo: true,
      timeoutMs: 10000,
    });
    if (typeof token !== 'string' || token.trim() === '') {
      finish({ ok: false, error: 'empty token' });
      return;
    }
    finish({ ok: true, token: token.trim() });
  } catch (error) {
    finish({ ok: false, error: String((error && (error.message || error)) || error) });
  }
})();
"#;

/// 写入 / 校验辅助脚本；内容不符（旧版本或被改动）时重写。
#[cfg(windows)]
fn ensure_helper_script() -> Result<PathBuf, String> {
    let path = helper_script_path();
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == HELPER_SCRIPT {
            return Ok(path);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建辅助脚本目录失败: {error}"))?;
    }
    std::fs::write(&path, HELPER_SCRIPT).map_err(|error| format!("写入辅助脚本失败: {error}"))?;
    Ok(path)
}

/// 版本化运行体的完整候选路径（纯函数，便于单测夹具核对布局）。
#[cfg(test)]
fn versioned_node_exe_path(root: &Path, version_dir: &str) -> PathBuf {
    root.join("versions")
        .join(version_dir)
        .join(official::brand_app_exe_name(WbVariant::Cn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_script_loads_sdk_and_configures_then_fetches_token() {
        assert!(HELPER_SCRIPT.contains("index.cjs"));
        assert!(HELPER_SCRIPT.contains("fetchDeviceToken"));
        assert!(HELPER_SCRIPT.contains("configure"));
        assert!(HELPER_SCRIPT.contains("isSupported"));
        assert!(HELPER_SCRIPT.contains("usingCachedMessage: true"));
        assert!(HELPER_SCRIPT.contains("includesOutdatedMessage: false"));
        assert!(HELPER_SCRIPT.contains("includesDeviceInfo: true"));
        assert!(HELPER_SCRIPT.contains("timeoutMs: 10000"));
    }

    #[test]
    fn cache_starts_empty() {
        assert!(fresh_cached().is_none());
        assert!(!in_failure_backoff());
    }

    struct EnvGuard(&'static str);

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    #[tokio::test]
    async fn disabled_by_env_short_circuits_current() {
        std::env::set_var("WB_SWITCH_DISABLE_DEVICE_TOKEN", "1");
        let _guard = EnvGuard("WB_SWITCH_DISABLE_DEVICE_TOKEN");
        assert!(disabled_by_env());
        assert!(
            current().await.is_none(),
            "禁用开关存在时必须直接返回 None，不拉起子进程"
        );
    }

    #[test]
    fn node_exe_candidates_follow_versions_layout() {
        let root = Path::new("wb-install-root");
        let launcher = root.join("WorkBuddy.exe");
        assert_eq!(
            official::install_root_for_exe(&launcher).as_deref(),
            Some(root),
            "启动器路径应归一安装根"
        );
        let runtime = root
            .join("versions")
            .join("5.13.2")
            .join(official::brand_app_exe_name(WbVariant::Cn));
        assert_eq!(
            official::install_root_for_exe(&runtime).as_deref(),
            Some(root),
            "版本化运行体路径应归一安装根"
        );
        assert_eq!(
            versioned_node_exe_path(root, "5.13.10"),
            root.join("versions")
                .join("5.13.10")
                .join("WorkBuddy-app.exe")
        );
        // 运行体文件名按档位区分：Cn=WorkBuddy-app.exe，Ai=WorkBuddyAI-app.exe。
        assert!(is_workbuddy_app_exe_name("workbuddy-app.exe", WbVariant::Cn));
        assert!(!is_workbuddy_app_exe_name("WorkBuddy.exe", WbVariant::Cn));
        assert!(!is_workbuddy_app_exe_name(
            "WorkBuddyAI-app.exe",
            WbVariant::Cn
        ));
        assert!(is_workbuddy_app_exe_name(
            "workbuddyai-app.exe",
            WbVariant::Ai
        ));
        assert!(!is_workbuddy_app_exe_name(
            "WorkBuddy-app.exe",
            WbVariant::Ai
        ));
        assert_eq!(official::brand_app_exe_name(WbVariant::Cn), "WorkBuddy-app.exe");
        assert_eq!(
            official::brand_app_exe_name(WbVariant::Ai),
            "WorkBuddyAI-app.exe"
        );
    }

    #[test]
    fn version_selection_prefers_numeric_highest_version() {
        let names: Vec<String> = ["5.9.3", "5.13.2", "5.13.10", "oops"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(
            official::pick_highest_version_dir(&names).as_deref(),
            Some("5.13.10")
        );
    }

    /// 真机冒烟：需要本机安装 WorkBuddy 5.13.x。默认忽略，验收时手动跑：
    /// `cargo test -p wb-switch-core --lib device_token::tests::fetch_device_token_from_installed_workbuddy --offline -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn fetch_device_token_from_installed_workbuddy() {
        let token = fetch().await.expect("本机应能取到 Turing 设备令牌");
        assert!(
            token.starts_with("v3:"),
            "令牌前缀异常（应为 v3:），长度 {}",
            token.len()
        );
        assert!(token.len() > 100, "令牌长度异常: {}", token.len());
        eprintln!("[设备令牌] smoke ok, length={}", token.len());
    }

    #[test]
    fn device_token_custom_ttl_respects_age() {
        let now = Instant::now();
        let token = "v3:x".to_string();
        let at = Some(now - Duration::from_secs(100));
        assert!(is_token_fresh(Some(&token), at, Duration::from_secs(120), now));
        assert!(!is_token_fresh(Some(&token), at, Duration::from_secs(90), now));
        assert!(!is_token_fresh(None, at, Duration::from_secs(120), now));
        assert!(!is_token_fresh(Some(&token), None, Duration::from_secs(120), now));
    }
}
