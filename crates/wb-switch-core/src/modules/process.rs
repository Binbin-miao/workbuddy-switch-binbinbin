//! 进程控制：检测、关闭、启动 WorkBuddy。
//!
//! 对照 server.py `is_workbuddy_running` / `_wait_process_gone` /
//! `close_workbuddy` / `launch_workbuddy`。

// Windows 映像名/路径辅助在非 Windows 上只供单测使用。
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

// macOS 的 app 路径解析收敛在本模块内（`macos_workbuddy_app_path_*`），不再回引 auth_file。
#[cfg(not(target_os = "macos"))]
use crate::modules::auth_file;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::modules::config;
use crate::modules::variant::WbVariant;

/// 创建子进程命令。Windows 上加 CREATE_NO_WINDOW，避免每次执行 tasklist/powershell
/// 等控制台命令时闪出 cmd 黑窗口（GUI 应用卡顿/跳动的主因）。
pub(crate) fn cmd_builder(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// 运行命令并等待退出，超时则 kill 并返回 None（对应 Python `subprocess.run(timeout=...)`）。
///
/// 注意：stdout/stderr 必须与等待并发读取——先等退出再读会在输出超过
/// 64KB 管道缓冲时死锁（`ps -axo` 全量输出在进程多的机器上很容易超过），
/// 子进程写满阻塞永不退出，最终被超时 kill 并返回 None。
pub(crate) fn run_cmd_timeout(program: &str, args: &[&str], timeout_secs: u64) -> Option<Output> {
    let mut child = cmd_builder(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;

    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut status = None;
    while status.is_none() {
        match child.try_wait() {
            Ok(Some(s)) => status = Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // 管道随进程退出关闭，读线程随即结束。
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    Some(Output {
        status: status.unwrap(),
        stdout: out,
        stderr: err,
    })
}

fn image_stem(name: &str) -> &str {
    let name = name.trim();
    if name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe") {
        name[..name.len() - 4].trim()
    } else {
        name
    }
}

/// Windows 路径可能含 `\`；在非 Windows 上 `Path::file_name` 不会按 `\` 切分。
fn image_name_from_path_str(s: &str) -> &str {
    s.rsplit(['\\', '/']).next().unwrap_or(s).trim()
}

/// 本工具自身的映像名（忽略 .exe、大小写）。
pub(crate) fn is_self_image_name(name: &str) -> bool {
    let stem = image_stem(image_name_from_path_str(name));
    stem.eq_ignore_ascii_case("workbuddy-switch") || stem.eq_ignore_ascii_case("wb-switch")
}

/// 精确匹配本档位的 WorkBuddy 映像，禁止子串命中更新服务、其它档位或 workbuddy-switch。
fn is_workbuddy_image_name(name: &str, variant: WbVariant) -> bool {
    let stem = image_stem(image_name_from_path_str(name));
    windows_process_image_names(variant)
        .iter()
        .any(|candidate| stem.eq_ignore_ascii_case(candidate))
}

/// 本档位的 Windows 可执行文件名（安装目录/App Paths 探测只用主名）。
fn windows_exe_names(variant: WbVariant) -> Vec<String> {
    variant
        .windows_image_names()
        .iter()
        .map(|name| format!("{name}.exe"))
        .collect()
}

/// 进程识别用映像名：主名 + 5.13+ 版本化运行名 `<Brand>-app`（不含 `.exe`）。
///
/// 版本化安装的运行进程是 `versions\<ver>\<Brand>-app.exe`，仍是同一档位客户端；
/// 仅用于进程识别与运行路径归一，不用于安装目录/App Paths 探测（那里仍只认主名）。
fn windows_process_image_names(variant: WbVariant) -> Vec<String> {
    variant
        .windows_image_names()
        .iter()
        .flat_map(|name| [(*name).to_string(), format!("{name}-app")])
        .collect()
}

/// 进程识别用 exe 名（tasklist 过滤与 PowerShell `Get-Process -Name` 用）。
fn windows_process_exe_names(variant: WbVariant) -> Vec<String> {
    windows_process_image_names(variant)
        .into_iter()
        .map(|name| format!("{name}.exe"))
        .collect()
}

/// 版本化运行 exe → 稳定启动器候选（纯函数，不访问文件系统）。
///
/// 5.13+ 布局为 `<installRoot>\versions\<ver>\<Brand>-app.exe`；启动必须交给稳定启动器
/// `<installRoot>\<Brand>.exe`，否则已运行实例的 second-instance 机制会吞掉新启动请求。
/// 非该形态（或文件名不属本档位）返回 `None`。
fn versioned_app_launcher_candidate(path: &Path, variant: WbVariant) -> Option<PathBuf> {
    let raw = path.to_string_lossy();
    let stem = image_stem(image_name_from_path_str(&raw));
    let main = variant.windows_image_names()[0];
    if !stem.eq_ignore_ascii_case(&format!("{main}-app")) {
        return None;
    }
    let version_dir = path.parent()?;
    let versions_dir = version_dir.parent()?;
    if !image_name_from_path_str(&versions_dir.to_string_lossy()).eq_ignore_ascii_case("versions") {
        return None;
    }
    let install_root = versions_dir.parent()?;
    if install_root.as_os_str().is_empty() {
        return None;
    }
    Some(install_root.join(format!("{main}.exe")))
}

/// 运行/缓存路径归一：版本化 `-app.exe` 且稳定启动器存在时改用启动器，
/// 否则保留原路径（启动器缺失的异常安装仍可用版本化 exe 启动）。
fn normalize_running_workbuddy_exe(path: PathBuf, variant: WbVariant) -> PathBuf {
    match versioned_app_launcher_candidate(&path, variant) {
        Some(launcher) if launcher.is_file() => launcher,
        _ => path,
    }
}

pub(crate) fn is_crashpad_helper_name(name: &str) -> bool {
    image_name_from_path_str(name)
        .to_ascii_lowercase()
        .contains("crashpad_handler")
}

/// 解析卸载项 DisplayIcon：去掉引号和可选的 `,0` 图标索引。
pub(crate) fn parse_windows_display_icon(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let path = if let Some(rest) = s.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            rest[..end].trim()
        } else {
            rest.trim().trim_matches('"').trim()
        }
    } else {
        s.trim_matches('"').trim()
    };
    let path = if let Some((p, idx)) = path.rsplit_once(',') {
        if idx.trim().parse::<i32>().is_ok() {
            p.trim().trim_matches('"').trim()
        } else {
            path
        }
    } else {
        path
    };
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

fn windows_path(parts: &[&str]) -> PathBuf {
    PathBuf::from(parts.join("\\"))
}

/// 环境变量默认目录 + 盘符扫描候选（不访问文件系统，便于非 Windows 单测）。
fn windows_fallback_exe_candidates(
    local_appdata: Option<&str>,
    program_files: Option<&str>,
    program_files_x86: Option<&str>,
    username: Option<&str>,
    drives: &[char],
    variant: WbVariant,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.iter().any(|e| e == &p) {
            out.push(p);
        }
    };
    let mut push_win_dir = |parts: &[&str]| {
        for exe in windows_exe_names(variant) {
            let mut wb = parts.to_vec();
            wb.push(&exe);
            push(windows_path(&wb));
        }
    };

    if let Some(local) = local_appdata.map(str::trim).filter(|s| !s.is_empty()) {
        for dir in variant.windows_image_names() {
            push_win_dir(&[local, "Programs", dir]);
        }
    }
    if let Some(pf) = program_files.map(str::trim).filter(|s| !s.is_empty()) {
        for dir in variant.windows_image_names() {
            push_win_dir(&[pf, dir]);
        }
    }
    if let Some(pf86) = program_files_x86.map(str::trim).filter(|s| !s.is_empty()) {
        for dir in variant.windows_image_names() {
            push_win_dir(&[pf86, dir]);
        }
    }

    let user = username.map(str::trim).filter(|s| !s.is_empty());
    for drive in drives {
        let letter = drive.to_ascii_uppercase();
        if !letter.is_ascii_alphabetic() {
            continue;
        }
        let root = format!("{letter}:");
        if let Some(user) = user {
            for dir in variant.windows_image_names() {
                push_win_dir(&[&root, "Users", user, "AppData", "Local", "Programs", dir]);
            }
        }
        for dir in variant.windows_image_names() {
            push_win_dir(&[&root, "Program Files", dir]);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsProcessRow {
    pub(crate) pid: u32,
    pub(crate) name: String,
    pub(crate) exe_path: Option<PathBuf>,
}

fn parse_simple_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in line.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

pub(crate) fn parse_tasklist_csv(stdout: &str) -> Vec<WindowsProcessRow> {
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with("INFO:") {
                return None;
            }
            let cols = parse_simple_csv_line(line);
            let name = cols.first()?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let pid = cols.get(1)?.trim().parse::<u32>().ok()?;
            Some(WindowsProcessRow {
                pid,
                name,
                exe_path: None,
            })
        })
        .collect()
}

pub(crate) fn parse_windows_process_rows(stdout: &str) -> Vec<WindowsProcessRow> {
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let mut parts = line.splitn(3, '|');
            let pid = parts.next()?.trim().parse::<u32>().ok()?;
            let name = parts.next().unwrap_or("").trim().to_string();
            let path_s = parts.next().unwrap_or("").trim();
            let exe_path = if path_s.is_empty() {
                None
            } else {
                Some(PathBuf::from(path_s))
            };
            Some(WindowsProcessRow {
                pid,
                name,
                exe_path,
            })
        })
        .collect()
}

fn keep_windows_workbuddy_row(row: &WindowsProcessRow, variant: WbVariant) -> bool {
    let path_s = row
        .exe_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let file_name = image_name_from_path_str(&path_s);
    if is_self_image_name(&row.name) || is_self_image_name(file_name) {
        return false;
    }
    if is_crashpad_helper_name(&row.name) || is_crashpad_helper_name(file_name) {
        return false;
    }
    is_workbuddy_image_name(&row.name, variant) || is_workbuddy_image_name(file_name, variant)
}

fn filter_windows_workbuddy_rows(
    rows: &[WindowsProcessRow],
    variant: WbVariant,
) -> Vec<WindowsProcessRow> {
    let mut out = Vec::new();
    for row in rows {
        if !keep_windows_workbuddy_row(row, variant) {
            continue;
        }
        if out.iter().any(|r: &WindowsProcessRow| r.pid == row.pid) {
            continue;
        }
        out.push(row.clone());
    }
    out
}

fn parse_windows_registry_path_lines(stdout: &str, variant: WbVariant) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some(parsed) = parse_windows_display_icon(line) else {
            continue;
        };
        let name = image_name_from_path_str(&parsed);
        if is_self_image_name(name) {
            continue;
        }
        if !name.is_empty() && !is_workbuddy_image_name(name, variant) {
            continue;
        }
        let pb = PathBuf::from(parsed);
        if !out.iter().any(|e| e == &pb) {
            out.push(pb);
        }
    }
    out
}

/// 路径最后一段必须是本档位的 WorkBuddy 映像名（忽略 .exe）。
fn is_workbuddy_exe_file_name(path: &Path, variant: WbVariant) -> bool {
    let owned = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| image_name_from_path_str(&path.to_string_lossy()).to_string());
    is_workbuddy_image_name(&owned, variant)
}

#[cfg(target_os = "windows")]
fn is_existing_workbuddy_exe(path: &Path, variant: WbVariant) -> bool {
    path.is_file() && is_workbuddy_exe_file_name(path, variant)
}

/// 已存在的 WorkBuddy exe：版本化 `-app.exe` 先归一为稳定启动器（存在时）。
#[cfg(target_os = "windows")]
fn existing_workbuddy_exe(path: PathBuf, variant: WbVariant) -> Option<PathBuf> {
    let path = normalize_running_workbuddy_exe(path, variant);
    is_existing_workbuddy_exe(&path, variant).then_some(path)
}

/// 记住已存在的 exe；缓存已是同一路径则不重复写。
#[cfg(target_os = "windows")]
fn persist_workbuddy_exe(path: &Path, variant: WbVariant) {
    if !is_existing_workbuddy_exe(path, variant) {
        return;
    }
    if config::load_workbuddy_exe_cache(variant).as_deref() == Some(path) {
        return;
    }
    let _ = config::save_workbuddy_exe_cache(variant, path);
}

/// Windows：执行 PowerShell 并取 stdout。
#[cfg(target_os = "windows")]
pub(crate) fn ps_output(script: &str, timeout_secs: u64) -> Option<String> {
    let out = run_cmd_timeout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
        timeout_secs,
    )?;
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_tasklist_image_rows(image: &str) -> Vec<WindowsProcessRow> {
    let filter = format!("IMAGENAME eq {image}");
    let Some(out) = run_cmd_timeout("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"], 5) else {
        return Vec::new();
    };
    parse_tasklist_csv(&String::from_utf8_lossy(&out.stdout))
}

/// 精确映像名收集本档位 WorkBuddy PID，排除本工具、自身 PID 与 crashpad。
#[cfg(target_os = "windows")]
fn windows_workbuddy_process_rows(variant: WbVariant) -> Vec<WindowsProcessRow> {
    let self_pid = std::process::id();
    let mut rows = Vec::new();
    for exe in windows_process_exe_names(variant) {
        rows.extend(windows_tasklist_image_rows(&exe));
    }
    filter_windows_workbuddy_rows(&rows, variant)
        .into_iter()
        .filter(|r| r.pid != self_pid)
        .collect()
}

/// 等待一轮的观测结果：`alive` 是确认还活着的 PID，`unobservable` 是**查不清**的 PID。
///
/// 两者必须分开：`unobservable` 既不是「还在」也不是「已退出」，混进任一侧都会
/// 把「查询失败」伪装成「进程顽固」或「进程已关闭」。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WaitOutcome {
    pub alive: Vec<u32>,
    pub unobservable: Vec<u32>,
}

/// 等待期间的轮询间隔。
const PID_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 从一次全表快照里挑出「在快照内 **且** 满足 `accept`」的 PID。
///
/// 纯函数：PID 会被系统复用，只比 PID 会把别人的进程当成 WorkBuddy；只比映像名
/// 又会把本次新起的目标进程算进来。两个条件同时成立才判存活。
fn alive_snapshot_pids(
    rows: &[WindowsProcessRow],
    snapshot: &HashSet<u32>,
    accept: impl Fn(&WindowsProcessRow) -> bool,
) -> Vec<u32> {
    let mut alive: Vec<u32> = rows
        .iter()
        .filter(|row| snapshot.contains(&row.pid) && accept(row))
        .map(|row| row.pid)
        .collect();
    alive.sort_unstable();
    alive.dedup();
    alive
}

/// 一次全表枚举（`tasklist /FO CSV /NH`，不带 IMAGENAME 过滤）。
///
/// 查询失败（spawn 失败 / 5s 超时 / 非 0 退出码）必须返回 `Err`，不许折叠成「还活着」。
#[cfg(target_os = "windows")]
fn tasklist_snapshot() -> Result<Vec<WindowsProcessRow>, String> {
    let out = run_cmd_timeout("tasklist", &["/FO", "CSV", "/NH"], 5)
        .ok_or_else(|| "tasklist 查询超时或无法启动".to_string())?;
    if !out.status.success() {
        return Err(format!("tasklist 退出码 {:?}", out.status.code()));
    }
    Ok(parse_tasklist_csv(&String::from_utf8_lossy(&out.stdout)))
}

/// 轮询直到 `pids` 全部消失，或超时，或查询连续两次失败。
///
/// - `pids` 为空 → 立即返回，**一次查询都不发**（客户端本来没运行）。
/// - 每轮只调用一次 `observe()`（一次全表查询），失败重试 1 次；两次都失败 →
///   计入 `unobservable` 并立即返回，绝不当成存活，也不判「顽固」。
pub(crate) fn wait_pids_gone(
    pids: &[u32],
    timeout: Duration,
    observe: &dyn Fn() -> Result<Vec<u32>, String>,
) -> WaitOutcome {
    if pids.is_empty() {
        return WaitOutcome::default();
    }
    let deadline = Instant::now() + timeout;
    loop {
        let Ok(observed) = observe().or_else(|_| observe()) else {
            return WaitOutcome {
                alive: Vec::new(),
                unobservable: pids.to_vec(),
            };
        };
        let alive: Vec<u32> = observed
            .into_iter()
            .filter(|pid| pids.contains(pid))
            .collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return WaitOutcome {
                alive,
                unobservable: Vec::new(),
            };
        }
        std::thread::sleep(PID_POLL_INTERVAL);
    }
}

/// WorkBuddy 关闭路径专用：PID ∈ 快照 **且** 映像名命中本档位才算还活着。
#[cfg(target_os = "windows")]
pub(crate) fn wait_workbuddy_pids_gone(
    pids: &[u32],
    variant: WbVariant,
    timeout: Duration,
) -> WaitOutcome {
    let snapshot: HashSet<u32> = pids.iter().copied().collect();
    wait_pids_gone(pids, timeout, &|| {
        let rows = tasklist_snapshot()?;
        Ok(alive_snapshot_pids(&rows, &snapshot, |row| {
            is_workbuddy_image_name(&row.name, variant)
        }))
    })
}

/// 其它模块（CodeBuddy CLI/IDE 关自己的进程）沿用的旧契约：只按 PID 判存活。
///
/// 签名与返回值形态保持不变，只把「每个 PID 各查一次`tasklist`」换成每轮一次全表查询；
/// 查询连续两次失败仍按「还在运行」上报，由调用方原有的超时/报错逻辑兜住。
#[cfg(target_os = "windows")]
pub(crate) fn wait_windows_pids_gone(pids: &[u32], timeout: Duration) -> Vec<u32> {
    let snapshot: HashSet<u32> = pids.iter().copied().collect();
    let outcome = wait_pids_gone(pids, timeout, &|| {
        let rows = tasklist_snapshot()?;
        Ok(alive_snapshot_pids(&rows, &snapshot, |_| true))
    });
    if outcome.unobservable.is_empty() {
        outcome.alive
    } else {
        pids.to_vec()
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn existing_windows_drives() -> Vec<char> {
    ('A'..='Z')
        .filter(|c| Path::new(&format!(r"{c}:\")).exists())
        .collect()
}

#[cfg(target_os = "windows")]
fn windows_running_workbuddy_exe(variant: WbVariant) -> Option<PathBuf> {
    let names = windows_process_image_names(variant).join(",");
    let script = format!(
        "Get-Process -Name {names} -ErrorAction SilentlyContinue | \
         ForEach-Object {{ $p = ''; try {{ $p = $_.Path }} catch {{}}; '{{0}}|{{1}}|{{2}}' -f $_.Id, $_.ProcessName, $p }}"
    );
    let stdout = ps_output(&script, 5)?;
    for row in filter_windows_workbuddy_rows(&parse_windows_process_rows(&stdout), variant) {
        if let Some(p) = row.exe_path {
            if let Some(exe) = existing_workbuddy_exe(p, variant) {
                return Some(exe);
            }
        }
    }
    None
}

/// 注册表探测脚本模板：`__APP_EXE_NAMES__` 替换为 `'X.exe','Y.exe'`，
/// `__DISPLAY_MATCH__` 替换为本档位映像名正则（Uninstall 项过滤）。
const WINDOWS_REGISTRY_PROBE_TEMPLATE: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$out = @()
$appNames = @(__APP_EXE_NAMES__)
$appHives = @(
  'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths',
  'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths',
  'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths'
)
foreach ($hive in $appHives) {
  foreach ($n in $appNames) {
    $key = Join-Path $hive $n
    $props = Get-ItemProperty -LiteralPath $key
    if ($props) {
      $def = $props.'(default)'
      if ($def) { $out += [string]$def }
      if ($props.Path) { $out += [string](Join-Path $props.Path $n) }
    }
  }
}
$unHives = @(
  'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall',
  'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall',
  'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall'
)
foreach ($hive in $unHives) {
  Get-ChildItem -LiteralPath $hive | ForEach-Object {
    $dn = $_.GetValue('DisplayName')
    if (-not $dn) { return }
    $dnl = [string]$dn
    if ($dnl -match 'workbuddy-switch|wb-switch') { return }
    if ($dnl -notmatch '__DISPLAY_MATCH__') { return }
    $icon = $_.GetValue('DisplayIcon')
    if ($icon) { $out += [string]$icon }
    $loc = $_.GetValue('InstallLocation')
    if ($loc) {
      foreach ($e in @(__APP_EXE_NAMES__)) { $out += [string](Join-Path $loc $e) }
    }
  }
}
$out | ForEach-Object { $_ }
"#;

/// 注册表探测脚本（App Paths + Uninstall，含 WOW6432Node）。
/// 按档位替换映像名与 DisplayName 匹配模式，避免跨档位互相发现。
fn windows_registry_probe_script(variant: WbVariant) -> String {
    let quoted_exes: Vec<String> = windows_exe_names(variant)
        .iter()
        .map(|name| format!("'{name}'"))
        .collect();
    let app_names = quoted_exes.join(",");
    let display_match = variant.windows_image_names().join("|");
    WINDOWS_REGISTRY_PROBE_TEMPLATE
        .replace("__APP_EXE_NAMES__", &app_names)
        .replace("__DISPLAY_MATCH__", &display_match)
}

#[cfg(target_os = "windows")]
fn windows_registry_exe_candidates(variant: WbVariant) -> Vec<PathBuf> {
    let Some(stdout) = ps_output(&windows_registry_probe_script(variant), 8) else {
        return Vec::new();
    };
    parse_windows_registry_path_lines(&stdout, variant)
}

/// Windows：动态查找 WorkBuddy 可执行文件路径。
///
/// 顺序：运行中进程 Path → 上次成功路径缓存 → 注册表 App Paths / Uninstall
/// （含 WOW6432Node、DisplayIcon）→ LOCALAPPDATA/Program Files 与各盘符常见目录。
/// 命中且文件存在则写入缓存；缓存指向丢失文件则丢弃。
#[cfg(target_os = "windows")]
pub fn windows_workbuddy_exe_path(variant: WbVariant) -> Option<PathBuf> {
    if let Some(p) = windows_running_workbuddy_exe(variant) {
        persist_workbuddy_exe(&p, variant);
        return Some(p);
    }

    if let Some(cached) = config::load_workbuddy_exe_cache(variant) {
        if let Some(p) = existing_workbuddy_exe(cached, variant) {
            persist_workbuddy_exe(&p, variant);
            return Some(p);
        }
        config::clear_workbuddy_exe_cache(variant);
    }

    for p in windows_registry_exe_candidates(variant) {
        if let Some(p) = existing_workbuddy_exe(p, variant) {
            persist_workbuddy_exe(&p, variant);
            return Some(p);
        }
    }

    let local = std::env::var("LOCALAPPDATA").ok();
    let pf = std::env::var("PROGRAMFILES").ok();
    let pf86 = std::env::var("PROGRAMFILES(X86)").ok();
    let user = std::env::var("USERNAME").ok();
    let drives = existing_windows_drives();
    let candidates = windows_fallback_exe_candidates(
        local.as_deref(),
        pf.as_deref(),
        pf86.as_deref(),
        user.as_deref(),
        &drives,
        variant,
    );
    for p in candidates {
        if let Some(p) = existing_workbuddy_exe(p, variant) {
            persist_workbuddy_exe(&p, variant);
            return Some(p);
        }
    }
    None
}

/// Windows 默认安装路径（探测全失败时的回落，供启动失败文案写出尝试路径）。
#[cfg(target_os = "windows")]
pub fn windows_default_app_path(variant: WbVariant) -> PathBuf {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let dir = variant.windows_image_names()[0];
    windows_path(&[&local, "Programs", dir, &format!("{dir}.exe")])
}

// ---------------------------------------------------------------------------
// macOS：进程枚举 / 关闭 / 启动 / app 路径动态探测
//
// 本地不变量（对齐 Windows 进程契约的自我约束，注释只描述本地规则）：
// - 一律用 `ps -axo pid=,args=` 全量输出，在 Rust 内做**大小写敏感**子串匹配；
//   不直接裸用 pgrep/pkill 字符串（pgrep -f 是大小写不敏感子串匹配，会把命令行
//   里恰好引用路径的无关进程一并命中，实测不可靠）。
// - 排除自身 pid 与 args 含 wb-switch / workbuddy-switch 的 PID（自排除）。
// - 「主进程（GUI）」= argv 含 `<app>/Contents/MacOS/`，仅用于 footer「运行中」
//   语义与启动成功校验；「包内任意进程」= argv 含 `<app>`（含 Contents/MacOS 与
//   Contents/Resources 下的守护子进程），用于 close 的最终清杀与 launch 前的保险
//   清杀（释放目标应用持有的 single-instance launcher 位）。
// - 包内清杀只按 PID 枚举后 `kill -9 <pid>...` 批量，不按名称子串匹配。
// ---------------------------------------------------------------------------

/// 优雅退出用的目标 bundle id（按档位；实测正确 id，曾用/错误 id 不是它）。
#[cfg(target_os = "macos")]
fn macos_quit_bundle_id(variant: WbVariant) -> &'static str {
    variant.macos_bundle_id()
}

/// 解析单行 `ps -axo pid=,args=` 输出为 (pid, args)。
/// ps 输出 pid 列无表头、可能带前导空格，args 保留原始大小写。
#[cfg(target_os = "macos")]
pub(crate) fn parse_ps_row(line: &str) -> Option<(u32, String)> {
    let line = line.trim_start();
    if line.is_empty() {
        return None;
    }
    let split = line.find(|c: char| c.is_whitespace())?;
    let (pid_s, rest) = line.split_at(split);
    let pid = pid_s.trim().parse::<u32>().ok()?;
    let args = rest.trim();
    if args.is_empty() {
        return None;
    }
    Some((pid, args.to_string()))
}

/// args 是否命中任一大小写敏感子串模式。
#[cfg(target_os = "macos")]
fn ps_row_matches_any(args: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| args.contains(p.as_str()))
}

/// 从 `ps -axo pid=,args=` 全量输出中收集命中模式的 (pid, args)。
/// 过滤：排除自身 pid；排除 args 含 wb-switch / workbuddy-switch 的 PID。
/// 结果按 pid 去重。残留误杀面仅剩「用户进程的 args 主动引用目标 .app 路径」
/// 这一刻意场景（对齐 Windows 契约记录的残余风险）。
#[cfg(target_os = "macos")]
pub(crate) fn filter_ps_rows(
    stdout: &str,
    patterns: &[String],
    self_pid: u32,
) -> Vec<(u32, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some((pid, args)) = parse_ps_row(line) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if args.contains("wb-switch") || args.contains("workbuddy-switch") {
            continue;
        }
        if !ps_row_matches_any(&args, patterns) {
            continue;
        }
        if seen.insert(pid) {
            out.push((pid, args));
        }
    }
    out
}

/// 主进程层匹配模式：解析到 app 路径时用 `<app>/Contents/MacOS`；
/// 探测失败回退本档位字面量。纯函数。
#[cfg(target_os = "macos")]
fn macos_main_patterns(resolved_app: Option<&Path>, variant: WbVariant) -> Vec<String> {
    match resolved_app {
        Some(app) => vec![format!("{}/Contents/MacOS", app.display())],
        None => variant
            .macos_app_names()
            .iter()
            .map(|name| format!("{name}/Contents/MacOS"))
            .collect(),
    }
}

/// 包内层匹配模式：解析到 app 路径时用其完整路径；探测失败回退字面量
/// （本档位主名 + 全小写变体，防用户把 .app 目录改名）。纯函数。
#[cfg(target_os = "macos")]
fn macos_bundle_patterns(resolved_app: Option<&Path>, variant: WbVariant) -> Vec<String> {
    match resolved_app {
        Some(app) => vec![app.display().to_string()],
        None => variant
            .macos_app_names()
            .iter()
            .flat_map(|name| [(*name).to_string(), name.to_lowercase()])
            .collect(),
    }
}

#[cfg(target_os = "macos")]
fn ps_all_rows() -> String {
    match run_cmd_timeout("ps", &["-axo", "pid=,args="], 5) {
        Some(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        None => String::new(),
    }
}

/// 按模式枚举命中进程（含自排除），去重后返回 (pid, args)。
#[cfg(target_os = "macos")]
pub(crate) fn macos_rows_by_patterns(patterns: &[String]) -> Vec<(u32, String)> {
    filter_ps_rows(&ps_all_rows(), patterns, std::process::id())
}

/// 按模式枚举命中 PID（含自排除）。
#[cfg(target_os = "macos")]
pub(crate) fn macos_pids_by_patterns(patterns: &[String]) -> Vec<u32> {
    macos_rows_by_patterns(patterns)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// 从主进程 argv 提取 `.app` bundle 路径。
/// argv 形如 `<dir>/<Name>.app/Contents/MacOS/<binary>`，取首个 `.app/Contents/MacOS`
/// 出现位置、截到 `.app` 结尾。shell 调用层保持薄，不做复杂解析。
#[cfg(target_os = "macos")]
pub(crate) fn extract_app_bundle_from_args(args: &str) -> Option<PathBuf> {
    let idx = args.find(".app/Contents/MacOS")?;
    let path = &args[..idx + 4]; // 含 `.app`
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// macOS app bundle 谓词：目录存在且含 Contents/Info.plist。
#[cfg(target_os = "macos")]
pub(crate) fn is_app_bundle(path: &Path) -> bool {
    path.is_dir() && path.join("Contents").join("Info.plist").is_file()
}

/// 常见安装位置候选：/Applications、~/Applications × 本档位 app 名。
/// 纯函数（不访问文件系统），供探测与单测复用。
#[cfg(target_os = "macos")]
fn app_bundle_candidates(home: &Path, variant: WbVariant) -> Vec<PathBuf> {
    let home_apps = home.join("Applications");
    let bases = [Path::new("/Applications"), home_apps.as_path()];
    let mut out = Vec::new();
    for base in bases {
        for name in variant.macos_app_names() {
            let p = base.join(name);
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// 命中即写缓存；已是同一路径则不重复写（mac 判 app bundle 目录）。
#[cfg(target_os = "macos")]
fn persist_macos_app_cache(path: &Path, variant: WbVariant) {
    if !is_app_bundle(path) {
        return;
    }
    if config::load_workbuddy_exe_cache(variant).as_deref() == Some(path) {
        return;
    }
    let _ = config::save_workbuddy_exe_cache(variant, path);
}

/// 运行中主进程路径探测：扫主进程层字面量命中行，提取 `.app` 并校验为 bundle。
#[cfg(target_os = "macos")]
fn macos_running_app_path(variant: WbVariant) -> Option<PathBuf> {
    let patterns = macos_main_patterns(None, variant);
    for (_pid, args) in macos_rows_by_patterns(&patterns) {
        if let Some(p) = extract_app_bundle_from_args(&args) {
            if is_app_bundle(&p) {
                return Some(p);
            }
        }
    }
    None
}

/// mdfind 按 bundle id 探测应用路径（Spotlight 不可用/未命中则静默跳过）。
#[cfg(target_os = "macos")]
fn macos_mdfind_app_path(variant: WbVariant) -> Option<PathBuf> {
    let query = format!(
        "kMDItemCFBundleIdentifier == '{}'c",
        macos_quit_bundle_id(variant)
    );
    let out = run_cmd_timeout("mdfind", &[query.as_str()], 5)?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(PathBuf::from)
}

/// macOS app 路径动态探测（对齐 Windows 契约风格）。
///
/// 顺序：运行中主进程 → 缓存（mac 判 app bundle 目录）→ 常见位置
/// （/Applications、~/Applications × 本档位 app 名）→ mdfind bundle id。
/// 命中即写缓存；缓存指向已不存在的 bundle 则丢弃并继续。
/// 全部失败返回 None，由调用方决定默认路径 / 字面量回退。
#[cfg(target_os = "macos")]
fn macos_workbuddy_app_path_resolved(variant: WbVariant) -> Option<PathBuf> {
    if let Some(p) = macos_running_app_path(variant) {
        persist_macos_app_cache(&p, variant);
        return Some(p);
    }
    if let Some(cached) = config::load_workbuddy_exe_cache(variant) {
        if is_app_bundle(&cached) {
            return Some(cached);
        }
        config::clear_workbuddy_exe_cache(variant);
    }
    let home = config::home_dir();
    for p in app_bundle_candidates(&home, variant) {
        if is_app_bundle(&p) {
            persist_macos_app_cache(&p, variant);
            return Some(p);
        }
    }
    if let Some(p) = macos_mdfind_app_path(variant) {
        if is_app_bundle(&p) {
            persist_macos_app_cache(&p, variant);
            return Some(p);
        }
    }
    None
}

/// macOS：解析 WorkBuddy app 路径；全部失败回退本档位默认 app
/// （供启动失败文案与包模式回退使用，与改造前的默认值等价）。
#[cfg(target_os = "macos")]
pub fn macos_workbuddy_app_path(variant: WbVariant) -> PathBuf {
    macos_workbuddy_app_path_resolved(variant).unwrap_or_else(|| variant.macos_default_app_path())
}

/// `kill -9` 按 PID 批量强杀；不按字符串匹配。失败仅打日志。
#[cfg(target_os = "macos")]
pub(crate) fn kill_macos_pids(pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let owned: Vec<String> = std::iter::once("-9".to_string())
        .chain(pids.iter().map(|pid| pid.to_string()))
        .collect();
    let args: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
    match run_cmd_timeout("kill", &args, 10) {
        Some(out) if !out.status.success() => {
            eprintln!(
                "[process] kill -9 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        None => eprintln!("[process] kill -9 timed out"),
        _ => {}
    }
}

/// 轮询等待「按模式命中」的进程集合为空；超时返回仍存活的 pid。
#[cfg(target_os = "macos")]
pub(crate) fn wait_macos_patterns_empty(patterns: &[String], timeout: Duration) -> Vec<u32> {
    if patterns.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + timeout;
    loop {
        let alive = macos_pids_by_patterns(patterns);
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// 轮询等待「主进程层」消失；超时返回是否已消失。语义同 `wait_process_gone`，
/// 但使用显式主进程模式，避免每轮重新解析 app 路径。
#[cfg(target_os = "macos")]
pub(crate) fn wait_macos_main_gone(main_patterns: &[String], timeout: Duration) -> bool {
    wait_macos_patterns_empty(main_patterns, timeout).is_empty()
}

/// 关闭 WorkBuddy（macOS）：
/// 1) 用正确 bundle id 发 osascript 优雅退出（失败不阻塞）；
/// 2) 给主进程一段优雅窗口（≤8s）消失；
/// 3) 清杀「包内任意进程」残留（含 Contents/Resources 下守护子进程），释放
///    single-instance launcher 位；
/// 4) 轮询包内集合为空；仍残留则报错（含手动 kill 提示）。
///
/// 注意：**不**以「主进程不在」做早退 —— 仅守护子进程存活的场景必须执行清杀。
#[cfg(target_os = "macos")]
fn close_workbuddy_macos(variant: WbVariant, timeout_secs: i64) -> Result<(), String> {
    let started = Instant::now();
    let timeout = Duration::from_secs(timeout_secs.max(1) as u64);
    let resolved = macos_workbuddy_app_path_resolved(variant);
    let main_patterns = macos_main_patterns(resolved.as_deref(), variant);
    let bundle_patterns = macos_bundle_patterns(resolved.as_deref(), variant);
    let remaining = || {
        timeout
            .saturating_sub(started.elapsed())
            .max(Duration::from_millis(100))
    };

    // 1) 优雅退出
    let quit_script = format!("quit app id \"{}\"", macos_quit_bundle_id(variant));
    let quit = run_cmd_timeout("osascript", &["-e", quit_script.as_str()], 10);
    match quit {
        Some(out) if !out.status.success() => {
            eprintln!(
                "[close] osascript quit failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        None => eprintln!("[close] osascript quit timed out"),
        _ => {}
    }

    // 2) 优雅窗口等待主进程消失
    let graceful = Duration::from_secs(8).min(remaining());
    let main_graceful = wait_macos_main_gone(&main_patterns, graceful);
    if !main_graceful {
        eprintln!("[close] graceful quit not effective, forcing bundle kill…");
    }

    // 3) 清杀包内残留（主进程 + 守护子进程）
    let bundle_pids = macos_pids_by_patterns(&bundle_patterns);
    if !bundle_pids.is_empty() {
        eprintln!("[close] killing {} bundle process(es)…", bundle_pids.len());
        kill_macos_pids(&bundle_pids);
    }

    // 4) 等包内集合为空（剩余预算）
    let leftover = wait_macos_patterns_empty(&bundle_patterns, remaining());
    if leftover.is_empty() {
        return Ok(());
    }
    let pids: Vec<String> = leftover.iter().map(|pid| pid.to_string()).collect();
    Err(format!(
        "WorkBuddy 进程无法完全关闭（残留进程: {}）。请手动执行: kill -9 {}",
        pids.join(", "),
        pids.join(" ")
    ))
}

/// 启动存活校验：500ms 轮询，总上限 ~30s。
/// - 主进程从未出现 → 超时 Err；
/// - 出现后持续存活 ≥10s → Ok；
/// - 出现过但随后消失（目标应用单例锁秒退特征 ~2s）→ 立即 Err。
///
/// progress 可选：出现/确认阶段推送心跳，避免"正在启动…"长时间静默被误判卡死。
#[cfg(target_os = "macos")]
fn validate_macos_startup(
    app: &Path,
    variant: WbVariant,
    progress: Option<&dyn Fn(&str)>,
) -> Result<(), String> {
    let say = |msg: &str| {
        if let Some(p) = progress {
            p(msg);
        }
    };
    let main_patterns = macos_main_patterns(Some(app), variant);
    let deadline = Instant::now() + Duration::from_secs(30);
    let sustain = Duration::from_secs(10);
    let beat_every = Duration::from_secs(2);
    let mut seen_at: Option<Instant> = None;
    let mut last_beat: Option<Instant> = None;
    while Instant::now() < deadline {
        let now = Instant::now();
        let alive = !macos_pids_by_patterns(&main_patterns).is_empty();
        if alive {
            match seen_at {
                None => {
                    seen_at = Some(now);
                    say("WorkBuddy 窗口已出现，正在确认稳定运行…");
                }
                Some(start) => {
                    if now.duration_since(start) >= sustain {
                        say("WorkBuddy 已确认运行。");
                        return Ok(());
                    }
                    // 心跳：出现后每 ~2s 推一次（首拍从 ~2s 起，不推 0s），
                    // 进度平滑又不至于每 500ms 刷屏
                    let since_seen = now.duration_since(start);
                    let due = since_seen >= beat_every
                        && last_beat
                            .map(|b| now.duration_since(b) >= beat_every)
                            .unwrap_or(true);
                    if due {
                        last_beat = Some(now);
                        say(&format!("已稳定运行 {}s / 10s…", since_seen.as_secs()));
                    }
                }
            }
        } else if seen_at.is_some() {
            return Err(
                "WorkBuddy 启动后立即退出，疑似残留单例锁。请手动打开一次 WorkBuddy 后再试。"
                    .to_string(),
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "WorkBuddy 启动超时，未能确认运行（路径: {}）。请手动打开排查。",
        app.display()
    ))
}

/// 启动 WorkBuddy（macOS）：路径存在性检查 → 保险清杀包内残留 → open -n -a
/// → 轮询确认主进程出现且持续存活（覆盖单例锁导致秒退的场景）。
///
/// progress 可选：清杀/启动/存活确认阶段推送心跳（见 `validate_macos_startup`）。
#[cfg(target_os = "macos")]
fn launch_workbuddy_macos(
    variant: WbVariant,
    progress: Option<&dyn Fn(&str)>,
) -> Result<(), String> {
    let say = |msg: &str| {
        if let Some(p) = progress {
            p(msg);
        }
    };
    let app = macos_workbuddy_app_path(variant);
    if !is_app_bundle(&app) {
        return Err(format!(
            "未找到 WorkBuddy 应用（尝试路径: {}）。请先手动打开一次 WorkBuddy 后重试。",
            app.display()
        ));
    }

    // 保险清杀：包内残留（如持锁守护）非空则 kill -9 全部并等到空（5s）。
    let bundle_patterns = macos_bundle_patterns(Some(&app), variant);
    let bundle_pids = macos_pids_by_patterns(&bundle_patterns);
    if !bundle_pids.is_empty() {
        say("正在清理残留进程…");
        kill_macos_pids(&bundle_pids);
        let _ = wait_macos_patterns_empty(&bundle_patterns, Duration::from_secs(5));
    }

    // open -n -a <app>：同步执行并检查退出码
    say("正在启动 WorkBuddy…");
    let app_lossy = app.to_string_lossy();
    let open = run_cmd_timeout("open", &["-n", "-a", app_lossy.as_ref()], 10);
    match open {
        Some(out) if out.status.success() => {}
        Some(out) => {
            let reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let reason = if reason.is_empty() {
                format!("open 退出码 {}", out.status.code().unwrap_or(-1))
            } else {
                reason
            };
            return Err(format!(
                "启动 WorkBuddy 失败: {reason}（路径: {}）",
                app.display()
            ));
        }
        None => {
            return Err(format!(
                "启动 WorkBuddy 失败: open 超时（路径: {}）",
                app.display()
            ));
        }
    }

    validate_macos_startup(&app, variant, progress)
}

/// WorkBuddy 是否在运行（按档位判定，两档位互不命中）。
pub fn is_workbuddy_running(variant: WbVariant) -> bool {
    #[cfg(target_os = "macos")]
    {
        // footer 语义 = GUI 主进程在运行：仅包内守护子进程存活不算运行中。
        // 使用解析出的主进程模式，解析失败回退字面量。
        let resolved = macos_workbuddy_app_path_resolved(variant);
        let patterns = macos_main_patterns(resolved.as_deref(), variant);
        !macos_pids_by_patterns(&patterns).is_empty()
    }
    #[cfg(target_os = "windows")]
    {
        !windows_workbuddy_process_rows(variant).is_empty()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let pattern = variant.linux_process_pattern();
        match cmd_builder("pgrep").args(["-f", pattern]).output() {
            Ok(out) => out.status.success() && !out.stdout.is_empty(),
            Err(_) => false,
        }
    }
}

/// 轮询等待 WorkBuddy 进程全部退出，返回是否已退出。对照 `_wait_process_gone`。
pub fn wait_process_gone(variant: WbVariant, timeout_secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
    while Instant::now() < deadline {
        if !is_workbuddy_running(variant) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    !is_workbuddy_running(variant)
}

/// 关闭 WorkBuddy：优雅退出 → 超时后强杀 → 确认进程消失。对照 `close_workbuddy`。
pub fn close_workbuddy(variant: WbVariant, timeout_secs: i64) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        close_workbuddy_windows(variant, timeout_secs)
    }
    #[cfg(target_os = "macos")]
    {
        close_workbuddy_macos(variant, timeout_secs)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if !is_workbuddy_running(variant) {
            return Ok(());
        }
        let pattern = variant.linux_process_pattern();
        let _ = run_cmd_timeout("pkill", &["-15", "-f", pattern], 10);
        if wait_process_gone(variant, (timeout_secs.min(5)) as f64) {
            return Ok(());
        }
        let _ = run_cmd_timeout("pkill", &["-9", "-f", pattern], 10);
        if wait_process_gone(variant, timeout_secs as f64) {
            return Ok(());
        }
        Err("WorkBuddy 进程无法关闭，请手动结束 workbuddy 进程".to_string())
    }
}

/// 一次 `taskkill` 失败：退出码 + stderr 尾巴。
///
/// 旧实现用 `let _ =` 丢弃 `Output`，于是「拒绝访问」与「目标不存在」都变成同一句
/// 泛化文案；保留这两项，上层才能分出「权限」与「顽固」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KillFailure {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
}

/// stderr 尾巴长度上限：够看清「拒绝访问 / 没有找到进程」，又不至于把整段帮助刷进界面。
const STDERR_TAIL_CHARS: usize = 400;

fn tail_of(text: &str) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= STDERR_TAIL_CHARS {
        return trimmed.to_string();
    }
    chars[chars.len() - STDERR_TAIL_CHARS..].iter().collect()
}

/// `taskkill` 是否因权限被拒（中英双语 stderr 都算）。
fn is_access_denied(failure: &KillFailure) -> bool {
    let stderr = failure.stderr_tail.to_lowercase();
    stderr.contains("拒绝访问") || stderr.contains("access is denied") || stderr.contains("access denied")
}

/// 关闭失败的可读文案：三档互斥地说明「权限 / 顽固 / 无法确认」，并附 stderr 尾巴。
///
/// 只在边界处拼装：`close_workbuddy` 的公开签名因此不必变化。
fn close_failure_message(outcome: &WaitOutcome, failures: &[KillFailure]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !outcome.unobservable.is_empty() {
        parts.push(format!(
            "无法确认进程状态，tasklist 连续失败（PID {:?}）",
            outcome.unobservable
        ));
    }
    let denied: Vec<&KillFailure> = failures.iter().filter(|f| is_access_denied(f)).collect();
    if !denied.is_empty() {
        let detail: Vec<String> = denied
            .iter()
            .map(|f| format!("PID {}（退出码 {:?}）", f.pid, f.exit_code))
            .collect();
        parts.push(format!(
            "权限不足，taskkill 被拒绝 {}：可能 WorkBuddy 以管理员身份运行，请以管理员身份重试",
            detail.join("、")
        ));
    }
    if !outcome.alive.is_empty() {
        parts.push(format!(
            "进程真顽固，强杀后仍在运行（PID {:?}）",
            outcome.alive
        ));
    }
    if parts.is_empty() {
        parts.push("进程是否已退出未能确认".to_string());
    }
    let mut message = format!("WorkBuddy 进程无法关闭：{}", parts.join("；"));
    if let Some(tail) = failures
        .iter()
        .map(|failure| failure.stderr_tail.trim())
        .find(|tail| !tail.is_empty())
    {
        message.push_str(&format!("。taskkill 输出：{tail}"));
    }
    message.push_str("。请手动结束 WorkBuddy/CodeBuddy 进程");
    message
}

#[cfg(target_os = "windows")]
fn taskkill_pid(pid: u32, force: bool) -> Option<Output> {
    let pid_s = pid.to_string();
    if force {
        run_cmd_timeout("taskkill", &["/PID", &pid_s, "/T", "/F"], 10)
    } else {
        run_cmd_timeout("taskkill", &["/PID", &pid_s, "/T"], 10)
    }
}

/// 逐个 PID `taskkill`，只把**失败**的收进结果（超时也算失败，但退出码为 `None`）。
#[cfg(target_os = "windows")]
fn kill_pids(pids: &[u32], force: bool) -> Vec<KillFailure> {
    let mut failures = Vec::new();
    for pid in pids {
        let output = taskkill_pid(*pid, force);
        let failed = output
            .as_ref()
            .is_none_or(|output| !output.status.success());
        if !failed {
            continue;
        }
        let (exit_code, stderr_tail) = match &output {
            Some(output) => (
                output.status.code(),
                tail_of(&String::from_utf8_lossy(&output.stderr)),
            ),
            None => (None, "taskkill 超时或无法启动".to_string()),
        };
        failures.push(KillFailure {
            pid: *pid,
            exit_code,
            stderr_tail,
        });
    }
    failures
}

/// 先对目标 PID `taskkill /PID /T`（无 /F），超时再 `/F`；按 PID 等待，不按名称子串。
#[cfg(target_os = "windows")]
fn close_workbuddy_windows(variant: WbVariant, timeout_secs: i64) -> Result<(), String> {
    let rows = windows_workbuddy_process_rows(variant);
    if rows.is_empty() {
        return Ok(());
    }
    let pids: Vec<u32> = rows.iter().map(|r| r.pid).collect();
    let mut failures = kill_pids(&pids, false);

    let started = Instant::now();
    let timeout = Duration::from_secs(timeout_secs.max(1) as u64);
    let graceful_budget = Duration::from_secs(8).min(timeout);
    let outcome = wait_workbuddy_pids_gone(&pids, variant, graceful_budget);
    // 查不清就直说「无法确认」，既不当成功也不判顽固。
    if !outcome.unobservable.is_empty() {
        return Err(close_failure_message(&outcome, &failures));
    }
    if outcome.alive.is_empty() {
        return Ok(());
    }

    failures.extend(kill_pids(&outcome.alive, true));
    let rest = timeout
        .saturating_sub(started.elapsed())
        .max(Duration::from_secs(1));
    let leftover = wait_workbuddy_pids_gone(&outcome.alive, variant, rest);
    if leftover.alive.is_empty() && leftover.unobservable.is_empty() {
        return Ok(());
    }
    Err(close_failure_message(&leftover, &failures))
}

/// 启动 WorkBuddy。失败返回可读错误。对照 `launch_workbuddy`。
///
/// progress 可选：macOS 启动与存活确认阶段推送心跳（避免界面长时间静默）；
/// Windows/Linux 分支忽略该参数。
pub fn launch_workbuddy(variant: WbVariant, progress: Option<&dyn Fn(&str)>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        launch_workbuddy_macos(variant, progress)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = progress;
        let app = auth_file::workbuddy_app_path(variant);
        #[cfg(target_os = "windows")]
        {
            let default_exe = windows_exe_names(variant)[0].clone();
            let exe = if app
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
            {
                app.clone()
            } else {
                app.join(default_exe)
            };
            if !exe.exists() {
                return Err(format!(
                    "未找到 WorkBuddy 程序（尝试路径: {}）。请在 Windows 上打开 WorkBuddy 后重试。",
                    exe.display()
                ));
            }
            persist_workbuddy_exe(&exe, variant);
            cmd_builder(&exe)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("启动 WorkBuddy 失败: {e}（路径: {}）", exe.display()))?;
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = cmd_builder(&app)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_image_names_are_detected() {
        assert!(is_self_image_name("workbuddy-switch"));
        assert!(is_self_image_name("workbuddy-switch.exe"));
        assert!(is_self_image_name("WB-SWITCH.EXE"));
        assert!(is_self_image_name("wb-switch"));
        assert!(is_self_image_name(r"C:\apps\workbuddy-switch.exe"));
        assert!(!is_self_image_name("WorkBuddy.exe"));
        assert!(!is_self_image_name("WorkBuddy"));
        assert!(!is_self_image_name("CodeBuddy.exe"));
    }

    #[test]
    fn workbuddy_image_name_is_exact_not_substring() {
        assert!(is_workbuddy_image_name("WorkBuddy.exe", WbVariant::Cn));
        assert!(is_workbuddy_image_name("workbuddy", WbVariant::Cn));
        assert!(!is_workbuddy_image_name("CodeBuddy.exe", WbVariant::Cn));
        assert!(!is_workbuddy_image_name("CODEBUDDY", WbVariant::Cn));
        assert!(!is_workbuddy_image_name(
            "workbuddy-switch.exe",
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_image_name("wb-switch", WbVariant::Cn));
        assert!(!is_workbuddy_image_name(
            "WorkBuddy Helper.exe",
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_image_name("MyWorkBuddy.exe", WbVariant::Cn));
        assert!(is_workbuddy_exe_file_name(
            Path::new("WorkBuddy.exe"),
            WbVariant::Cn
        ));
        assert!(is_workbuddy_exe_file_name(
            Path::new(r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe"),
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_exe_file_name(
            Path::new("workbuddy-switch.exe"),
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_exe_file_name(
            Path::new("Uninstall.exe"),
            WbVariant::Cn
        ));
    }

    /// 两档位映像名必须互斥：跨档位命中会误杀另一版客户端。
    #[test]
    fn variant_image_names_never_cross_match() {
        assert!(is_workbuddy_image_name("WorkBuddyAI.exe", WbVariant::Ai));
        assert!(is_workbuddy_image_name("workbuddyai", WbVariant::Ai));
        assert!(
            !is_workbuddy_image_name("WorkBuddy.exe", WbVariant::Ai),
            "国内版主程序不得命中国际版判定"
        );
        assert!(!is_workbuddy_image_name("CodeBuddy.exe", WbVariant::Ai));

        assert!(
            !is_workbuddy_image_name("WorkBuddyAI.exe", WbVariant::Cn),
            "国际版主程序不得命中国内版判定"
        );
        assert!(!is_workbuddy_image_name("workbuddyai", WbVariant::Cn));

        for variant in WbVariant::ALL {
            for name in [
                "workbuddy-switch.exe",
                "wb-switch",
                "WB-SWITCH.EXE",
                "WorkBuddySwitch.exe",
            ] {
                assert!(
                    !is_workbuddy_image_name(name, variant),
                    "{name} 不得命中 {variant:?}"
                );
            }
        }

        assert_eq!(
            windows_exe_names(WbVariant::Ai),
            vec!["WorkBuddyAI.exe".to_string()]
        );
        assert_eq!(
            windows_exe_names(WbVariant::Cn),
            vec!["WorkBuddy.exe".to_string()]
        );
    }

    #[test]
    fn ai_process_rows_do_not_swallow_cn_processes() {
        let stdout = "\
1001|WorkBuddyAI|D:\\Users\\Zhou\\AppData\\Local\\Programs\\WorkBuddyAI\\WorkBuddyAI.exe
1002|WorkBuddy|D:\\Users\\Zhou\\AppData\\Local\\Programs\\WorkBuddy\\WorkBuddy.exe
1003|workbuddy-switch|C:\\apps\\workbuddy-switch.exe
";
        let rows = parse_windows_process_rows(stdout);
        let ai: Vec<u32> = filter_windows_workbuddy_rows(&rows, WbVariant::Ai)
            .iter()
            .map(|r| r.pid)
            .collect();
        let cn: Vec<u32> = filter_windows_workbuddy_rows(&rows, WbVariant::Cn)
            .iter()
            .map(|r| r.pid)
            .collect();
        assert_eq!(ai, vec![1001]);
        assert_eq!(cn, vec![1002]);
    }

    #[test]
    fn registry_probe_script_is_variant_scoped() {
        let ai = windows_registry_probe_script(WbVariant::Ai);
        assert!(ai.contains("@('WorkBuddyAI.exe')"));
        assert!(ai.contains("-notmatch 'WorkBuddyAI'"));
        assert!(ai.contains("workbuddy-switch|wb-switch"), "自排除保留");

        let cn = windows_registry_probe_script(WbVariant::Cn);
        assert!(cn.contains("@('WorkBuddy.exe')"));
        assert!(cn.contains("-notmatch 'WorkBuddy'"));
        assert!(!cn.contains("CodeBuddy.exe"));
    }

    #[test]
    fn parse_display_icon_strips_quotes_and_index() {
        assert_eq!(
            parse_windows_display_icon(
                r#""D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe,0""#
            ),
            Some(r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe".to_string())
        );
        assert_eq!(
            parse_windows_display_icon(
                r#""D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe",0"#
            ),
            Some(r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe".to_string())
        );
        assert_eq!(
            parse_windows_display_icon(r"C:\Program Files\WorkBuddy\WorkBuddy.exe"),
            Some(r"C:\Program Files\WorkBuddy\WorkBuddy.exe".to_string())
        );
        assert_eq!(parse_windows_display_icon("  "), None);
    }

    #[test]
    fn fallback_candidates_include_d_drive_for_zhou() {
        let cands = windows_fallback_exe_candidates(
            Some(r"C:\Users\Zhou\AppData\Local"),
            Some(r"C:\Program Files"),
            Some(r"C:\Program Files (x86)"),
            Some("Zhou"),
            &['C', 'D'],
            WbVariant::Cn,
        );
        let want = r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe";
        assert!(
            cands.iter().any(|p| p.to_string_lossy() == want),
            "missing {want} in {cands:?}"
        );
        let d_pf = r"D:\Program Files\WorkBuddy\WorkBuddy.exe";
        assert!(
            cands.iter().any(|p| p.to_string_lossy() == d_pf),
            "missing {d_pf} in {cands:?}"
        );
        let local_default = r"C:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe";
        assert!(
            cands.iter().any(|p| p.to_string_lossy() == local_default),
            "missing {local_default} in {cands:?}"
        );
    }

    #[test]
    fn ai_fallback_candidates_stay_within_variant() {
        let cands = windows_fallback_exe_candidates(
            Some(r"C:\Users\Zhou\AppData\Local"),
            None,
            None,
            Some("Zhou"),
            &['D'],
            WbVariant::Ai,
        );
        let s: Vec<String> = cands
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            s.contains(
                &r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddyAI\WorkBuddyAI.exe".to_string()
            ),
            "missing AI candidate in {s:?}"
        );
        assert!(
            s.iter().all(|p| !p.contains("WorkBuddy.exe")),
            "国际版候选不得出现国内版程序名: {s:?}"
        );
    }

    #[test]
    fn process_rows_drop_self_and_crashpad() {
        let stdout = "\
1001|workbuddy-switch|C:\\apps\\workbuddy-switch.exe
1002|wb-switch|
1003|WorkBuddy|D:\\Users\\Zhou\\AppData\\Local\\Programs\\WorkBuddy\\WorkBuddy.exe
1004|crashpad_handler|C:\\x\\crashpad_handler.exe
1005|CodeBuddy|
1006|WorkBuddy Helper|
";
        let kept =
            filter_windows_workbuddy_rows(&parse_windows_process_rows(stdout), WbVariant::Cn);
        let pids: Vec<u32> = kept.iter().map(|r| r.pid).collect();
        assert_eq!(pids, vec![1003]);
    }

    #[test]
    fn only_switcher_process_is_not_workbuddy_running() {
        let stdout = "4400|workbuddy-switch.exe|C:\\Users\\Zhou\\AppData\\Local\\Programs\\wb-switch\\workbuddy-switch.exe\n";
        let kept =
            filter_windows_workbuddy_rows(&parse_windows_process_rows(stdout), WbVariant::Cn);
        assert!(kept.is_empty());
        assert!(
            filter_windows_workbuddy_rows(&parse_windows_process_rows(stdout), WbVariant::Ai)
                .is_empty()
        );

        let csv = "\
\"workbuddy-switch.exe\",\"4400\",\"Console\",\"1\",\"10,000 K\"
\"wb-switch.exe\",\"4401\",\"Console\",\"1\",\"8,000 K\"
";
        let kept = filter_windows_workbuddy_rows(&parse_tasklist_csv(csv), WbVariant::Cn);
        assert!(kept.is_empty());
    }

    #[test]
    fn tasklist_csv_keeps_exact_workbuddy_image() {
        let csv = "\
\"WorkBuddy.exe\",\"1234\",\"Console\",\"1\",\"50,123 K\"
\"workbuddy-switch.exe\",\"4400\",\"Console\",\"1\",\"10,000 K\"
INFO: No tasks are running which match the specified criteria.
";
        let kept = filter_windows_workbuddy_rows(&parse_tasklist_csv(csv), WbVariant::Cn);
        assert_eq!(kept.iter().map(|r| r.pid).collect::<Vec<_>>(), vec![1234]);
    }

    /// 5.13+ 版本化进程名（`<Brand>-app.exe`）：两档位精确识别、互不串档，
    /// 更新服务与自身不误命中；路径探测用主名契约保持不变。
    #[test]
    fn app_process_image_names_are_recognized_and_exclusive() {
        assert!(is_workbuddy_image_name("WorkBuddy-app.exe", WbVariant::Cn));
        assert!(is_workbuddy_image_name("workbuddy-app", WbVariant::Cn));
        assert!(is_workbuddy_image_name("WORKBUDDY-APP.EXE", WbVariant::Cn));
        assert!(is_workbuddy_image_name(
            r"C:\Program Files\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe",
            WbVariant::Cn
        ));
        assert!(is_workbuddy_image_name("WorkBuddyAI-app.exe", WbVariant::Ai));
        assert!(is_workbuddy_image_name("workbuddyai-app", WbVariant::Ai));

        assert!(!is_workbuddy_image_name("WorkBuddy-app.exe", WbVariant::Ai));
        assert!(!is_workbuddy_image_name("WorkBuddyAI-app.exe", WbVariant::Cn));
        assert!(!is_workbuddy_image_name("workbuddyai-app", WbVariant::Cn));

        // 更新服务名称里含 WorkBuddy，但精确匹配必须不命中。
        assert!(!is_workbuddy_image_name(
            "WorkBuddyUpdateService.exe",
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_image_name(
            "WorkBuddyUpdateService.exe",
            WbVariant::Ai
        ));
        assert!(!is_workbuddy_image_name(
            "WorkBuddyAIUpdateService.exe",
            WbVariant::Ai
        ));
        assert!(!is_workbuddy_image_name(
            "workbuddy-switch.exe",
            WbVariant::Cn
        ));
        assert!(!is_workbuddy_image_name("WorkBuddy-app-helper.exe", WbVariant::Cn));
        assert!(!is_workbuddy_image_name("MyWorkBuddy-app.exe", WbVariant::Cn));
        assert!(!is_self_image_name("WorkBuddy-app.exe"));

        // 进程识别名单 = 主名 + `-app`；安装目录/App Paths 用的主名名单保持不变。
        assert_eq!(
            windows_process_image_names(WbVariant::Cn),
            vec!["WorkBuddy".to_string(), "WorkBuddy-app".to_string()]
        );
        assert_eq!(
            windows_process_image_names(WbVariant::Ai),
            vec!["WorkBuddyAI".to_string(), "WorkBuddyAI-app".to_string()]
        );
        assert_eq!(
            windows_process_exe_names(WbVariant::Cn),
            vec!["WorkBuddy.exe".to_string(), "WorkBuddy-app.exe".to_string()]
        );
        assert_eq!(
            windows_process_exe_names(WbVariant::Ai),
            vec![
                "WorkBuddyAI.exe".to_string(),
                "WorkBuddyAI-app.exe".to_string()
            ]
        );
        assert_eq!(
            windows_exe_names(WbVariant::Cn),
            vec!["WorkBuddy.exe".to_string()]
        );
        assert_eq!(
            windows_exe_names(WbVariant::Ai),
            vec!["WorkBuddyAI.exe".to_string()]
        );
    }

    /// 进程表过滤：两种主名/版本化名都归属本档位；更新服务、自身、异档位不混入。
    #[test]
    fn process_rows_filter_app_names_without_cross_variant_or_service() {
        let stdout = "\
2001|WorkBuddy-app|C:\\Program Files\\WorkBuddy\\versions\\5.13.2\\WorkBuddy-app.exe
2002|WorkBuddy|C:\\Program Files\\WorkBuddy\\WorkBuddy.exe
2003|WorkBuddyAI-app|C:\\Program Files\\WorkBuddyAI\\versions\\5.13.2\\WorkBuddyAI-app.exe
2004|WorkBuddyUpdateService|C:\\Program Files\\WorkBuddy\\WorkBuddyUpdateService.exe
2005|workbuddy-switch|C:\\apps\\workbuddy-switch.exe
";
        let rows = parse_windows_process_rows(stdout);
        let pids = |variant| -> Vec<u32> {
            filter_windows_workbuddy_rows(&rows, variant)
                .iter()
                .map(|r| r.pid)
                .collect()
        };
        assert_eq!(pids(WbVariant::Cn), vec![2001, 2002]);
        assert_eq!(pids(WbVariant::Ai), vec![2003]);

        let csv = "\
\"WorkBuddy-app.exe\",\"5150\",\"Console\",\"1\",\"90,000 K\"
\"WorkBuddyUpdateService.exe\",\"5151\",\"Console\",\"1\",\"10,000 K\"
\"WorkBuddyAI-app.exe\",\"5152\",\"Console\",\"1\",\"70,000 K\"
";
        let kept = filter_windows_workbuddy_rows(&parse_tasklist_csv(csv), WbVariant::Cn);
        assert_eq!(kept.iter().map(|r| r.pid).collect::<Vec<_>>(), vec![5150]);
    }

    /// 版本化运行路径 → 稳定启动器候选（纯函数）：仅接受本档位
    /// `<installRoot>/versions/<ver>/<Brand>-app.exe` 形态。
    #[test]
    fn versioned_app_exe_maps_to_stable_launcher_candidate() {
        let versioned = Path::new("C:/Program Files/WorkBuddy/versions/5.13.2/WorkBuddy-app.exe");
        assert_eq!(
            versioned_app_launcher_candidate(versioned, WbVariant::Cn),
            Some(Path::new("C:/Program Files/WorkBuddy").join("WorkBuddy.exe"))
        );

        let ai = Path::new("C:/Program Files/WorkBuddyAI/versions/5.13.2/WorkBuddyAI-app.exe");
        assert_eq!(
            versioned_app_launcher_candidate(ai, WbVariant::Ai),
            Some(Path::new("C:/Program Files/WorkBuddyAI").join("WorkBuddyAI.exe"))
        );

        // 文件名/版本目录形态不符或跨档位：不产生候选。
        for (path, variant) in [
            (
                Path::new("C:/Program Files/WorkBuddy/WorkBuddy.exe"),
                WbVariant::Cn,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/WorkBuddy-app.exe"),
                WbVariant::Cn,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/versions/WorkBuddy-app.exe"),
                WbVariant::Cn,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/versions/5.13.2/WorkBuddy.exe"),
                WbVariant::Cn,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/versions/5.13.2/WorkBuddyAI-app.exe"),
                WbVariant::Cn,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/versions/5.13.2/WorkBuddy-app.exe"),
                WbVariant::Ai,
            ),
            (
                Path::new("C:/Program Files/WorkBuddy/app/5.13.2/WorkBuddy-app.exe"),
                WbVariant::Cn,
            ),
        ] {
            assert_eq!(
                versioned_app_launcher_candidate(path, variant),
                None,
                "不应映射: {path:?} / {variant:?}"
            );
        }
    }

    /// 归一：启动器存在用启动器，不存在保留版本化 exe 作为可用候选。
    #[test]
    fn versioned_running_exe_prefers_existing_launcher() {
        let root = std::env::temp_dir().join(format!(
            "wb-switch-versioned-exe-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let version_dir = root.join("versions").join("5.13.2");
        std::fs::create_dir_all(&version_dir).unwrap();
        let app = version_dir.join("WorkBuddy-app.exe");
        std::fs::write(&app, b"").unwrap();

        assert_eq!(
            normalize_running_workbuddy_exe(app.clone(), WbVariant::Cn),
            app,
            "启动器缺失时保留版本化 exe"
        );

        let launcher = root.join("WorkBuddy.exe");
        std::fs::write(&launcher, b"").unwrap();
        assert_eq!(
            normalize_running_workbuddy_exe(app.clone(), WbVariant::Cn),
            launcher,
            "启动器存在时缓存与启动路径归一为稳定启动器"
        );
        assert_eq!(
            normalize_running_workbuddy_exe(app.clone(), WbVariant::Ai),
            app,
            "异档位不得被改写成国内版启动器"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真机只读探针：存在 `WorkBuddy-app.exe` 时，CN 进程枚举必须能查到它。
    /// 本机未运行（或 tasklist 受限）时 skip；全过程只读，不杀任何进程。
    #[cfg(target_os = "windows")]
    #[test]
    fn real_tasklist_probe_finds_running_app_process() {
        if windows_tasklist_image_rows("WorkBuddy-app.exe").is_empty() {
            eprintln!("skip: 当前未检测到运行中的 WorkBuddy-app.exe");
            return;
        }
        let rows = windows_workbuddy_process_rows(WbVariant::Cn);
        assert!(
            !rows.is_empty(),
            "WorkBuddy-app.exe 正在运行，但 windows_workbuddy_process_rows(Cn) 为空"
        );
        assert!(rows.iter().all(|r| r.pid != std::process::id()));
    }

    #[test]
    fn registry_lines_parse_display_icon_and_skip_self() {
        let stdout = r#"
"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe,0"
C:\Users\Zhou\AppData\Local\Programs\workbuddy-switch\workbuddy-switch.exe
D:\Program Files\WorkBuddy\Uninstall.exe
D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe
"#;
        let paths = parse_windows_registry_path_lines(stdout, WbVariant::Cn);
        let s: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            vec![r"D:\Users\Zhou\AppData\Local\Programs\WorkBuddy\WorkBuddy.exe".to_string(),]
        );
        assert!(parse_windows_registry_path_lines(stdout, WbVariant::Ai).is_empty());
    }

    // ------------------------------------------------------------------
    // Windows 注册表探测：合成 HKCU 项（windows-latest 真机取证）
    //
    // 本机是 macOS，注册表 + PowerShell 这条链路只能在 Windows 上运行验证。
    // 只调用候选层 `windows_registry_exe_candidates`，不碰
    // `windows_workbuddy_exe_path`（后者会写 ~/.wb-switch 缓存、污染开发机）。
    // Uninstall 子键带 pid，写入前先删同名键。App Paths 必须用真实 exe 名
    // （探测脚本按这个名字查找），不是 pid 键；覆盖前先读出原默认值，清理时写回。
    // 夹具 Drop 无条件清理（断言 panic 也会执行）。
    // ------------------------------------------------------------------

    #[cfg(target_os = "windows")]
    const TEST_UNINSTALL_ROOT: &str = r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    #[cfg(target_os = "windows")]
    const TEST_APP_PATHS_ROOT: &str = r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths";

    /// 本组用例每个都要多次启动 PowerShell/reg.exe；CI（windows-latest）上并发
    /// 启动会互相挤占，曾出现 8s/15s 超时的假失败（同代码重跑即过）。与
    /// cli_auth_sync_e2e 的 ENV_LOCK 同一思路：组内用例串行执行。
    #[cfg(target_os = "windows")]
    static REGISTRY_PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 本组用例依赖 `reg.exe` 可执行。受限环境（沙箱黑名单、安全策略）里它被拦，
    /// 用例必然失败；此时跳过而不是让本地测试永远红——红了久了就没人看测试结果。
    /// CI 的 windows-latest 上正常返回 true。
    #[cfg(target_os = "windows")]
    fn reg_exe_usable() -> bool {
        match run_cmd_timeout("reg.exe", &["query", r"HKCU\Software"], 15) {
            Some(out) => out.status.success(),
            None => false,
        }
    }

    /// 执行 reg.exe（best-effort，清理路径用：失败不 panic）。
    #[cfg(target_os = "windows")]
    fn reg_try(args: &[&str]) {
        let _ = run_cmd_timeout("reg.exe", args, 15);
    }

    /// 执行 reg.exe 并断言成功（写入路径用）。
    #[cfg(target_os = "windows")]
    fn reg_run(args: &[&str]) {
        let out = run_cmd_timeout("reg.exe", args, 15).expect("reg.exe 未能启动或超时");
        assert!(
            out.status.success(),
            "reg {args:?} 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    #[cfg(target_os = "windows")]
    fn app_paths_key(exe_name: &str) -> String {
        format!(r"{TEST_APP_PATHS_ROOT}\{exe_name}")
    }

    /// 读取 App Paths 默认值，供清理时恢复。
    ///
    /// 键不存在或默认值为空 → `None`（后续可以新建）。
    /// powershell 没启动或超时则 panic：不能把读取失败当成「没有原值」再删键。
    #[cfg(target_os = "windows")]
    fn read_app_paths_default(exe_name: &str) -> Option<String> {
        let script = format!(
            "$ErrorActionPreference = 'SilentlyContinue'; \
             $p = Get-ItemProperty -LiteralPath 'HKCU:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe_name}'; \
             if ($null -eq $p) {{ 'MISSING' }} \
             elseif ($null -eq $p.'(default)' -or [string]$p.'(default)' -eq '') {{ 'NODEFAULT' }} \
             else {{ 'VALUE:' + [string]$p.'(default)' }}"
        );
        let out = ps_output(&script, 60)
            .expect("读取 App Paths 原默认值失败（powershell 60s 未返回），中止以避免误删现有键");
        let value = out.trim();
        if value == "MISSING" || value == "NODEFAULT" {
            return None;
        }
        let Some(raw) = value.strip_prefix("VALUE:") else {
            panic!("读取 App Paths 原默认值得到无法识别的输出，中止以避免误删现有键: {value:?}");
        };
        if raw.is_empty() {
            None
        } else {
            Some(raw.to_string())
        }
    }

    /// 测试专用注册表探测：与生产同链路，但超时放宽到 60s 并在超时时显式失败。
    ///
    /// 生产侧 8s 是给真实用户的等待兜底，不因 CI 放宽；测试侧把「超时」与
    /// 「探测为空」区分开，避免把环境抖动误报成功能回归（曾出现候选=[] 的假失败）。
    #[cfg(target_os = "windows")]
    fn probe_candidates_for_test(variant: WbVariant) -> Vec<PathBuf> {
        let Some(stdout) = ps_output(&windows_registry_probe_script(variant), 60) else {
            panic!("注册表探测 PowerShell 60s 未返回，无法判定功能是否正常");
        };
        parse_windows_registry_path_lines(&stdout, variant)
    }

    /// 合成注册表项 + 临时目录的 RAII 夹具：Drop 时无条件清理。
    #[cfg(target_os = "windows")]
    struct RegistryProbeFixture {
        /// 合成目录（temp_dir 下的自定义子目录，不在任何扫描白名单内）。
        dir: PathBuf,
        /// 清理时整键删除的键（Uninstall 合成项）。
        keys: Vec<String>,
        /// 清理时恢复原默认值的 App Paths 键：(exe 名, 原默认值)。
        app_paths: Vec<(String, Option<String>)>,
        cleaned: bool,
    }

    #[cfg(target_os = "windows")]
    impl RegistryProbeFixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "wb-switch-registry-probe-{tag}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("创建合成目录失败");
            Self {
                dir,
                keys: Vec::new(),
                app_paths: Vec::new(),
                cleaned: false,
            }
        }

        fn subdir(&self, name: &str) -> PathBuf {
            let d = self.dir.join(name);
            std::fs::create_dir_all(&d).expect("创建合成子目录失败");
            d
        }

        /// 在合成目录下放一个空 exe。
        fn stub_exe(&self, dir: &Path, file_name: &str) -> PathBuf {
            let p = dir.join(file_name);
            std::fs::write(&p, b"").expect("创建合成 exe 失败");
            p
        }

        /// 写 Uninstall 合成项（先登记后写入：写入中途失败也会被清理）。
        fn write_uninstall(&mut self, key: &str, display_name: &str, display_icon: &str) {
            self.keys.push(key.to_string());
            reg_try(&["delete", key, "/f"]); // 重复运行时先清同名键
            reg_run(&[
                "add",
                key,
                "/v",
                "DisplayName",
                "/t",
                "REG_SZ",
                "/d",
                display_name,
                "/f",
            ]);
            reg_run(&[
                "add",
                key,
                "/v",
                "DisplayIcon",
                "/t",
                "REG_SZ",
                "/d",
                display_icon,
                "/f",
            ]);
        }

        /// 写 App Paths 合成项（默认值 = exe 路径）；原默认值登记待恢复。
        fn write_app_paths(&mut self, exe_name: &str, target: &str) {
            let prev = read_app_paths_default(exe_name);
            self.app_paths.push((exe_name.to_string(), prev));
            let key = app_paths_key(exe_name);
            reg_try(&["delete", key.as_str(), "/f"]); // 重复运行时先清同名键
            reg_run(&[
                "add",
                key.as_str(),
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                target,
                "/f",
            ]);
        }

        fn cleanup(&mut self) {
            if self.cleaned {
                return;
            }
            self.cleaned = true;
            for key in &self.keys {
                reg_try(&["delete", key.as_str(), "/f"]);
            }
            // 开发机可能真装了 WorkBuddy：App Paths 键不能一删了之，恢复原默认值。
            // 已知限制：只恢复默认值，原键若还带 `Path` 等值会被一并丢弃（CI 无真实安装，
            // 不受影响；开发机影响面为 App Paths 的按名解析，主程序仍可由默认值启动）。
            for (exe_name, prev) in &self.app_paths {
                let key = app_paths_key(exe_name);
                reg_try(&["delete", key.as_str(), "/f"]);
                if let Some(value) = prev {
                    reg_try(&[
                        "add",
                        key.as_str(),
                        "/ve",
                        "/t",
                        "REG_SZ",
                        "/d",
                        value.as_str(),
                        "/f",
                    ]);
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }

        /// 显式清理后重新探测：合成路径必须彻底消失（清理有效性的自检）。
        fn cleanup_and_verify(&mut self, variants: &[WbVariant]) {
            self.cleanup();
            for variant in variants {
                let after = probe_candidates_for_test(*variant);
                assert!(
                    !after.iter().any(|p| p.starts_with(&self.dir)),
                    "清理后仍能探测到合成路径（{variant:?}）: {after:?}"
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    impl Drop for RegistryProbeFixture {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    /// Uninstall 分支：DisplayName 命中档位匹配、DisplayIcon 指向自定义目录 exe
    /// （带 `,0` 图标索引形态）。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_probe_resolves_custom_dir_uninstall_entry() {
        if !reg_exe_usable() {
            eprintln!("skip: reg.exe 不可用（受限环境），本组用例依赖真实注册表");
            return;
        }
        let _guard = REGISTRY_PROBE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = RegistryProbeFixture::new("uninstall");
        let exe = fx.stub_exe(&fx.dir, "WorkBuddy.exe");
        let key = format!(
            r"{TEST_UNINSTALL_ROOT}\wb-switch-probe-uninstall-{}",
            std::process::id()
        );
        fx.write_uninstall(&key, "WorkBuddy", &format!("\"{}\",0", exe.display()));

        let cands = probe_candidates_for_test(WbVariant::Cn);
        assert!(
            cands.iter().any(|p| p == &exe),
            "Uninstall DisplayIcon 未解析出自定义目录 exe（期望 {}）: 候选={cands:?}",
            exe.display()
        );

        fx.cleanup_and_verify(&[WbVariant::Cn]);
    }

    /// App Paths 分支：默认值指向自定义目录 exe。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_probe_resolves_custom_dir_app_paths_entry() {
        if !reg_exe_usable() {
            eprintln!("skip: reg.exe 不可用（受限环境），本组用例依赖真实注册表");
            return;
        }
        let _guard = REGISTRY_PROBE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = RegistryProbeFixture::new("app-paths");
        let exe = fx.stub_exe(&fx.dir, "WorkBuddy.exe");
        fx.write_app_paths("WorkBuddy.exe", &exe.to_string_lossy());

        let cands = probe_candidates_for_test(WbVariant::Cn);
        assert!(
            cands.iter().any(|p| p == &exe),
            "App Paths 默认值未解析出自定义目录 exe（期望 {}）: 候选={cands:?}",
            exe.display()
        );

        fx.cleanup_and_verify(&[WbVariant::Cn]);
    }

    /// 档位隔离：CN/AI 合成项并存时互不串档。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_probe_isolates_variants() {
        if !reg_exe_usable() {
            eprintln!("skip: reg.exe 不可用（受限环境），本组用例依赖真实注册表");
            return;
        }
        let _guard = REGISTRY_PROBE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = RegistryProbeFixture::new("variants");
        let cn_dir = fx.subdir("cn");
        let ai_dir = fx.subdir("ai");
        let cn_exe = fx.stub_exe(&cn_dir, "WorkBuddy.exe");
        let ai_exe = fx.stub_exe(&ai_dir, "WorkBuddyAI.exe");

        let pid = std::process::id();
        fx.write_uninstall(
            &format!(r"{TEST_UNINSTALL_ROOT}\wb-switch-probe-cn-{pid}"),
            "WorkBuddy",
            &format!("\"{}\",0", cn_exe.display()),
        );
        fx.write_uninstall(
            &format!(r"{TEST_UNINSTALL_ROOT}\wb-switch-probe-ai-{pid}"),
            "WorkBuddyAI",
            &format!("\"{}\",0", ai_exe.display()),
        );
        fx.write_app_paths("WorkBuddyAI.exe", &ai_exe.to_string_lossy());

        let cn = probe_candidates_for_test(WbVariant::Cn);
        assert!(
            cn.iter().any(|p| p == &cn_exe),
            "CN 未解析出自定义目录 exe: 候选={cn:?}"
        );
        assert!(
            !cn.iter().any(|p| p.starts_with(&ai_dir)),
            "CN 档位串到国际版合成目录: 候选={cn:?}"
        );

        let ai = probe_candidates_for_test(WbVariant::Ai);
        assert!(
            ai.iter().any(|p| p == &ai_exe),
            "AI 未解析出自定义目录 exe: 候选={ai:?}"
        );
        assert!(
            !ai.iter().any(|p| p.starts_with(&cn_dir)),
            "AI 档位串到国内版合成目录: 候选={ai:?}"
        );

        fx.cleanup_and_verify(&WbVariant::ALL);
    }

    /// 自排除：指向 workbuddy-switch.exe 的条目不得被命中。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_registry_probe_excludes_self_entries() {
        if !reg_exe_usable() {
            eprintln!("skip: reg.exe 不可用（受限环境），本组用例依赖真实注册表");
            return;
        }
        let _guard = REGISTRY_PROBE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut fx = RegistryProbeFixture::new("self");
        let self_exe = fx.stub_exe(&fx.dir, "workbuddy-switch.exe");
        let real_exe = fx.stub_exe(&fx.dir, "WorkBuddy.exe");

        let pid = std::process::id();
        // DisplayName 故意写成档位名：确保条目被探测脚本输出，由解析层的自排除拦截。
        fx.write_uninstall(
            &format!(r"{TEST_UNINSTALL_ROOT}\wb-switch-probe-self-{pid}"),
            "WorkBuddy",
            &self_exe.to_string_lossy(),
        );
        fx.write_uninstall(
            &format!(r"{TEST_UNINSTALL_ROOT}\wb-switch-probe-real-{pid}"),
            "WorkBuddy",
            &real_exe.to_string_lossy(),
        );

        let cn = probe_candidates_for_test(WbVariant::Cn);
        assert!(
            cn.iter().any(|p| p == &real_exe),
            "对照组条目未被命中，无法证明探测链路工作: 候选={cn:?}"
        );
        assert!(
            !cn.iter().any(|p| p == &self_exe),
            "自排除失效，命中 workbuddy-switch.exe: 候选={cn:?}"
        );

        fx.cleanup_and_verify(&[WbVariant::Cn]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_parse_ps_row_extracts_pid_and_args() {
        assert_eq!(
            parse_ps_row("  1234 /Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --foo"),
            Some((
                1234,
                "/Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --foo".to_string()
            ))
        );
        assert_eq!(
            parse_ps_row("4321  /usr/bin/swiftc"),
            Some((4321, "/usr/bin/swiftc".to_string()))
        );
        assert_eq!(parse_ps_row(""), None);
        assert_eq!(parse_ps_row("   "), None);
        assert_eq!(parse_ps_row("1235"), None); // 无 args
        assert_eq!(parse_ps_row("not-a-pid /x"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_pattern_fallback_selection() {
        // 主进程层：解析到路径 → 只用该路径的 Contents/MacOS；失败 → 字面量变体
        assert_eq!(
            macos_main_patterns(None, WbVariant::Cn),
            vec!["WorkBuddy.app/Contents/MacOS".to_string()]
        );
        assert_eq!(
            macos_main_patterns(None, WbVariant::Ai),
            vec!["WorkBuddy AI.app/Contents/MacOS".to_string()]
        );
        assert_eq!(
            macos_main_patterns(
                Some(Path::new("/Applications/WorkBuddy.app")),
                WbVariant::Cn
            ),
            vec!["/Applications/WorkBuddy.app/Contents/MacOS".to_string()]
        );

        // 包内层：解析到路径 → 只用完整路径；失败 → 字面量 + 全小写变体
        assert_eq!(
            macos_bundle_patterns(None, WbVariant::Cn),
            vec!["WorkBuddy.app".to_string(), "workbuddy.app".to_string()]
        );
        assert_eq!(
            macos_bundle_patterns(None, WbVariant::Ai),
            vec![
                "WorkBuddy AI.app".to_string(),
                "workbuddy ai.app".to_string()
            ]
        );
        assert_eq!(
            macos_bundle_patterns(
                Some(Path::new("/Applications/WorkBuddy.app")),
                WbVariant::Cn
            ),
            vec!["/Applications/WorkBuddy.app".to_string()]
        );
    }

    /// 两档位模式串必须互斥：跨档位命中会误杀另一版客户端。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_patterns_never_cross_match() {
        let cn_patterns = macos_main_patterns(None, WbVariant::Cn);
        let cn_bundle = macos_bundle_patterns(None, WbVariant::Cn);
        let ai_patterns = macos_main_patterns(None, WbVariant::Ai);
        let ai_bundle = macos_bundle_patterns(None, WbVariant::Ai);

        let cn_args = "/Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --foo";
        let ai_args = "/Applications/WorkBuddy AI.app/Contents/MacOS/WorkBuddy AI --foo";
        assert!(cn_patterns.iter().any(|p| cn_args.contains(p.as_str())));
        assert!(cn_bundle.iter().any(|p| cn_args.contains(p.as_str())));
        assert!(
            !ai_patterns.iter().any(|p| cn_args.contains(p.as_str())),
            "国内版进程不得命中国际版主进程模式"
        );
        assert!(
            !ai_bundle.iter().any(|p| cn_args.contains(p.as_str())),
            "国内版进程不得命中国际版包内模式"
        );

        assert!(ai_patterns.iter().any(|p| ai_args.contains(p.as_str())));
        assert!(ai_bundle.iter().any(|p| ai_args.contains(p.as_str())));
        assert!(
            !cn_patterns.iter().any(|p| ai_args.contains(p.as_str())),
            "国际版进程不得命中国内版主进程模式"
        );
        assert!(
            !cn_bundle.iter().any(|p| ai_args.contains(p.as_str())),
            "国际版进程不得命中国内版包内模式"
        );

        let ide_args = "/Applications/CodeBuddy.app/Contents/MacOS/CodeBuddy";
        assert!(
            !cn_patterns.iter().any(|p| ide_args.contains(p.as_str())),
            "国际 CodeBuddy IDE 不得命中国内版 WorkBuddy 主进程模式"
        );
        assert!(
            !cn_bundle.iter().any(|p| ide_args.contains(p.as_str())),
            "国际 CodeBuddy IDE 不得命中国内版 WorkBuddy 包内模式"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ps_filter_matches_case_sensitively_and_excludes_self() {
        let self_pid = std::process::id();
        // 5002 用小写目录：pgrep -f 大小写不敏感会命中，这里必须不命中。
        // 5003 全大写引用：旧的 pgrep -f 不敏感匹配的典型反例，这里必须不命中。
        // 5005 args 含 wb-switch：非自身 pid 也按自排除规则剔除。
        let stdout = format!(
            "{self_pid} /Applications/workbuddy-switch.app/Contents/MacOS/wb-switch\n\
             5001 /Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --foo\n\
             5002 /Applications/workbuddy.app/Contents/MacOS/WorkBuddy\n\
             5003 /bin/zsh -c 'echo WORKBUDDY.APP/CONTENTS/MACOS mention'\n\
             5004 /Applications/CodeBuddy.app/Contents/MacOS/CodeBuddy\n\
             5005 /opt/tool/wb-switch/helper run\n"
        );
        let patterns = macos_main_patterns(None, WbVariant::Cn);
        let kept = filter_ps_rows(&stdout, &patterns, self_pid);
        let pids: Vec<u32> = kept.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(pids, vec![5001]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_filter_keeps_bundle_daemons_and_drops_self() {
        let self_pid = std::process::id();
        // 包内任意进程：主进程 + Contents/Resources 下守护 + 引用 bundle 的自家进程。
        // 5012 用小写目录名（对应字面量全小写变体）。5014 是无关 .app，不误杀。
        let stdout = format!(
            "{self_pid} /Applications/workbuddy-switch.app/Contents/MacOS/workbuddy-switch\n\
             5011 /Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/cli/vendor/sandbox/5.5.5/sandbox-center --config x\n\
             5012 /Applications/workbuddy.app/Contents/Resources/.../sandbox-center\n\
             5013 node ~/.workbuddy/binaries/cliguard-daemon --app_bundle /Applications/WorkBuddy.app\n\
             5014 /Applications/SomeOther.app/Contents/MacOS/SomeOther\n"
        );
        let patterns = macos_bundle_patterns(None, WbVariant::Cn);
        let kept = filter_ps_rows(&stdout, &patterns, self_pid);
        let pids: Vec<u32> = kept.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(pids, vec![5011, 5012, 5013]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_extract_app_bundle_from_args() {
        assert_eq!(
            extract_app_bundle_from_args(
                "/Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy --foo"
            ),
            Some(PathBuf::from("/Applications/WorkBuddy.app"))
        );
        assert_eq!(
            extract_app_bundle_from_args("/Applications/CodeBuddy.app/Contents/MacOS/CodeBuddy"),
            Some(PathBuf::from("/Applications/CodeBuddy.app"))
        );
        assert_eq!(extract_app_bundle_from_args("/usr/bin/ssh host"), None);
        assert_eq!(extract_app_bundle_from_args(""), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_app_bundle_candidates_order() {
        let cands = app_bundle_candidates(Path::new("/Users/tester"), WbVariant::Cn);
        let s: Vec<String> = cands
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            vec![
                "/Applications/WorkBuddy.app".to_string(),
                "/Users/tester/Applications/WorkBuddy.app".to_string(),
            ]
        );

        let ai = app_bundle_candidates(Path::new("/Users/tester"), WbVariant::Ai);
        let s: Vec<String> = ai
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            vec![
                "/Applications/WorkBuddy AI.app".to_string(),
                "/Users/tester/Applications/WorkBuddy AI.app".to_string(),
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_is_app_bundle_requires_dir_with_info_plist() {
        let dir = std::env::temp_dir().join(format!(
            "wb-switch-app-bundle-test-{}",
            uuid::Uuid::new_v4()
        ));
        let app = dir.join("WorkBuddy.app");
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(app.join("Contents").join("Info.plist"), "<plist/>").unwrap();
        assert!(is_app_bundle(&app));

        let contents = app.join("Contents");
        assert!(!is_app_bundle(&contents)); // Contents 不是 bundle 根

        let plain = dir.join("plain-dir");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!is_app_bundle(&plain)); // 无 Info.plist

        assert!(!is_app_bundle(&dir.join("missing.app"))); // 不存在
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 注入的 tasklist CSV：`Image Name,PID,...`
    const SNAPSHOT_CSV: &str = "\
\"WorkBuddy.exe\",\"4242\",\"Console\",\"1\",\"120,000 K\"
\"chrome.exe\",\"4243\",\"Console\",\"1\",\"80,000 K\"
\"WorkBuddy.exe\",\"9999\",\"Console\",\"1\",\"120,000 K\"
";

    fn snapshot(rows: &[u32]) -> HashSet<u32> {
        rows.iter().copied().collect()
    }

    /// B9：同一 PID 但映像名是 `chrome.exe`（PID 被复用）不算存活。
    #[test]
    fn alive_pids_reject_reused_pid_with_foreign_image_name() {
        let rows = parse_tasklist_csv(SNAPSHOT_CSV);
        let alive = alive_snapshot_pids(&rows, &snapshot(&[4243]), |row| {
            is_workbuddy_image_name(&row.name, WbVariant::Cn)
        });
        assert_eq!(alive, Vec::<u32>::new(), "PID 复用后不能判 WorkBuddy 还活着");
    }

    /// 快照外的 WorkBuddy 进程（表里有、但不在本次快照里）不得计入。
    #[test]
    fn alive_pids_ignore_workbuddy_rows_outside_the_snapshot() {
        let rows = parse_tasklist_csv(SNAPSHOT_CSV);
        let alive = alive_snapshot_pids(&rows, &snapshot(&[4242, 4243]), |row| {
            is_workbuddy_image_name(&row.name, WbVariant::Cn)
        });
        assert_eq!(alive, vec![4242], "9999 不在快照里，不得报存活");
    }

    /// B7：快照为空时不发任何查询，立即返回空结论。
    #[test]
    fn wait_pids_gone_skips_query_when_snapshot_is_empty() {
        let calls = std::cell::Cell::new(0);
        let outcome = wait_pids_gone(&[], Duration::from_secs(5), &|| {
            calls.set(calls.get() + 1);
            Ok(Vec::new())
        });
        assert_eq!(outcome, WaitOutcome::default());
        assert_eq!(calls.get(), 0, "空快照不得触发 tasklist 查询");
    }

    /// 一轮只发一次查询：超时为 0 时首轮观测到存活即返回。
    #[test]
    fn wait_pids_gone_queries_once_per_round() {
        let calls = std::cell::Cell::new(0);
        let outcome = wait_pids_gone(&[4242], Duration::ZERO, &|| {
            calls.set(calls.get() + 1);
            Ok(vec![4242])
        });
        assert_eq!(calls.get(), 1, "一轮只能发一次全表查询");
        assert_eq!(outcome.alive, vec![4242]);
        assert!(outcome.unobservable.is_empty());
    }

    /// A8/B8：查询连续两次失败 → 计入 unobservable、不当存活、文案含「无法确认」。
    #[test]
    fn wait_pids_gone_reports_unobservable_after_two_failures() {
        let calls = std::cell::Cell::new(0);
        let outcome = wait_pids_gone(&[4242, 4243], Duration::from_secs(5), &|| {
            calls.set(calls.get() + 1);
            Err("tasklist 查询超时或无法启动".to_string())
        });
        assert_eq!(calls.get(), 2, "失败必须重试一次");
        assert_eq!(outcome, WaitOutcome {
            alive: Vec::new(),
            unobservable: vec![4242, 4243],
        });

        let message = close_failure_message(&outcome, &[]);
        assert!(message.contains("无法确认进程状态"), "{message}");
        assert!(!message.contains("顽固"), "查不清不得判顽固：{message}");
        assert!(!message.contains("权限"), "查不清不是权限问题：{message}");
    }

    /// 首次失败后重试成功 → 按期返回存活，不误报 unobservable。
    #[test]
    fn wait_pids_gone_recovers_after_one_failed_query() {
        let calls = std::cell::Cell::new(0);
        let outcome = wait_pids_gone(&[4242], Duration::ZERO, &|| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                return Err("tasklist 查询超时或无法启动".to_string());
            }
            Ok(vec![4242])
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(outcome.alive, vec![4242]);
        assert!(outcome.unobservable.is_empty());
    }

    fn kill_failure(pid: u32, exit_code: i32, stderr: &str) -> KillFailure {
        KillFailure {
            pid,
            exit_code: Some(exit_code),
            stderr_tail: stderr.to_string(),
        }
    }

    /// B10：taskkill 退出码非 0 且 stderr 含「拒绝访问」→ 文案含「权限」，且不判顽固。
    #[test]
    fn close_failure_message_names_permission_when_taskkill_is_denied() {
        let outcome = WaitOutcome {
            alive: vec![4242],
            unobservable: Vec::new(),
        };
        let failures = vec![kill_failure(4242, 1, "错误: 拒绝访问。")];
        let message = close_failure_message(&outcome, &failures);
        assert!(message.contains("权限"), "{message}");
        assert!(message.contains("4242"), "{message}");
        assert!(message.contains("拒绝访问"), "stderr 尾巴必须保留：{message}");
    }

    /// 英文 Windows 的「Access is denied」同样归为权限问题。
    #[test]
    fn close_failure_message_names_permission_for_english_stderr() {
        let outcome = WaitOutcome {
            alive: vec![4242],
            unobservable: Vec::new(),
        };
        let failures = vec![kill_failure(4242, 128, "ERROR: Access is denied.")];
        assert!(close_failure_message(&outcome, &failures).contains("权限"));
    }

    /// 退出码 0 但 PID 仍在 → 措辞是「顽固」，不得误称权限问题。
    #[test]
    fn close_failure_message_calls_stubborn_process_stubborn() {
        let outcome = WaitOutcome {
            alive: vec![4242],
            unobservable: Vec::new(),
        };
        let message = close_failure_message(&outcome, &[]);
        assert!(message.contains("顽固"), "{message}");
        assert!(!message.contains("权限"), "没有权限证据不得提权限：{message}");
    }
}
