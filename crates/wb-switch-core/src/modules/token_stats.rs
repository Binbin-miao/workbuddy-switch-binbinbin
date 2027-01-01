//! 本地 WorkBuddy / WorkBuddy 国际版 / CodeBuddy CLI / CodeBuddy IDE Token 统计。
//!
//! 这个模块是统计数据的唯一归属：日志只在这里解码、去重和按时间聚合，
//! Tauri 与 HTTP 层只负责转发结果。响应只包含聚合数字和脱敏标识，不返回
//! 消息正文、arguments 或认证信息。
//!
//! CodeBuddy IDE 不写 JSONL，用量在 `CodeBuddyExtension/Data/**/history/**/index.json`
//! 的 `requests[].usage` 中；消息正文文件（`messages/`）不会被扫描。
//!
//! 国内版与国际版**分开统计**（`workbuddy` / `workbuddy-ai` 两个 source），
//! 不合并：两档位是不同账号体系，混算会让用量无法归因。

use chrono::{Datelike, Local, Timelike};
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::modules::model_relay::models_json::loopback_model_ids;
use crate::modules::variant::WbVariant;

/// 明细中最多返回的请求条数（响应窗口）。
const REQUEST_WINDOW: usize = 500;
/// 扫描期间明细缓存的内存硬上限；达到该值后立即裁剪到 `REQUEST_WINDOW`，
/// 使峰值内存恒定，不随历史总量增长。
const REQUEST_COLLECT_LIMIT: usize = 4_000;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
struct Usage {
    input: u64,
    output: u64,
    read: u64,
    write: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Totals {
    usage: Usage,
    records: u64,
}

#[derive(Clone, Debug)]
struct SessionTotals {
    key: String,
    title: Option<String>,
    project: String,
    session_id: String,
    totals: Totals,
}

/// 展示总量：`input` 已包含 cache reads，因此只追加 output 与 cache write，
/// 避免把缓存命中重复计入。聚合与请求明细共用这一口径。
fn usage_total(usage: Usage) -> u64 {
    usage
        .input
        .saturating_add(usage.output)
        .saturating_add(usage.write)
}

impl Totals {
    fn add(&mut self, usage: Usage) {
        self.usage.input = self.usage.input.saturating_add(usage.input);
        self.usage.output = self.usage.output.saturating_add(usage.output);
        self.usage.read = self.usage.read.saturating_add(usage.read);
        self.usage.write = self.usage.write.saturating_add(usage.write);
        self.records = self.records.saturating_add(1);
    }

    /// 合并另一个累计量（子 agent 用量并进父会话那一行时用）。
    fn merge(&mut self, other: &Totals) {
        self.usage.input = self.usage.input.saturating_add(other.usage.input);
        self.usage.output = self.usage.output.saturating_add(other.usage.output);
        self.usage.read = self.usage.read.saturating_add(other.usage.read);
        self.usage.write = self.usage.write.saturating_add(other.usage.write);
        self.records = self.records.saturating_add(other.records);
    }

    fn value(&self) -> Value {
        let cache_hit_rate =
            (self.usage.input > 0).then(|| self.usage.read as f64 / self.usage.input as f64);
        // `input` already includes cache reads; expose the same headline total
        // used by the dashboard without double-counting the cached portion.
        let total = usage_total(self.usage);
        json!({
            "total": total,
            "input": self.usage.input,
            "output": self.usage.output,
            "cacheRead": self.usage.read,
            "cacheWrite": self.usage.write,
            "uncachedInput": self.usage.input.saturating_sub(self.usage.read),
            "records": self.records,
            "cacheHitRate": cache_hit_rate,
        })
    }
}

/// 一次模型调用的明细行。只携带脱敏标识与 token 数字：不含消息正文、
/// 工具参数、绝对路径或认证信息。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RequestRow {
    timestamp: i64,
    model: String,
    project: String,
    session_id: String,
    title: Option<String>,
    usage: Usage,
    /// 思考过程 token 数（`output` 的子集），仅用于拆分「思考 / 回复」。
    thinking: u64,
}

impl RequestRow {
    fn value(&self) -> Value {
        json!({
            "timestamp": self.timestamp,
            "model": self.model,
            "project": self.project,
            "sessionId": self.session_id,
            "title": self.title,
            "input": self.usage.input,
            "output": self.usage.output,
            "cacheRead": self.usage.read,
            "cacheWrite": self.usage.write,
            // 与 `Totals::value()` 同一口径：input 已含 cacheRead，
            // 未命中部分即两者之差，下溢时饱和为 0。
            "uncachedInput": self.usage.input.saturating_sub(self.usage.read),
            // 回复内容 = max(0, output - thinking) 由前端做，这里只给原始计数；
            // 实测存在 thinking > output 的异常记录，故前端必须饱和减。
            "thinking": self.thinking,
            "total": usage_total(self.usage),
        })
    }
}

/// Read a non-negative integer from a JSON number or string.
fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n as u64)
        })
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
}

fn field(object: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(number))
}

fn positive_field(object: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(number).filter(|value| *value > 0))
}

fn cached_input_field(object: &Map<String, Value>) -> u64 {
    // Providers have emitted both flat aliases and OpenAI-compatible nested
    // details. Prefer a positive flat alias so a stale `cache_read...: 0`
    // field cannot hide a populated `prompt_cache_hit_tokens` value.
    positive_field(
        object,
        &[
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "prompt_cache_hit_tokens",
            "cached_tokens",
        ],
    )
    .or_else(|| {
        object
            .get("prompt_tokens_details")
            .and_then(Value::as_object)
            .and_then(|details| positive_field(details, &["cached_tokens"]))
    })
    .or_else(|| {
        object
            .get("inputTokensDetails")
            .and_then(Value::as_array)
            .and_then(|details| {
                details.iter().find_map(|detail| {
                    detail
                        .as_object()
                        .and_then(|detail| positive_field(detail, &["cached_tokens"]))
                })
            })
    })
    .unwrap_or(0)
}

const CACHE_WRITE_KEYS: &[&str] = &[
    "cache_write_input_tokens",
    "cacheWriteInputTokens",
    "cache_creation_input_tokens",
    "prompt_cache_write_tokens",
];

fn usage_fields(object: &Map<String, Value>) -> Usage {
    Usage {
        input: field(object, &["input_tokens", "inputTokens", "prompt_tokens"]).unwrap_or(0),
        output: field(
            object,
            &["output_tokens", "outputTokens", "completion_tokens"],
        )
        .unwrap_or(0),
        read: cached_input_field(object),
        write: positive_field(object, CACHE_WRITE_KEYS).unwrap_or(0),
    }
}

fn usage_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value?.as_object().filter(|object| {
        // Input is the required anchor for a usage record. It may legitimately
        // be zero (for example a provider reports output-only retries), so do
        // not use `input > 0` as the validity check.
        field(object, &["input_tokens", "inputTokens", "prompt_tokens"]).is_some()
    })
}

/// Decode one record. Usage precedence is message.usage > providerData.usage >
/// top-level usage. Cache-write metadata may only exist on a non-selected
/// usage object or rawUsage, so those objects are consulted without counting
/// their input/output again.
fn usage(value: &Value) -> Option<Usage> {
    let provider = value.get("providerData");
    let candidates = [
        value
            .get("message")
            .and_then(|message| message.get("usage")),
        provider.and_then(|data| data.get("usage")),
        value.get("usage"),
    ];
    let selected = candidates.iter().copied().find_map(usage_object)?;
    let mut result = usage_fields(selected);

    if result.write == 0 {
        result.write = candidates
            .iter()
            .copied()
            .filter_map(|candidate| candidate.and_then(Value::as_object))
            .chain(
                provider
                    .and_then(|data| data.get("rawUsage"))
                    .and_then(Value::as_object),
            )
            .find_map(|object| positive_field(object, CACHE_WRITE_KEYS))
            .unwrap_or(0);
    }

    // prompt_cache_miss_tokens is deliberately not a write alias: current
    // WorkBuddy/CodeBuddy logs use it for newly computed (uncached) input,
    // while their explicit cache-write fields may legitimately remain zero.

    Some(result)
}

fn timestamp(value: &Value) -> Option<i64> {
    value
        .get("timestamp")
        .or_else(|| value.get("ts"))
        .and_then(|timestamp| {
            timestamp
                .as_i64()
                .or_else(|| timestamp.as_u64().and_then(|n| i64::try_from(n).ok()))
                .or_else(|| timestamp.as_str()?.trim().parse::<i64>().ok())
        })
}

fn date(value: &Value) -> Option<String> {
    let timestamp = timestamp(value)?;
    chrono::DateTime::from_timestamp_millis(timestamp)
        .map(|date| date.with_timezone(&Local).format("%Y-%m-%d").to_string())
}

fn hour(value: &Value) -> Option<String> {
    let timestamp = timestamp(value)?;
    chrono::DateTime::from_timestamp_millis(timestamp).map(|date| {
        let local = date.with_timezone(&Local);
        format!(
            "{}-{}",
            local.weekday().num_days_from_monday(),
            local.hour()
        )
    })
}

fn model(value: &Value) -> String {
    value
        .get("providerData")
        .and_then(|data| data.get("model"))
        .or_else(|| value.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("未知模型")
        .to_string()
}

/// 经本机「接口转换」的自定义模型请求标识：`providerData.requestModelId` 形如
/// `custom-local:<models.json id>` 时返回 `<id>`。普通第三方自定义模型（不带前缀）
/// 以及官方模型返回 `None`。
fn relay_loopback_model_id(value: &Value) -> Option<&str> {
    value
        .get("providerData")
        .and_then(|data| data.get("requestModelId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|raw| raw.strip_prefix("custom-local:"))
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// 思考过程 token 数：优先 `providerData.rawUsage.completion_thinking_tokens`，
/// 回退到 OpenAI 形状的 `completion_tokens_details.reasoning_tokens`，都没有则为 0。
///
/// 只读取计数字段：`providerData.reasoning` 是思考**正文**，属隐私红线，
/// 任何情况下都不得读取或返回。
fn thinking(value: &Value) -> u64 {
    let Some(raw_usage) = value
        .get("providerData")
        .and_then(|data| data.get("rawUsage"))
        .and_then(Value::as_object)
    else {
        return 0;
    };
    field(raw_usage, &["completion_thinking_tokens"])
        .or_else(|| {
            raw_usage
                .get("completion_tokens_details")
                .and_then(Value::as_object)
                .and_then(|details| field(details, &["reasoning_tokens"]))
        })
        .unwrap_or(0)
}

/// 扫描到一个待解析的 jsonl 文件。
///
/// `session_id` 为 `Some` 表示这是子 agent 日志（路径在 `{主会话id}/subagents/` 下）：
/// 文件名是 `agent-<uuid>`，没有独立会话身份，用量归到父会话那一行。
///
/// 归并的前提是**用量不重复**：实测 5 组会话，父正文与子 agent 文件里完全相同的
/// usage 记录 0 条——子 agent 的 input/output 是父会话之外的真实消耗。早先这里
/// 直接跳过 `subagents` 目录，理由是「重复父会话上下文」；重复的是提示词上下文，
/// 不是用量记录。
struct ScannedFile {
    path: PathBuf,
    session_id: Option<String>,
}

fn files(root: &Path, output: &mut Vec<ScannedFile>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut collected: Vec<ScannedFile> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("jsonl") {
            collected.push(ScannedFile {
                path,
                session_id: None,
            });
        }
    }
    // Windows 上几千个工程目录逐个 read_dir 是统计预枚举的大头：顶层子目录按线程并行遍历。
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(subdirs.len());
    if workers <= 1 {
        for dir in &subdirs {
            walk_jsonl(dir, None, &mut collected);
        }
    } else {
        let results: std::sync::Mutex<Vec<Vec<ScannedFile>>> = std::sync::Mutex::new(Vec::new());
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let position = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(dir) = subdirs.get(position) else {
                        break;
                    };
                    let mut local = Vec::new();
                    walk_jsonl(dir, None, &mut local);
                    results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(local);
                });
            }
        });
        for local in results
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            collected.extend(local);
        }
    }
    // 稳定顺序：mtime 并列时按路径决出先后（旧实现依赖 readdir 顺序，无法复现）。
    collected.sort_by(|left, right| left.path.cmp(&right.path));
    output.extend(collected);
}

fn walk_jsonl(dir: &Path, session_id: Option<&str>, output: &mut Vec<ScannedFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // 进入 subagents 时把当前目录名（即主会话 id）固定成归属会话，
            // 其下再深的子目录一律继承，避免多层嵌套时丢失归属。
            let nested = path.file_name().and_then(|name| name.to_str()) == Some("subagents");
            let child_session = if nested {
                dir.file_name().and_then(|name| name.to_str())
            } else {
                session_id
            };
            walk_jsonl(&path, child_session, output);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("jsonl") {
            output.push(ScannedFile {
                path,
                session_id: session_id.map(str::to_string),
            });
        }
    }
}

fn project_name(root: &Path, file: &Path) -> String {
    let name = file
        .strip_prefix(root)
        .ok()
        .and_then(|relative| relative.components().next())
        .and_then(|component| component.as_os_str().to_str())
        .filter(|name| !name.is_empty() && !name.ends_with(".jsonl"));
    match name {
        // Product directories commonly encode the complete absolute path.
        // Returning that would leak a user name and parent directories.
        Some(name) if !name.starts_with("Users-") && !name.starts_with("home-") => name.to_string(),
        _ => "未知项目".to_string(),
    }
}

fn record_project(value: &Value, fallback: &str) -> String {
    value
        .get("cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 120)
        .unwrap_or(fallback)
        .to_string()
}

fn non_empty_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn groups(groups: HashMap<String, Totals>) -> Vec<Value> {
    let mut values: Vec<_> = groups
        .into_iter()
        .map(|(key, totals)| {
            let mut value = totals.value();
            value["key"] = json!(key);
            value
        })
        .collect();
    values.sort_by_key(|right| std::cmp::Reverse(total_value(right)));
    values
}

fn session_groups(sessions: Vec<SessionTotals>) -> Vec<Value> {
    let mut values: Vec<_> = sessions
        .into_iter()
        .map(|session| {
            let mut value = session.totals.value();
            value["key"] = json!(session.key);
            value["title"] = json!(session.title);
            value["project"] = json!(session.project);
            value["sessionId"] = json!(session.session_id);
            value
        })
        .collect();
    values.sort_by_key(|right| std::cmp::Reverse(total_value(right)));
    values
}

fn total_value(value: &Value) -> u64 {
    value
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            value
                .get("input")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_add(value.get("output").and_then(Value::as_u64).unwrap_or(0))
                .saturating_add(value.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0))
        })
}

#[derive(Default)]
struct SourceCollector {
    total: Totals,
    models: HashMap<String, Totals>,
    projects: HashMap<String, Totals>,
    sessions: Vec<SessionTotals>,
    daily: HashMap<String, Totals>,
    daily_by_model: HashMap<String, HashMap<String, Totals>>,
    hours: HashMap<String, Totals>,
    parse_errors: u64,
    /// 经本机「接口转换」的自定义模型记录：只在本来源剔除并计数，
    /// 避免与 `local-relay` 来源对同一请求重复统计。
    relay_excluded_requests: u64,
    relay_excluded_tokens: u64,
    coverage_start_at: Option<i64>,
    coverage_end_at: Option<i64>,
    session_key_counts: HashMap<String, usize>,
    /// 子 agent 用量按 `(项目, 父会话 id)` 暂存，读完所有文件后再并入父会话那一行。
    sidecar_totals: HashMap<(String, String), Totals>,
    requests: Vec<RequestRow>,
    collect_requests: bool,
}

impl SourceCollector {
    fn note_parse_error(&mut self) {
        self.parse_errors = self.parse_errors.saturating_add(1);
    }

    fn note_relay_excluded(&mut self, tokens: u64) {
        self.relay_excluded_requests = self.relay_excluded_requests.saturating_add(1);
        self.relay_excluded_tokens = self.relay_excluded_tokens.saturating_add(tokens);
    }

    /// Append one request row. Once the in-memory hard limit is exceeded, keep
    /// only the newest window: the sort is stable, so rows sharing a timestamp
    /// keep their collection order and the oldest rows are dropped.
    fn push_request(&mut self, row: RequestRow) {
        if !self.collect_requests {
            return;
        }
        self.requests.push(row);
        if self.requests.len() > REQUEST_COLLECT_LIMIT {
            self.requests
                .sort_by_key(|row| std::cmp::Reverse(row.timestamp));
            self.requests.truncate(REQUEST_WINDOW);
        }
    }

    fn add(&mut self, usage: Usage, value: &Value, project: &str) {
        self.total.add(usage);
        let model_name = model(value);
        self.models
            .entry(model_name.clone())
            .or_default()
            .add(usage);
        self.projects
            .entry(project.to_string())
            .or_default()
            .add(usage);
        if let Some(day) = date(value) {
            self.daily.entry(day.clone()).or_default().add(usage);
            self.daily_by_model
                .entry(model_name)
                .or_default()
                .entry(day)
                .or_default()
                .add(usage);
        }
        if let Some(hour) = hour(value) {
            self.hours.entry(hour).or_default().add(usage);
        }
        if let Some(timestamp) = timestamp(value) {
            self.coverage_start_at = Some(
                self.coverage_start_at
                    .map_or(timestamp, |current| current.min(timestamp)),
            );
            self.coverage_end_at = Some(
                self.coverage_end_at
                    .map_or(timestamp, |current| current.max(timestamp)),
            );
        }
    }

    fn push_session(
        &mut self,
        session_id: String,
        title: Option<String>,
        project: String,
        totals: Totals,
    ) {
        if totals.records == 0 {
            return;
        }
        let base_key = format!("{project} · {session_id}");
        let count = self.session_key_counts.entry(base_key.clone()).or_default();
        *count += 1;
        let key = if *count == 1 {
            base_key
        } else {
            format!("{base_key} · {}", *count)
        };
        self.sessions.push(SessionTotals {
            key,
            title,
            project,
            session_id,
            totals,
        });
    }

    /// 暂存一个子 agent 文件的用量。
    ///
    /// 不能当场并进父会话：文件按 mtime 排序，父正文可能还没读到，直接 push 会把
    /// 同一个会话拆成多行（还会被加上 `· 2` 后缀）。
    fn add_sidecar_totals(&mut self, project: &str, session_id: &str, totals: Totals) {
        if totals.records == 0 {
            return;
        }
        self.sidecar_totals
            .entry((project.to_string(), session_id.to_string()))
            .or_default()
            .merge(&totals);
    }

    /// 把子 agent 用量并进父会话那一行。
    ///
    /// 父正文缺失（源侧已清理）时单独成行——宁可多一行，也不能把这些消耗丢掉。
    fn attach_sidecar_totals(&mut self) {
        for ((project, session_id), totals) in std::mem::take(&mut self.sidecar_totals) {
            let existing = self
                .sessions
                .iter()
                .position(|session| session.project == project && session.session_id == session_id);
            match existing {
                Some(index) => self.sessions[index].totals.merge(&totals),
                None => self.push_session(session_id, None, project, totals),
            }
        }
    }

    fn into_value(
        mut self,
        name: &str,
        files_scanned: usize,
        availability: &'static str,
    ) -> Value {
        let daily_by_model = self
            .daily_by_model
            .into_iter()
            .map(|(model, points)| (model, Value::Array(groups(points))))
            .collect::<Map<String, Value>>();
        let mut value = json!({
            "source": name,
            "availability": availability,
            "summary": self.total.value(),
            "models": groups(self.models),
            "projects": groups(self.projects),
            "sessions": session_groups(self.sessions),
            "daily": groups(self.daily),
            "dailyByModel": daily_by_model,
            "hours": groups(self.hours),
            "filesScanned": files_scanned,
            "parseErrors": self.parse_errors,
            "relayExcluded": {
                "requests": self.relay_excluded_requests,
                "tokens": self.relay_excluded_tokens,
            },
            "coverageStartAt": self.coverage_start_at,
            "coverageEndAt": self.coverage_end_at,
        });
        // Only detail sources take the new key; every other source keeps its
        // previous response shape byte for byte.
        if self.collect_requests {
            self.requests
                .sort_by_key(|row| std::cmp::Reverse(row.timestamp));
            self.requests.truncate(REQUEST_WINDOW);
            value["requests"] = Value::Array(self.requests.iter().map(RequestRow::value).collect());
        }
        value
    }
}

/// 单根统计：转发到多根实现，供 CodeBuddy CLI 这类固定单根的数据源使用。
/// `detail` additionally keeps a bounded window of per-call request rows; both
/// outputs share the same decode, cutoff, dedupe, and subagent-attribution
/// pipeline so a detail row can never disagree with the aggregate totals.
/// 单根测试夹具：生产路径统一走 `source_from_roots`（要带跨源进度）。
#[cfg(test)]
fn source(root: PathBuf, name: &str, cutoff: Option<i64>, detail: bool) -> Value {
    source_with_relay_ids(root, name, cutoff, detail, &HashSet::new())
}

/// 单根测试夹具（可注入指向本机接口转换的模型 id 集）。
#[cfg(test)]
fn source_with_relay_ids(
    root: PathBuf,
    name: &str,
    cutoff: Option<i64>,
    detail: bool,
    relay_ids: &HashSet<String>,
) -> Value {
    let root_exists = root.is_dir();
    source_from_roots(
        std::slice::from_ref(&root),
        name,
        cutoff,
        detail,
        None,
        root_exists,
        relay_ids,
    )
}

/// 多根合并统计：同一档位下的多个 jsonl 根合并成**一个** source。
///
/// 国际版数据根与国内版不同构（实测无 `projects/`、只有 `sessions/`），因此按
/// 「存在的根」探测；一个都不存在时返回空集且不报错（前端显示空状态）。
/// `root_exists` 是「产品数据根是否存在」的现场快照：它区分「没装」（不存在的根
/// 被上游过滤，这里没有信息）与「装了但还没写过日志」。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn source_from_roots(
    roots: &[PathBuf],
    name: &str,
    cutoff: Option<i64>,
    detail: bool,
    scan: Option<&ScanProgress<'_>>,
    root_exists: bool,
    relay_ids: &HashSet<String>,
) -> Value {
    source_from_roots_with_cache(
        roots,
        name,
        cutoff,
        detail,
        scan,
        root_exists,
        relay_ids,
        None,
    )
}

/// 与 `source_from_roots` 相同，额外接受可选的持久化文件级缓存。
///
/// 缓存只在全量扫描（`cutoff == None`，桌面端 Token 统计页的默认请求）启用：
/// 未变化的文件直接复用上次的聚合结果，只为新增/变化的文件重读磁盘；
/// 有界范围扫描（days=7/30/90）仍走逐行流式路径，语义保持完全一致。
#[allow(clippy::too_many_arguments)]
fn source_from_roots_with_cache(
    roots: &[PathBuf],
    name: &str,
    cutoff: Option<i64>,
    detail: bool,
    scan: Option<&ScanProgress<'_>>,
    root_exists: bool,
    relay_ids: &HashSet<String>,
    cache: Option<&mut StatsCache>,
) -> Value {
    // 一次枚举顺手拿到 size/mtime：旧实现每个文件再各查一次 metadata。
    struct ListedFile {
        root: PathBuf,
        scanned: ScannedFile,
        size: u64,
        mtime_ms: i64,
        sort_key: u64,
    }
    let mut listed: Vec<ListedFile> = Vec::new();
    for root in roots {
        let mut found = Vec::new();
        files(root, &mut found);
        for scanned in found {
            let metadata = std::fs::metadata(&scanned.path).ok();
            let modified = metadata
                .as_ref()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis());
            let sort_key = modified.map(|ms| ms as u64).unwrap_or(u64::MAX);
            let mtime_ms = modified.map(|ms| ms as i64).unwrap_or(-1);
            let size = metadata.map(|metadata| metadata.len()).unwrap_or(0);
            listed.push(ListedFile {
                root: root.clone(),
                scanned,
                size,
                mtime_ms,
                sort_key,
            });
        }
    }
    // Copied/forked sessions replay the parent history (including usage
    // records with their original timestamps) into their own JSONL, so the
    // same request would otherwise be counted once per copy. Process files
    // oldest first and skip fingerprints already seen in an earlier file so
    // usage stays attributed to the original session.
    listed.sort_by_key(|file| file.sort_key);
    let file_count = listed.len();

    let mut collector = SourceCollector {
        collect_requests: detail,
        ..SourceCollector::default()
    };
    let mut seen: HashSet<u64> = HashSet::new();

    let Some(cache) = cache.filter(|_| cutoff.is_none()) else {
        for file in &listed {
            if let Some(scan) = scan {
                scan.advance();
            }
            collect_file_streaming(
                &mut collector,
                &file.root,
                &file.scanned,
                cutoff,
                relay_ids,
                &mut seen,
            );
        }
        return finish_source(collector, name, file_count, root_exists);
    };

    // 缓存路径：先取缓存命中的文件，未命中的按批次多线程解析，再按 mtime 顺序合并。
    // 命中文件的逐条记录也随缓存带出：跨文件重复（切号副本）时逐条判重并入，
    // 不再重读文件——历史重复副本多时也能保持秒级。
    const PARSE_BATCH: usize = 64;
    let mut cursor = 0usize;
    while cursor < listed.len() {
        let batch_end = (cursor + PARSE_BATCH).min(listed.len());
        let mut analyses: Vec<Option<FileAnalysis>> = Vec::with_capacity(batch_end - cursor);
        for file in &listed[cursor..batch_end] {
            let key = file.scanned.path.to_string_lossy().to_string();
            analyses.push(cache.lookup(&key, file.size, file.mtime_ms, detail));
        }
        let pending: Vec<usize> = (0..analyses.len())
            .filter(|index| analyses[*index].is_none())
            .collect();
        if !pending.is_empty() {
            let results: std::sync::Mutex<Vec<(usize, FileAnalysis)>> =
                std::sync::Mutex::new(Vec::new());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
                .min(pending.len());
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let position = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&slot) = pending.get(position) else {
                            break;
                        };
                        let file = &listed[cursor + slot];
                        let analysis = analyze_file(
                            &file.scanned.path,
                            &file.root,
                            &file.scanned,
                            detail,
                            relay_ids,
                        );
                        results
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((slot, analysis));
                    });
                }
            });
            for (slot, analysis) in results
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
            {
                let file = &listed[cursor + slot];
                // 读失败/中断的残缺分析不写缓存，下次扫描重试。
                if !analysis.unreadable {
                    let key = file.scanned.path.to_string_lossy().to_string();
                    cache.store(key, file.size, file.mtime_ms, detail, &analysis);
                }
                analyses[slot] = Some(analysis);
            }
        }
        for analysis in analyses {
            if let Some(scan) = scan {
                scan.advance();
            }
            let Some(analysis) = analysis else {
                continue;
            };
            let overlaps = analysis.records.iter().any(|record| {
                record
                    .0
                    .is_some_and(|fingerprint| seen.contains(&fingerprint))
            });
            if overlaps {
                // 切号副本等跨文件重复：逐条记录判重并入，归属保持给最旧的原始文件。
                collector.merge_analysis_overlapping(analysis, &mut seen);
            } else {
                for record in &analysis.records {
                    if let Some(fingerprint) = record.0 {
                        seen.insert(fingerprint);
                    }
                }
                collector.merge_analysis(analysis);
            }
        }
        cursor = batch_end;
    }
    finish_source(collector, name, file_count, root_exists)
}

fn finish_source(
    mut collector: SourceCollector,
    name: &str,
    files_scanned: usize,
    root_exists: bool,
) -> Value {
    collector.attach_sidecar_totals();
    let availability = availability_label(root_exists, files_scanned, collector.total.records);
    collector.into_value(name, files_scanned, availability)
}

/// 稳定 64 位指纹（FNV-1a）：等价于旧实现的 `(timestamp, input, output, read, write, model)` 元组键。
fn fingerprint_hash(ts: i64, usage: Usage, model_name: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    {
        let mut mix = |bytes: &[u8]| {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&ts.to_le_bytes());
        mix(&usage.input.to_le_bytes());
        mix(&usage.output.to_le_bytes());
        mix(&usage.read.to_le_bytes());
        mix(&usage.write.to_le_bytes());
        mix(model_name.as_bytes());
    }
    hash
}

/// 接口转换模型 id 集的稳定指纹：集合变化时缓存自动失效重解析（剔除规则变了）。
fn relay_ids_key(relay_ids: &HashSet<String>) -> u64 {
    let mut ids: Vec<&str> = relay_ids.iter().map(String::as_str).collect();
    ids.sort_unstable();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for id in ids {
        for byte in id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 本地时区下的 `(YYYY-MM-DD, 周几-小时)`，与旧 `date()` / `hour()` 口径一致。
fn day_and_hour(ts: i64) -> Option<(String, String)> {
    chrono::DateTime::from_timestamp_millis(ts).map(|date| {
        let local = date.with_timezone(&Local);
        (
            local.format("%Y-%m-%d").to_string(),
            format!(
                "{}-{}",
                local.weekday().num_days_from_monday(),
                local.hour()
            ),
        )
    })
}

/// 缓存用的紧凑记录：`(指纹, 时间戳, input, output, read, write, model_idx, project_idx, thinking)`。
/// 无时间戳的记录指纹为 `None`（不计入去重），时间戳也为 `None`。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CachedRecord(
    Option<u64>,
    Option<i64>,
    u64,
    u64,
    u64,
    u64,
    u32,
    u32,
    u64,
);

fn intern_name(pool: &mut HashMap<String, u32>, names: &mut Vec<String>, value: &str) -> u32 {
    if let Some(&index) = pool.get(value) {
        return index;
    }
    let index = names.len() as u32;
    names.push(value.to_string());
    pool.insert(value.to_string(), index);
    index
}

/// 单个 jsonl 文件的完整分析结果（不依赖全局已见集合，文件内自行去重），可整体序列化缓存。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileAnalysis {
    total: Totals,
    models: HashMap<String, Totals>,
    projects: HashMap<String, Totals>,
    daily: HashMap<String, Totals>,
    daily_by_model: HashMap<String, HashMap<String, Totals>>,
    hours: HashMap<String, Totals>,
    parse_errors: u64,
    relay_excluded_requests: u64,
    relay_excluded_tokens: u64,
    coverage_start_at: Option<i64>,
    coverage_end_at: Option<i64>,
    /// 模型名 / 项目名池：记录只存索引，控制缓存体积。
    model_names: Vec<String>,
    project_names: Vec<String>,
    /// 文件内去重后的逐条记录（合并时用于跨文件去重判定与重叠文件的逐条并入）。
    records: Vec<CachedRecord>,
    session_id: String,
    title: Option<String>,
    /// 首条记录所在项目（无记录时为回退项目名）：用于会话行与子 agent 归属。
    session_project: String,
    sidecar: bool,
    requests: Vec<RequestRow>,
    /// 读取失败/中断的残缺分析：不写入缓存，下次扫描重试。
    #[serde(skip)]
    unreadable: bool,
}

impl FileAnalysis {
    fn add_record(&mut self, usage: Usage, model_name: &str, ts: Option<i64>, project: &str) {
        self.total.add(usage);
        self.models
            .entry(model_name.to_string())
            .or_default()
            .add(usage);
        self.projects
            .entry(project.to_string())
            .or_default()
            .add(usage);
        if let Some(ts) = ts {
            if let Some((day, hour)) = day_and_hour(ts) {
                self.daily.entry(day.clone()).or_default().add(usage);
                self.daily_by_model
                    .entry(model_name.to_string())
                    .or_default()
                    .entry(day)
                    .or_default()
                    .add(usage);
                self.hours.entry(hour).or_default().add(usage);
            }
            self.coverage_start_at = Some(
                self.coverage_start_at
                    .map_or(ts, |current| current.min(ts)),
            );
            self.coverage_end_at = Some(self.coverage_end_at.map_or(ts, |current| current.max(ts)));
        }
    }
}

/// 独立解析一个 jsonl 文件（全量扫描口径，不应用 cutoff）：
/// 只对含 `"usage"` / 标题键的行做 JSON 解析，坏行仍按旧口径计入 parseErrors。
fn analyze_file(
    path: &Path,
    root: &Path,
    scanned: &ScannedFile,
    detail: bool,
    relay_ids: &HashSet<String>,
) -> FileAnalysis {
    let session_id = match &scanned.session_id {
        // 子 agent 日志没有独立会话身份：归属会话由目录结构决定（父会话 id）。
        Some(parent) => parent.clone(),
        None => path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("未知会话")
            .to_string(),
    };
    let fallback_project = project_name(root, path);
    let mut analysis = FileAnalysis {
        session_id,
        session_project: fallback_project.clone(),
        sidecar: scanned.session_id.is_some(),
        ..FileAnalysis::default()
    };
    let Ok(file) = std::fs::File::open(path) else {
        analysis.parse_errors = 1;
        analysis.unreadable = true;
        return analysis;
    };
    let mut reader = BufReader::new(file);
    let mut raw_line: Vec<u8> = Vec::new();
    let mut local_seen: HashSet<u64> = HashSet::new();
    let mut session_project: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut file_requests: Vec<RequestRow> = Vec::new();
    let mut model_pool: HashMap<String, u32> = HashMap::new();
    let mut project_pool: HashMap<String, u32> = HashMap::new();
    let mut model_names: Vec<String> = Vec::new();
    let mut project_names: Vec<String> = Vec::new();
    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                // IO 读错误：记一次解析错误并停止（与旧流式路径的逐行语义尽量一致）。
                analysis.parse_errors = analysis.parse_errors.saturating_add(1);
                analysis.unreadable = true;
                break;
            }
        }
        // 非法 UTF-8 行与旧 `lines()` 路径一致：记一次 parseError 并跳过该行，继续解析后续行；
        // 含非法 UTF-8 的文件不写缓存（下次重试）。
        let Ok(line) = std::str::from_utf8(&raw_line) else {
            analysis.parse_errors = analysis.parse_errors.saturating_add(1);
            analysis.unreadable = true;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            // 旧实现把空行也交给 serde_json，会记一次解析错误。
            analysis.parse_errors = analysis.parse_errors.saturating_add(1);
            continue;
        }
        let maybe_usage = trimmed.contains("\"usage\"");
        let maybe_title = trimmed.contains("aiTitle") || trimmed.contains("summary");
        if !maybe_usage && !maybe_title {
            // 完整合法 JSON 容器直接跳过（JSONL 里绝大多数是无用量的消息正文）；
            // 只有不像完整合法 JSON 的行才校验语法以保留 parseErrors 口径。
            let container = ((trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']')))
                && !trimmed.ends_with(",}")
                && !trimmed.ends_with(",]");
            if !container && serde_json::from_str::<Value>(trimmed).is_err() {
                analysis.parse_errors = analysis.parse_errors.saturating_add(1);
            }
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            analysis.parse_errors = analysis.parse_errors.saturating_add(1);
            continue;
        };
        // Title metadata belongs to the whole JSONL session file. Read it
        // before applying the usage cutoff so an older title can still
        // label usage that falls inside the selected range. aiTitle has
        // precedence over summary regardless of event order.
        if let Some(title) = non_empty_text(value.get("aiTitle")) {
            ai_title = Some(title);
        }
        if let Some(value) = non_empty_text(value.get("summary")) {
            summary = Some(value);
        }
        let Some(usage) = usage(&value) else {
            continue;
        };
        // 经本机「接口转换」的自定义模型请求：`local-relay` 来源已经单独统计，
        // 这里剔除并记数，避免同一请求在会话来源与接口转换来源各算一次。
        if let Some(relay_id) = relay_loopback_model_id(&value) {
            if relay_ids.contains(relay_id) {
                analysis.relay_excluded_requests =
                    analysis.relay_excluded_requests.saturating_add(1);
                analysis.relay_excluded_tokens = analysis
                    .relay_excluded_tokens
                    .saturating_add(usage_total(usage));
                continue;
            }
        }
        let ts = timestamp(&value);
        let model_name = model(&value);
        let fingerprint = match ts {
            Some(ts) => {
                let fingerprint = fingerprint_hash(ts, usage, &model_name);
                if !local_seen.insert(fingerprint) {
                    continue;
                }
                Some(fingerprint)
            }
            None => None,
        };
        let project = record_project(&value, &fallback_project);
        if session_project.is_none() {
            session_project = Some(project.clone());
        }
        analysis.add_record(usage, &model_name, ts, &project);
        let thinking_tokens = if detail { thinking(&value) } else { 0 };
        let model_idx = intern_name(&mut model_pool, &mut model_names, &model_name);
        let project_idx = intern_name(&mut project_pool, &mut project_names, &project);
        analysis.records.push(CachedRecord(
            fingerprint,
            ts,
            usage.input,
            usage.output,
            usage.read,
            usage.write,
            model_idx,
            project_idx,
            thinking_tokens,
        ));
        if detail {
            if let Some(ts) = ts {
                file_requests.push(RequestRow {
                    timestamp: ts,
                    model: model_name,
                    project,
                    session_id: analysis.session_id.clone(),
                    title: None,
                    usage,
                    thinking: thinking_tokens,
                });
            }
        }
    }
    // `aiTitle` can appear anywhere in the file (including after the usage
    // records), so the file title is only final once the file is read.
    let title = ai_title.or(summary);
    for row in &mut file_requests {
        row.title = title.clone();
    }
    analysis.title = title;
    if let Some(project) = session_project {
        analysis.session_project = project;
    }
    analysis.requests = file_requests;
    analysis.model_names = model_names;
    analysis.project_names = project_names;
    analysis
}

/// 逐行流式合并一个文件（旧路径，也是缓存路径遇到跨文件重复时的回退）：
/// 用全局 `seen` 跳过已出现过的请求指纹，按 `cutoff` 过滤，结果直接进 `collector`。
fn collect_file_streaming(
    collector: &mut SourceCollector,
    root: &Path,
    scanned: &ScannedFile,
    cutoff: Option<i64>,
    relay_ids: &HashSet<String>,
    seen: &mut HashSet<u64>,
) {
    let path = &scanned.path;
    let session_id = match &scanned.session_id {
        // 子 agent 日志没有独立会话身份：文件的 stem 是 `agent-<uuid>`，
        // 归属会话由目录结构决定（父会话 id）。
        Some(parent) => parent.clone(),
        None => path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("未知会话")
            .to_string(),
    };
    let fallback_project = project_name(root, path);
    let Ok(file) = std::fs::File::open(path) else {
        collector.note_parse_error();
        return;
    };

    let mut session_totals = Totals::default();
    // Detail rows are buffered per file so the file-scoped title can be
    // backfilled once the whole file has been read.
    let mut file_requests: Vec<RequestRow> = Vec::new();
    let mut session_project: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut summary: Option<String> = None;

    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            collector.note_parse_error();
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            collector.note_parse_error();
            continue;
        };
        // Title metadata belongs to the whole JSONL session file. Read it
        // before applying the usage cutoff so an older title can still
        // label usage that falls inside the selected range. aiTitle has
        // precedence over summary regardless of event order.
        if let Some(title) = non_empty_text(value.get("aiTitle")) {
            ai_title = Some(title);
        }
        if let Some(value) = non_empty_text(value.get("summary")) {
            summary = Some(value);
        }
        // Records with a missing timestamp are excluded from a bounded
        // range rather than guessed from file mtime or browser time.
        if cutoff.is_some_and(|minimum| timestamp(&value).is_none_or(|ts| ts < minimum)) {
            continue;
        }
        let Some(usage) = usage(&value) else {
            continue;
        };
        // 经本机「接口转换」的自定义模型请求：`local-relay` 来源已经单独统计，
        // 这里剔除并记数，避免同一请求在会话来源与接口转换来源各算一次。
        if let Some(relay_id) = relay_loopback_model_id(&value) {
            if relay_ids.contains(relay_id) {
                collector.note_relay_excluded(usage_total(usage));
                continue;
            }
        }
        // Fingerprint = (timestamp, full usage, model). Records without a
        // timestamp cannot be fingerprinted and are counted as before; they
        // are also unsortable and therefore never appear in the detail
        // window. Reuse the parsed model name for the fingerprint and the
        // detail row instead of decoding it twice.
        let ts = timestamp(&value);
        let model_name = model(&value);
        let duplicate = ts.is_some_and(|ts| !seen.insert(fingerprint_hash(ts, usage, &model_name)));
        if duplicate {
            continue;
        }
        let project = record_project(&value, &fallback_project);
        if session_project.is_none() {
            session_project = Some(project.clone());
        }
        session_totals.add(usage);
        collector.add(usage, &value, &project);
        if collector.collect_requests {
            if let Some(ts) = ts {
                file_requests.push(RequestRow {
                    timestamp: ts,
                    model: model_name,
                    project,
                    session_id: session_id.clone(),
                    title: None,
                    usage,
                    thinking: thinking(&value),
                });
            }
        }
    }

    // `aiTitle` can appear anywhere in the file (including after the usage
    // records), so the file title is only final once the file is read.
    let title = ai_title.or(summary);
    if !file_requests.is_empty() {
        for row in &mut file_requests {
            row.title = title.clone();
        }
        for row in file_requests {
            collector.push_request(row);
        }
    }
    let project = session_project.unwrap_or(fallback_project);
    if scanned.session_id.is_some() {
        // 子 agent：用量并进父会话那一行，不单独成行。
        collector.add_sidecar_totals(&project, &session_id, session_totals);
    } else {
        collector.push_session(session_id, title, project, session_totals);
    }
}

/// 把单文件完整分析结果并入总收集器（调用方已确认它的指纹与已见集合无交集）。
fn merge_totals_map(target: &mut HashMap<String, Totals>, source: HashMap<String, Totals>) {
    for (key, totals) in source {
        target.entry(key).or_default().merge(&totals);
    }
}

impl SourceCollector {
    /// 按已解析字段累加一条记录，口径与 `add(usage, &value, project)` 相同。
    fn add_parsed(&mut self, usage: Usage, model_name: &str, project: &str, ts: Option<i64>) {
        self.total.add(usage);
        self.models
            .entry(model_name.to_string())
            .or_default()
            .add(usage);
        self.projects
            .entry(project.to_string())
            .or_default()
            .add(usage);
        if let Some(ts) = ts {
            if let Some((day, hour)) = day_and_hour(ts) {
                self.daily.entry(day.clone()).or_default().add(usage);
                self.daily_by_model
                    .entry(model_name.to_string())
                    .or_default()
                    .entry(day)
                    .or_default()
                    .add(usage);
                self.hours.entry(hour).or_default().add(usage);
            }
            self.coverage_start_at = Some(
                self.coverage_start_at
                    .map_or(ts, |current| current.min(ts)),
            );
            self.coverage_end_at = Some(self.coverage_end_at.map_or(ts, |current| current.max(ts)));
        }
    }

    fn merge_analysis(&mut self, analysis: FileAnalysis) {
        let FileAnalysis {
            total,
            models,
            projects,
            daily,
            daily_by_model,
            hours,
            parse_errors,
            relay_excluded_requests,
            relay_excluded_tokens,
            coverage_start_at,
            coverage_end_at,
            model_names: _,
            project_names: _,
            records: _,
            session_id,
            title,
            session_project,
            sidecar,
            requests,
            unreadable: _,
        } = analysis;
        self.total.merge(&total);
        merge_totals_map(&mut self.models, models);
        merge_totals_map(&mut self.projects, projects);
        merge_totals_map(&mut self.daily, daily);
        for (model_name, points) in daily_by_model {
            merge_totals_map(self.daily_by_model.entry(model_name).or_default(), points);
        }
        merge_totals_map(&mut self.hours, hours);
        self.parse_errors = self.parse_errors.saturating_add(parse_errors);
        self.relay_excluded_requests = self
            .relay_excluded_requests
            .saturating_add(relay_excluded_requests);
        self.relay_excluded_tokens = self
            .relay_excluded_tokens
            .saturating_add(relay_excluded_tokens);
        if let Some(ts) = coverage_start_at {
            self.coverage_start_at = Some(
                self.coverage_start_at
                    .map_or(ts, |current| current.min(ts)),
            );
        }
        if let Some(ts) = coverage_end_at {
            self.coverage_end_at = Some(self.coverage_end_at.map_or(ts, |current| current.max(ts)));
        }
        if sidecar {
            self.add_sidecar_totals(&session_project, &session_id, total);
        } else {
            self.push_session(session_id, title, session_project, total);
        }
        for row in requests {
            self.push_request(row);
        }
    }

    /// 跨文件存在重复指纹（切号副本等）时的合并：逐条记录判定，已见指纹跳过，
    /// 新记录按旧逐行路径口径累加，保证归属最旧的原始文件、又不丢副本追加的新记录。
    fn merge_analysis_overlapping(&mut self, analysis: FileAnalysis, seen: &mut HashSet<u64>) {
        let FileAnalysis {
            parse_errors,
            relay_excluded_requests,
            relay_excluded_tokens,
            model_names,
            project_names,
            records,
            session_id,
            title,
            sidecar,
            ..
        } = analysis;
        self.parse_errors = self.parse_errors.saturating_add(parse_errors);
        self.relay_excluded_requests = self
            .relay_excluded_requests
            .saturating_add(relay_excluded_requests);
        self.relay_excluded_tokens = self
            .relay_excluded_tokens
            .saturating_add(relay_excluded_tokens);
        let mut session_totals = Totals::default();
        let mut session_project: Option<String> = None;
        let mut pending_requests: Vec<RequestRow> = Vec::new();
        for CachedRecord(
            fingerprint,
            ts,
            input,
            output,
            read,
            write,
            model_idx,
            project_idx,
            thinking_tokens,
        ) in records
        {
            if let Some(fingerprint) = fingerprint {
                if !seen.insert(fingerprint) {
                    continue;
                }
            }
            let usage = Usage {
                input,
                output,
                read,
                write,
            };
            let model_name = model_names
                .get(model_idx as usize)
                .map(String::as_str)
                .unwrap_or("未知模型");
            let project = project_names
                .get(project_idx as usize)
                .map(String::as_str)
                .unwrap_or("未知项目");
            session_totals.add(usage);
            if session_project.is_none() {
                session_project = Some(project.to_string());
            }
            self.add_parsed(usage, model_name, project, ts);
            if self.collect_requests {
                if let Some(ts) = ts {
                    pending_requests.push(RequestRow {
                        timestamp: ts,
                        model: model_name.to_string(),
                        project: project.to_string(),
                        session_id: session_id.clone(),
                        title: None,
                        usage,
                        thinking: thinking_tokens,
                    });
                }
            }
        }
        if !pending_requests.is_empty() {
            for row in &mut pending_requests {
                row.title = title.clone();
            }
            for row in pending_requests {
                self.push_request(row);
            }
        }
        let project = session_project
            .or_else(|| project_names.first().cloned())
            .unwrap_or_else(|| "未知项目".to_string());
        if sidecar {
            self.add_sidecar_totals(&project, &session_id, session_totals);
        } else {
            self.push_session(session_id, title, project, session_totals);
        }
    }
}

const STATS_CACHE_VERSION: u32 = 1;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatsCacheEntry {
    size: u64,
    mtime_ms: i64,
    detail: bool,
    relay_key: u64,
    analysis: FileAnalysis,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatsCacheFile {
    version: u32,
    entries: HashMap<String, StatsCacheEntry>,
}

/// Token 统计的文件级持久化缓存（`store_dir/token_stats_cache.json`）。
///
/// 命中条件：路径相同且 `size` / `mtime` / 是否含请求明细 / 接口转换模型 id 集指纹全一致。
/// 任何读/写/解析失败都静默降级为无缓存扫描，绝不影响统计结果。
struct StatsCache {
    path: PathBuf,
    entries: HashMap<String, StatsCacheEntry>,
    used: HashSet<String>,
    dirty: bool,
    relay_key: u64,
}

impl StatsCache {
    fn load(path: PathBuf, relay_ids: &HashSet<String>) -> Self {
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<StatsCacheFile>(&text).ok())
            .filter(|file| file.version == STATS_CACHE_VERSION)
            .map(|file| file.entries)
            .unwrap_or_default();
        Self {
            path,
            entries,
            used: HashSet::new(),
            dirty: false,
            relay_key: relay_ids_key(relay_ids),
        }
    }

    fn lookup(&mut self, key: &str, size: u64, mtime_ms: i64, detail: bool) -> Option<FileAnalysis> {
        self.used.insert(key.to_string());
        let entry = self.entries.get(key)?;
        if entry.size == size
            && entry.mtime_ms == mtime_ms
            && entry.detail == detail
            && entry.relay_key == self.relay_key
        {
            Some(entry.analysis.clone())
        } else {
            None
        }
    }

    fn store(&mut self, key: String, size: u64, mtime_ms: i64, detail: bool, analysis: &FileAnalysis) {
        self.dirty = true;
        self.entries.insert(
            key.clone(),
            StatsCacheEntry {
                size,
                mtime_ms,
                detail,
                relay_key: self.relay_key,
                analysis: analysis.clone(),
            },
        );
        self.used.insert(key);
    }

    fn save(mut self) {
        let stale = self.entries.keys().any(|key| !self.used.contains(key));
        if !self.dirty && !stale {
            return;
        }
        if stale {
            self.entries.retain(|key, _| self.used.contains(key));
        }
        let file = StatsCacheFile {
            version: STATS_CACHE_VERSION,
            entries: self.entries,
        };
        let Ok(text) = serde_json::to_string(&file) else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 临时名带进程号与时间戳：桌面端/webui/CLI 并发写同一缓存时不会互相截断对方的 tmp。
        let tmp = self.path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ));
        if std::fs::write(&tmp, text).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// 数据源可用性三态：没装 / 装了没数据 / 有数据。
///
/// 三态互斥，前端据它决定 Tab 是否置灰与空态文案；用一个布尔拼状态会让
/// 「目录不存在」与「目录存在但零 usage」无法区分。
fn availability_label(root_exists: bool, files_scanned: usize, records: u64) -> &'static str {
    if !root_exists {
        return "not-installed";
    }
    if files_scanned == 0 || records == 0 {
        return "no-data";
    }
    "ready"
}

/// 某档位的候选 jsonl 根（顺序固定；纯函数，便于单测）。
///
/// 国内版保持既有单一 `projects/` 根；国际版两个根都探测（实测没有
/// `projects/`，只有 `sessions/`）。
fn jsonl_root_candidates(variant: WbVariant, root: &Path) -> Vec<PathBuf> {
    match variant {
        WbVariant::Cn => vec![root.join("projects")],
        WbVariant::Ai => vec![root.join("projects"), root.join("sessions")],
    }
}

/// 某档位下实际存在的 jsonl 扫描根；都不存在则返回空列表（空源，不报错）。
fn variant_source_roots(variant: WbVariant) -> Vec<PathBuf> {
    jsonl_root_candidates(variant, &variant.data_root())
        .into_iter()
        .filter(|path| path.is_dir())
        .collect()
}

fn codebuddy_extension_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("CodeBuddyExtension")
        .join("Data")
}

/// JetBrains 插件的会话根：每个装了 CodeBuddy 插件的 JetBrains 产品一个根。
///
/// 路径知识全部收在 `jetbrains` 模块里（同一个插件安装目录也用于登录态写入），
/// 这里只做转发，不复制「配置根/插件目录」的拼装规则。零命中返回空列表。
fn jetbrains_session_roots() -> Vec<PathBuf> {
    crate::modules::jetbrains::jetbrains_plugin_dirs()
}

fn is_ide_conversation_index(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("index.json")
        && path
            .parent()
            .and_then(|parent| parent.parent())
            .and_then(|parent| parent.parent())
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("history")
}

fn ide_index_files(root: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|name| name.to_str());
            // Message bodies contain chat content and must not be scanned.
            // Checkpoints and the shared Public bucket are unrelated to usage.
            if !matches!(
                name,
                Some("messages" | "check-point" | "backups" | "Public")
            ) {
                ide_index_files(&path, output);
            }
        } else if is_ide_conversation_index(&path) {
            output.push(path);
        }
    }
}

fn decode_genie_workspace(name: &str) -> Option<String> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let try_decode = |value: &str| -> Option<String> {
        let padded = match value.len() % 4 {
            0 => value.to_string(),
            remainder => format!("{value}{}", "=".repeat(4 - remainder)),
        };
        let bytes = engine.decode(padded).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return None;
        }
        Some(trimmed.to_string())
    };
    try_decode(name)
        .or_else(|| try_decode(&name.replace('_', "/")))
        .or_else(|| try_decode(&name.replace('_', "+")))
}

fn ide_project_by_session() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(root) = crate::modules::vscode_cn_inject::codebuddy_cn_data_dir().map(|dir| {
        dir.join("User")
            .join("globalStorage")
            .join("tencent-cloud.coding-copilot")
            .join("genie-history")
    }) else {
        return map;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let folder = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let project = decode_genie_workspace(folder)
            .as_deref()
            .map(Path::new)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.len() <= 120)
            .unwrap_or("未知项目")
            .to_string();
        let Ok(conversations) = std::fs::read_dir(path.join("conversations")) else {
            continue;
        };
        for conversation in conversations.flatten() {
            if let Some(id) = conversation.file_name().to_str() {
                if !id.is_empty() {
                    map.insert(id.to_string(), project.clone());
                }
            }
        }
    }
    map
}

fn ide_workspace_meta(conv_index: &Path, conv_id: &str) -> (Option<String>, String) {
    let Some(ws_index) = conv_index
        .parent()
        .and_then(|parent| parent.parent())
        .map(|parent| parent.join("index.json"))
    else {
        return (None, "未知模型".to_string());
    };
    let Ok(text) = std::fs::read_to_string(ws_index) else {
        return (None, "未知模型".to_string());
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (None, "未知模型".to_string());
    };
    let Some(conversations) = value.get("conversations").and_then(Value::as_array) else {
        return (None, "未知模型".to_string());
    };
    for conversation in conversations {
        if conversation.get("id").and_then(Value::as_str) != Some(conv_id) {
            continue;
        }
        let title = non_empty_text(conversation.get("name"))
            .or_else(|| non_empty_text(conversation.get("title")));
        let model = non_empty_text(conversation.get("selectedModelId"))
            .or_else(|| non_empty_text(conversation.get("modelId")))
            .or_else(|| non_empty_text(conversation.get("model")))
            .unwrap_or_else(|| "未知模型".to_string());
        return (title, model);
    }
    (None, "未知模型".to_string())
}

fn ide_request_usage(request: &Value) -> Option<Usage> {
    let object = request.get("usage")?.as_object()?;
    field(object, &["inputTokens", "input_tokens", "prompt_tokens"])?;
    Some(Usage {
        input: field(object, &["inputTokens", "input_tokens", "prompt_tokens"]).unwrap_or(0),
        output: field(
            object,
            &["outputTokens", "output_tokens", "completion_tokens"],
        )
        .unwrap_or(0),
        read: field(
            object,
            &[
                "cacheTokens",
                "cacheReadInputTokens",
                "cache_read_input_tokens",
            ],
        )
        .unwrap_or(0),
        write: positive_field(
            object,
            &[
                "cachedWriteTokens",
                "cacheWriteInputTokens",
                "cache_write_input_tokens",
                "cache_creation_input_tokens",
            ],
        )
        .unwrap_or(0),
    })
}

fn ide_request_timestamp(request: &Value) -> Option<i64> {
    timestamp(request).or_else(|| {
        request.get("startedAt").and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
                .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
        })
    })
}

/// 单条请求的指纹：优先「时间戳 + 用量」，缺时间戳时退回请求 id。
///
/// 副本之间是逐字重放——时间戳与用量都不变——所以这个指纹可以直接当并集去重的键；
/// 两者都没有就返回 `None`（不进并集，按原样计数，实测不存在这种记录）。
fn ide_request_fingerprint(
    request: &Value,
    usage: &Usage,
    timestamp: Option<i64>,
) -> Option<String> {
    Some(match timestamp {
        Some(timestamp) => format!(
            "{timestamp}:{}:{}:{}:{}",
            usage.input, usage.output, usage.read, usage.write
        ),
        None => non_empty_text(request.get("id"))?.to_string(),
    })
}

/// 会话 id：会话目录名。副本会被重随机 id，所以它**不是**会话身份（见 [`ide_file_weight`]）。
fn ide_session_id(path: &Path) -> String {
    path.parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("未知会话")
        .to_string()
}

/// 一份会话 index 的轻量指标：**会话指纹**（首个可计入请求的指纹，同一会话的所有副本
/// 共享它）、可计入的请求条数、token 总量。
///
/// 切号复制会让同一会话在多个账号数据目录下各留一份：副本整份重放父历史，之后各自继续
/// 追加——所以各份长短不一、内容并不完全相同，会话 id 也可能被重随机（插件侧
/// `CopyIdPolicy::AlwaysNew`）。会话身份因此不能按目录名判，只能按「同一个起点请求」判。
/// 指标里的条数/总量用于挑出最完整的那份，作为该会话的标题、模型与项目归属。
fn ide_file_weight(path: &Path) -> Option<(String, usize, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    let requests = value.get("requests")?.as_array()?;
    let mut key: Option<String> = None;
    let mut count = 0usize;
    let mut total = 0u64;
    for request in requests {
        let Some(usage) = ide_request_usage(request) else {
            continue;
        };
        if key.is_none() {
            key = ide_request_fingerprint(request, &usage, ide_request_timestamp(request));
        }
        count += 1;
        total = total.saturating_add(usage_total(usage));
    }
    Some((key?, count, total))
}

/// 把一个会话（`requests` 是它的某一份副本）里可计入的请求并入统计。
///
/// `seen` 按请求指纹去重、跨副本共享：副本重放父历史时带的是原始时间戳，所以并集
/// 既不会把历史日期重复抬高，也不会丢掉各副本复制后各自追加的请求。指纹缺失的记录
/// 一律计入。
fn collect_ide_requests(
    collector: &mut SourceCollector,
    requests: &[Value],
    cutoff: Option<i64>,
    model_name: &str,
    project: &str,
    seen: &mut HashSet<String>,
    session_totals: &mut Totals,
) {
    for request in requests {
        let ts = ide_request_timestamp(request);
        if cutoff.is_some_and(|minimum| ts.is_none_or(|value| value < minimum)) {
            continue;
        }
        let Some(usage) = ide_request_usage(request) else {
            continue;
        };
        if let Some(fingerprint) = ide_request_fingerprint(request, &usage, ts) {
            // 同一请求已在另一份副本里计过。
            if !seen.insert(fingerprint) {
                continue;
            }
        }
        session_totals.add(usage);
        collector.add(
            usage,
            &json!({
                "timestamp": ts,
                "providerData": { "model": model_name },
            }),
            project,
        );
    }
}

/// 把多个会话根的 index.json 都收进同一份统计（IDE 副本散落在不同插件目录时按并集算）。
fn ide_source(
    roots: &[PathBuf],
    name: &str,
    cutoff: Option<i64>,
    project_by_session: &HashMap<String, String>,
    scan: Option<&ScanProgress<'_>>,
) -> Value {
    let mut paths = Vec::new();
    for root in roots {
        ide_index_files(root, &mut paths);
    }
    paths.sort();

    // 同一会话（按起点请求判身份）因切号复制可能散落在多个账号数据目录里。各份之间按
    // 请求指纹取**并集**：父历史只算一次（副本会把历史日期回溯性抬高），副本复制后各自
    // 追加的请求也都保留（只取「最长一份」会漏掉别的副本独有的请求）。会话标题、模型与
    // 项目归属取最完整的那份。
    let weights: Vec<Option<(String, usize, u64)>> =
        paths.iter().map(|path| ide_file_weight(path)).collect();
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut lead: HashMap<&str, (usize, usize, u64)> = HashMap::new();
    for (index, weight) in weights.iter().enumerate() {
        let Some((fingerprint, count, total)) = weight else {
            continue;
        };
        groups.entry(fingerprint.as_str()).or_default().push(index);
        let replace = lead
            .get(fingerprint.as_str())
            .is_none_or(|current| (*count, *total) > (current.1, current.2));
        if replace {
            lead.insert(fingerprint.as_str(), (index, *count, *total));
        }
    }

    let mut collector = SourceCollector::default();

    for (index, _) in paths.iter().enumerate() {
        if let Some(scan) = scan {
            scan.advance();
        }
        let fingerprint = weights[index]
            .as_ref()
            .map(|(fingerprint, _, _)| fingerprint.as_str());
        // 同一会话只在它的第一份副本处处理一次，并把其余副本一起并入。读不出会话指纹
        // （读取/解析失败）的文件照旧单独走一遍，让解析错误被记一笔。
        if let Some(fingerprint) = fingerprint {
            if groups.get(fingerprint).and_then(|members| members.first()) != Some(&index) {
                continue;
            }
        }
        // 标题/模型/项目取最完整的那份：副本 id 被重随机过，元信息不一定都齐全。
        let lead_index = fingerprint
            .and_then(|fingerprint| lead.get(fingerprint).map(|current| current.0))
            .unwrap_or(index);
        let lead_session_id = ide_session_id(&paths[lead_index]);
        let (title, model_name) = ide_workspace_meta(&paths[lead_index], &lead_session_id);
        let project = project_by_session
            .get(&lead_session_id)
            .cloned()
            .unwrap_or_else(|| "未知项目".to_string());
        let members: &[usize] = match fingerprint {
            Some(fingerprint) => groups
                .get(fingerprint)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            None => std::slice::from_ref(&index),
        };
        let mut session_totals = Totals::default();
        let mut seen: HashSet<String> = HashSet::new();
        for member in members {
            let Ok(text) = std::fs::read_to_string(&paths[*member]) else {
                collector.note_parse_error();
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                collector.note_parse_error();
                continue;
            };
            let Some(requests) = value.get("requests").and_then(Value::as_array) else {
                continue;
            };
            collect_ide_requests(
                &mut collector,
                requests,
                cutoff,
                &model_name,
                &project,
                &mut seen,
                &mut session_totals,
            );
        }

        collector.push_session(lead_session_id, title, project, session_totals);
    }

    let availability = availability_label(
        roots.iter().any(|root| root.is_dir()),
        paths.len(),
        collector.total.records,
    );
    collector.into_value(name, paths.len(), availability)
}

/// 扫描进度回调：`(已扫描文件数, 待扫描文件总数)`。
///
/// 分母在解析开始**之前**由一次枚举算出（只做 read_dir，不读文件内容），
/// 所以进度只会单调前进、不会因分母后补而回跳。
pub type StatsProgressFn<'a> = &'a dyn Fn(usize, usize);

/// 跨四个数据源共享的进度计数器。
///
/// `total` 是四个源的 jsonl / index 文件总数；`done` 每处理完一个文件加一。
/// 枚举到的文件数可能与预枚举有极小偏差（跑的过程中日志在写），`advance`
/// 用 `min(total)` 兜住，防止进度条越过 100%。
struct ScanProgress<'a> {
    callback: StatsProgressFn<'a>,
    done: Cell<usize>,
    total: usize,
}

impl<'a> ScanProgress<'a> {
    fn new(callback: StatsProgressFn<'a>, total: usize) -> Self {
        let progress = Self {
            callback,
            done: Cell::new(0),
            total,
        };
        progress.report();
        progress
    }

    /// 每处理一个文件调一次。放在循环体**开头**而不是末尾：循环里有多处
    /// `continue`（打不开、解析失败、跳过副本），放末尾会漏计。
    fn advance(&self) {
        self.done.set((self.done.get() + 1).min(self.total));
        self.report();
    }

    /// 扫描收尾：**无条件**补一帧 `(total, total)`。
    ///
    /// 分母是扫描前的预枚举快照（[`count_files`]），分子来自各 source 内部的
    /// 第二次枚举。日志被清理/轮转使 `paths.len() < total` 时，末帧会停在
    /// `(done, total)` 且 `done < total`；前端在 running 转 false 后不再刷新，
    /// 进度条永远到不了 100%。因此不能等 `done == total`（该条件在文件变少时
    /// 永不触发），必须在返回前显式收口。
    ///
    /// 与 `new` 的首帧 `(0, total)` 成对对称；`done` 只增不减，重复调用幂等。
    fn finish(&self) {
        self.done.set(self.total);
        self.report();
    }

    fn report(&self) {
        (self.callback)(self.done.get(), self.total);
    }
}

/// 预枚举分母：与正式扫描用同一套枚举函数，保证分子分母口径一致。
fn count_files(roots: &[PathBuf]) -> usize {
    let mut found = Vec::new();
    for root in roots {
        files(root, &mut found);
    }
    found.len()
}

pub(crate) const RELAY_SOURCE: &str = "local-relay";
const RELAY_PROJECT: &str = "接口转换";
const RELAY_SESSION_OPENAI: &str = "OpenAI 兼容";
const RELAY_SESSION_ANTHROPIC: &str = "Anthropic 兼容";

/// 纯函数：把 `relay_usage.jsonl` 的 ok 记录折算成一个标准 source 对象。
pub(crate) fn relay_usage_source(cutoff: Option<i64>, log_path: &Path) -> Value {
    let file_exists = log_path.is_file();
    let (records, parse_errors) =
        crate::modules::model_relay::usage_log::read_ok_records(log_path, cutoff);
    let mut collector = SourceCollector {
        collect_requests: true,
        ..SourceCollector::default()
    };
    let mut session_totals: BTreeMap<&'static str, Totals> = BTreeMap::new();
    for record in &records {
        let usage = Usage {
            input: record.prompt_tokens,
            output: record.completion_tokens,
            read: record.cache_read_tokens,
            write: record.cache_write_tokens,
        };
        let model_name = if record.model.trim().is_empty() {
            "未知模型".to_string()
        } else {
            record.model.clone()
        };
        let value = json!({"timestamp": record.ts, "model": model_name});
        collector.add(usage, &value, RELAY_PROJECT);
        let session_id = match record.protocol.as_str() {
            "anthropic" => RELAY_SESSION_ANTHROPIC,
            "openai" => RELAY_SESSION_OPENAI,
            _ => RELAY_SESSION_OPENAI,
        };
        session_totals
            .entry(session_id)
            .or_default()
            .add(usage);
        collector.push_request(RequestRow {
            timestamp: record.ts,
            model: model_name,
            project: RELAY_PROJECT.to_string(),
            session_id: session_id.to_string(),
            title: None,
            usage,
            thinking: 0,
        });
    }
    for (session_id, totals) in session_totals {
        collector.push_session(
            session_id.to_string(),
            None,
            RELAY_PROJECT.to_string(),
            totals,
        );
    }
    let availability = if collector.total.records == 0 {
        "no-data"
    } else {
        "ready"
    };
    let mut value = collector.into_value(
        RELAY_SOURCE,
        if file_exists { 1 } else { 0 },
        availability,
    );
    value["parseErrors"] = json!(parse_errors);
    value
}

/// 预枚举分母（IDE 侧）：与 `ide_source` 内部用同一个 `ide_index_files` 口径。
fn count_ide_index_files(roots: &[PathBuf]) -> usize {
    let mut found = Vec::new();
    for root in roots {
        ide_index_files(root, &mut found);
    }
    found.len()
}

/// Return independent WorkBuddy (CN), WorkBuddy AI, CodeBuddy CLI,
/// CodeBuddy IDE, CodeBuddy JetBrains-plugin, and local-relay aggregates.
/// `days` is interpreted in Rust using the same millisecond clock for every source.
pub fn get_statistics(days: Option<i64>) -> Value {
    get_statistics_with_progress(days, None)
}

/// 同 `get_statistics`，额外按文件回报进度（桌面端 emit 事件 / webui 轮询缓存）。
pub fn get_statistics_with_progress(
    days: Option<i64>,
    progress: Option<StatsProgressFn<'_>>,
) -> Value {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let generated_at = crate::modules::config::now_ms();
    let range_days = match days {
        Some(7) => Some(7),
        Some(30) => Some(30),
        Some(90) => Some(90),
        _ => None,
    };
    let cutoff = range_days.map(|value| generated_at - value * 86_400_000);

    let cn_roots = variant_source_roots(WbVariant::Cn);
    let ai_roots = variant_source_roots(WbVariant::Ai);
    let cli_root = home.join(".codebuddy/projects");
    let cli_roots = [cli_root.clone()];
    let ide_root = codebuddy_extension_data_dir();
    let jb_roots = jetbrains_session_roots();

    let total = count_files(&cn_roots)
        + count_files(&ai_roots)
        + count_files(&cli_roots)
        + count_ide_index_files(std::slice::from_ref(&ide_root))
        + count_ide_index_files(&jb_roots);
    let scan = progress.map(|callback| ScanProgress::new(callback, total));
    let scan_ref = scan.as_ref();

    let ide_projects = ide_project_by_session();
    // 指向本机接口转换的 models.json 自定义模型 id 集：统计会话来源时取一次；
    // 文件缺失/坏 JSON 时为空集（读失败绝不影响统计）。
    let relay_ids = loopback_model_ids(&crate::modules::model_relay::models_json_path());
    // 全量扫描启用文件级缓存：只重读新增/变化的日志文件。有界范围查询不读写缓存。
    // 单测禁止读写真实 HOME 下的缓存（避免测试互相踩缓存/污染本机文件）。
    // 缓存路径本身由下方 stats_cache_* 单测直接驱动覆盖。
    let mut stats_cache = (cutoff.is_none() && !cfg!(test)).then(|| {
        StatsCache::load(
            crate::modules::config::store_dir().join("token_stats_cache.json"),
            &relay_ids,
        )
    });
    let value = json!({
        "generatedAt": generated_at,
        "rangeDays": range_days,
        "sources": [
            source_from_roots_with_cache(
                &cn_roots,
                "workbuddy",
                cutoff,
                false,
                scan_ref,
                WbVariant::Cn.data_root().is_dir(),
                &relay_ids,
                stats_cache.as_mut(),
            ),
            // 国际版独立 source：不与国内版混算（不同账号体系）。
            source_from_roots_with_cache(
                &ai_roots,
                "workbuddy-ai",
                cutoff,
                false,
                scan_ref,
                WbVariant::Ai.data_root().is_dir(),
                &relay_ids,
                stats_cache.as_mut(),
            ),
            // 请求明细目前对 CodeBuddy CLI 与 local-relay 开放（见 spec 的 requests 契约）。
            source_from_roots_with_cache(
                &cli_roots,
                "codebuddy-cli",
                cutoff,
                true,
                scan_ref,
                cli_root.is_dir(),
                &relay_ids,
                stats_cache.as_mut(),
            ),
            ide_source(
                std::slice::from_ref(&ide_root),
                "codebuddy-ide",
                cutoff,
                &ide_projects,
                scan_ref,
            ),
            // JetBrains 插件是独立 source：根在 `%APPDATA%/JetBrains/.../plugins`，
            // 与 `codebuddy-ide` 的 `%LOCALAPPDATA%/CodeBuddyExtension/Data` 不重叠。
            ide_source(
                &jb_roots,
                "codebuddy-jetbrains",
                cutoff,
                &ide_projects,
                scan_ref,
            ),
            // 接口转换（local-relay）：本机 127.0.0.1 中继的脱敏 usage 记录。
            relay_usage_source(
                cutoff,
                &crate::modules::model_relay::usage_log::log_path(
                    &crate::modules::config::store_dir(),
                ),
            ),
        ],
    });
    // 全部 source 扫完后无条件收口：预枚举分母与第二次枚举的分子之间
    // 存在 TOCTOU 窗口，日志变少时末帧会停在 99%，见 [`ScanProgress::finish`]。
    if let Some(scan) = &scan {
        scan.finish();
    }
    if let Some(cache) = stats_cache {
        cache.save();
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 固定 fixture 的 mtime，让「原始会话先于副本被处理」的断言不依赖目录遍历顺序。
    ///
    /// Windows 上 `File::set_modified` 需要 `FILE_WRITE_ATTRIBUTES`，而 `File::open`
    /// 只申请 `GENERIC_READ`——只读句柄改时间会得到 `os error 5`，故用可写句柄打开。
    fn pin_mtime(path: std::path::PathBuf, mtime: std::time::SystemTime) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open fixture for mtime")
            .set_modified(mtime)
            .expect("pin fixture mtime");
    }

    #[test]
    fn usage_priority_aliases_and_raw_cache_write() {
        let value = json!({
            "providerData": {
                "usage": { "inputTokens": 99, "outputTokens": 22 },
                "rawUsage": { "prompt_cache_write_tokens": 2 }
            },
            "message": { "usage": {
                "input_tokens": 10,
                "output_tokens": 3,
                "cache_read_input_tokens": 4
            }}
        });
        assert_eq!(
            usage(&value),
            Some(Usage {
                input: 10,
                output: 3,
                read: 4,
                write: 2
            })
        );
    }

    #[test]
    fn cache_write_uses_explicit_aliases_but_never_cache_miss() {
        let provider_usage_write = json!({
            "providerData": {
                "usage": {
                    "inputTokens": 99,
                    "outputTokens": 22,
                    "cache_write_input_tokens": 0,
                    "cache_creation_input_tokens": 7
                },
                "rawUsage": {
                    "prompt_cache_miss_tokens": 91,
                    "prompt_cache_write_tokens": 0
                }
            },
            "message": { "usage": {
                "input_tokens": 10,
                "output_tokens": 3,
                "cache_read_input_tokens": 4
            }}
        });
        assert_eq!(
            usage(&provider_usage_write),
            Some(Usage {
                input: 10,
                output: 3,
                read: 4,
                write: 7,
            })
        );

        let cache_miss_only = json!({
            "providerData": {
                "rawUsage": { "prompt_cache_miss_tokens": 91 }
            },
            "message": { "usage": {
                "input_tokens": 10,
                "output_tokens": 3
            }}
        });
        assert_eq!(
            usage(&cache_miss_only),
            Some(Usage {
                input: 10,
                output: 3,
                read: 0,
                write: 0,
            })
        );
    }

    #[test]
    fn cache_read_accepts_nested_provider_details() {
        let value = json!({
            "providerData": {
                "usage": {
                    "inputTokens": 99,
                    "outputTokens": 3,
                    "inputTokensDetails": [{ "cached_tokens": 7 }]
                }
            }
        });
        assert_eq!(
            usage(&value),
            Some(Usage {
                input: 99,
                output: 3,
                read: 7,
                write: 0,
            })
        );

        let raw = json!({
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 2,
                "cache_read_input_tokens": 0,
                "prompt_cache_hit_tokens": 12
            }
        });
        assert_eq!(
            usage(&raw),
            Some(Usage {
                input: 20,
                output: 2,
                read: 12,
                write: 0,
            })
        );
    }

    #[test]
    fn source_counts_subagent_usage_into_parent_session() {
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-{}-{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ));
        let project = root.join("fixture-project");
        let subagents = project.join("session").join("subagents");
        fs::create_dir_all(&subagents).expect("create fixture dirs");

        // 父正文：一条正常记录 + 一行坏 JSON（保留 parseErrors 覆盖）。
        let parent_record = json!({
            "timestamp": crate::modules::config::now_ms(),
            "providerData": {
                "model": "fixture-model",
                "usage": { "inputTokens": 10, "outputTokens": 3 }
            },
            "message": { "usage": {
                "input_tokens": 10,
                "output_tokens": 3,
                "cache_read_input_tokens": 4
            }}
        });
        fs::write(
            project.join("session.jsonl"),
            format!("{}\nnot-json\n", parent_record),
        )
        .expect("write fixture");

        // 两个子 agent：用量与父会话不同（实测父子 usage 记录零重复），必须并入父会话。
        for (name, input, output) in [("agent-a", 100u64, 7u64), ("agent-b", 200, 9)] {
            let record = json!({
                "timestamp": crate::modules::config::now_ms(),
                "providerData": {
                    "model": "fixture-model",
                    "usage": { "inputTokens": input, "outputTokens": output }
                },
                "message": { "usage": {
                    "input_tokens": input,
                    "output_tokens": output
                }}
            });
            fs::write(
                subagents.join(format!("{name}.jsonl")),
                format!("{}\n", record),
            )
            .expect("write subagent fixture");
        }

        let result = source(root.clone(), "fixture", None, false);
        assert_eq!(result["filesScanned"], 3);
        assert_eq!(result["parseErrors"], 1);
        // 汇总含子 agent：10+100+200 / 3+7+9
        assert_eq!(result["summary"]["input"], 310);
        assert_eq!(result["summary"]["output"], 19);
        assert_eq!(result["summary"]["records"], 3);
        // 子 agent 不单独成行：只有父会话一行，也不带 `· 2` 后缀。
        let sessions = result["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], "session");
        assert_eq!(sessions[0]["input"], 310);
        assert_eq!(sessions[0]["records"], 3);
        assert_eq!(result["projects"][0]["key"], "fixture-project");
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn source_deduplicates_copied_session_history() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-fork-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let record = json!({
            "timestamp": now,
            "cwd": "/fixture/example-project",
            "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
        });
        // The copied session replays the same usage record under a new file.
        fs::write(
            project.join("session-original.jsonl"),
            format!("{}\n", record),
        )
        .expect("write original fixture");
        fs::write(
            project.join("session-forked.jsonl"),
            format!(
                "{}\n{}\n",
                record,
                json!({
                    "timestamp": now + 1_000,
                    "message": { "usage": { "input_tokens": 7, "output_tokens": 2 } }
                })
            ),
        )
        .expect("write forked fixture");
        // Back-to-back writes can land in the same millisecond, and the
        // millisecond mtime key leaves ordering to the filesystem's directory
        // iteration, which is not sorted. The copy would then be processed
        // first, own the replayed record, and leave the original with zero
        // records. Pin the mtimes so the original always precedes its copy.
        pin_mtime(
            project.join("session-original.jsonl"),
            std::time::SystemTime::now() - std::time::Duration::from_secs(60),
        );
        pin_mtime(
            project.join("session-forked.jsonl"),
            std::time::SystemTime::now(),
        );

        let result = source(root.clone(), "fixture", None, false);
        // The replayed record counts once; the fork's new record still counts.
        assert_eq!(result["summary"]["records"], 2);
        assert_eq!(result["summary"]["input"], 17);
        assert_eq!(result["summary"]["output"], 5);
        let sessions = result["sessions"].as_array().expect("session groups");
        assert_eq!(sessions.len(), 2);
        let forked = sessions
            .iter()
            .find(|session| session["sessionId"] == "session-forked")
            .expect("forked session kept its new record");
        assert_eq!(forked["input"], 7);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn bounded_source_excludes_records_before_cutoff() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-range-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let record = |timestamp| {
            json!({
                "timestamp": timestamp,
                "cwd": "/fixture/example-project",
                "message": { "usage": { "input_tokens": 10, "output_tokens": 2 } }
            })
        };
        fs::write(
            project.join("session.jsonl"),
            format!("{}\n{}\n", record(now - 10_000), record(now - 100_000)),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", Some(now - 50_000), false);
        assert_eq!(result["summary"]["records"], 1);
        assert_eq!(result["summary"]["input"], 10);
        assert_eq!(result["projects"][0]["key"], "example-project");
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn session_titles_are_file_scoped_and_independent_from_usage_cutoff() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-titles-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let usage_record = |input| {
            json!({
                "timestamp": now,
                "cwd": "/private/example-project",
                "message": { "usage": { "input_tokens": input, "output_tokens": 2 } }
            })
        };

        fs::write(
            project.join("session-a.jsonl"),
            format!(
                "{}\n{}\n{}\n{}\n",
                json!({ "type": "summary", "summary": "摘要不应覆盖 AI 标题" }),
                json!({ "type": "ai-title", "aiTitle": "旧标题" }),
                usage_record(10),
                json!({ "type": "ai-title", "aiTitle": "最新 AI 标题" }),
            ),
        )
        .expect("write ai title fixture");
        fs::write(
            project.join("session-b.jsonl"),
            format!(
                "{}\n{}\n",
                json!({
                    "type": "ai-title",
                    "timestamp": now - 100_000,
                    "aiTitle": "范围外保留标题"
                }),
                usage_record(20),
            ),
        )
        .expect("write cutoff title fixture");
        fs::write(
            project.join("session-c.jsonl"),
            format!(
                "{}\n{}\n",
                usage_record(30),
                json!({ "type": "summary", "summary": "摘要回退标题" }),
            ),
        )
        .expect("write summary fixture");
        fs::write(
            project.join("session-d.jsonl"),
            format!("{}\n", usage_record(40)),
        )
        .expect("write untitled fixture");
        fs::write(
            project.join("session-e.jsonl"),
            format!(
                "{}\n{}\n",
                json!({ "type": "ai-title", "aiTitle": "最新 AI 标题" }),
                usage_record(50),
            ),
        )
        .expect("write duplicate title fixture");

        let result = source(root.clone(), "fixture", Some(now - 50_000), false);
        let sessions = result["sessions"].as_array().expect("session groups");
        let by_id = |session_id: &str| {
            sessions
                .iter()
                .find(|session| session["sessionId"] == session_id)
                .expect("session group by id")
        };

        assert_eq!(result["summary"]["input"], 150);
        assert_eq!(result["summary"]["records"], 5);
        assert_eq!(sessions.len(), 5);
        assert_eq!(by_id("session-a")["title"], "最新 AI 标题");
        assert_eq!(by_id("session-b")["title"], "范围外保留标题");
        assert_eq!(by_id("session-c")["title"], "摘要回退标题");
        assert!(by_id("session-d")["title"].is_null());
        assert_eq!(by_id("session-a")["project"], "example-project");
        assert_ne!(by_id("session-a")["key"], by_id("session-e")["key"]);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_key_only_present_for_detail_sources() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-key-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n",
                json!({
                    "timestamp": now,
                    "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
                })
            ),
        )
        .expect("write fixture");

        let aggregate_only = source(root.clone(), "workbuddy", None, false);
        assert!(aggregate_only.get("requests").is_none());

        let detailed = source(root.clone(), "codebuddy-cli", None, true);
        let rows = detailed["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 1);
        // 明细只是附加键，聚合数值与不采集明细时完全一致。
        assert_eq!(detailed["summary"], aggregate_only["summary"]);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_rows_share_the_total_formula_and_sort_newest_first() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-rows-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let record = |timestamp, input, write| {
            json!({
                "timestamp": timestamp,
                "cwd": "/private/example-project",
                "providerData": { "model": "fixture-model" },
                "message": { "usage": {
                    "input_tokens": input,
                    "output_tokens": 2,
                    "cache_read_input_tokens": 5,
                    "cache_write_input_tokens": write
                }}
            })
        };
        // 文件顺序刻意与时间顺序相反，排序必须来自 timestamp。
        fs::write(
            project.join("session-detail.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                record(now - 1_000, 10, 1),
                record(now - 2_000, 20, 2),
                record(now - 3_000, 30, 3),
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "codebuddy-cli", None, true);
        assert_eq!(result["summary"]["records"], 3);
        // input 60 + output 6 + cacheWrite 6；cacheRead 不计入合计。
        assert_eq!(result["summary"]["total"], 72);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["timestamp"], now - 1_000);
        assert_eq!(rows[2]["timestamp"], now - 3_000);
        assert_eq!(rows[0]["model"], "fixture-model");
        // 只暴露 cwd 的 basename，不返回绝对路径。
        assert_eq!(rows[0]["project"], "example-project");
        assert_eq!(rows[0]["sessionId"], "session-detail");
        assert!(rows[0]["title"].is_null());
        assert_eq!(rows[0]["input"], 10);
        assert_eq!(rows[0]["output"], 2);
        assert_eq!(rows[0]["cacheRead"], 5);
        assert_eq!(rows[0]["cacheWrite"], 1);
        assert_eq!(rows[0]["total"], 13);
        // 缓存未命中 = input - cacheRead，与 `summary` 同口径。
        assert_eq!(rows[0]["uncachedInput"], 5);
        // 无 providerData.rawUsage 时思考过程为 0。
        assert_eq!(rows[0]["thinking"], 0);
        let row_total: u64 = rows
            .iter()
            .map(|row| row["total"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(row_total, result["summary"]["total"].as_u64().unwrap_or(0));
        let row_uncached: u64 = rows
            .iter()
            .map(|row| row["uncachedInput"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(
            row_uncached,
            result["summary"]["uncachedInput"].as_u64().unwrap_or(0)
        );

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_window_keeps_only_the_newest_rows() {
        let row = |timestamp| RequestRow {
            timestamp,
            model: "fixture-model".to_string(),
            project: "fixture-project".to_string(),
            session_id: "fixture-session".to_string(),
            title: None,
            usage: Usage {
                input: 1,
                output: 1,
                read: 0,
                write: 0,
            },
            thinking: 0,
        };

        // 触达内存硬上限后只保留最新窗口，且按时间倒序。
        let mut collector = SourceCollector {
            collect_requests: true,
            ..SourceCollector::default()
        };
        for timestamp in 0..=(REQUEST_COLLECT_LIMIT as i64) {
            collector.push_request(row(timestamp));
        }
        assert_eq!(collector.requests.len(), REQUEST_WINDOW);
        assert_eq!(
            collector.requests[0].timestamp,
            REQUEST_COLLECT_LIMIT as i64
        );

        // 未触达硬上限时，输出窗口同样截断到最新 REQUEST_WINDOW 条。
        let mut bounded = SourceCollector {
            collect_requests: true,
            ..SourceCollector::default()
        };
        for timestamp in 0..(REQUEST_WINDOW as i64 + 100) {
            bounded.push_request(row(timestamp));
        }
        let value = bounded.into_value("fixture", 1, "ready");
        let rows = value["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), REQUEST_WINDOW);
        assert_eq!(rows[0]["timestamp"], REQUEST_WINDOW as i64 + 99);
        assert_eq!(rows[REQUEST_WINDOW - 1]["timestamp"], 100);

        // 关闭明细采集时不缓存任何行，也不输出 requests 键。
        let mut off = SourceCollector::default();
        off.push_request(row(1));
        assert!(off
            .into_value("fixture", 1, "ready")
            .get("requests")
            .is_none());
    }

    #[test]
    fn request_detail_window_stays_the_global_newest_after_any_arrival_order() {
        let row = |timestamp| RequestRow {
            timestamp,
            model: "fixture-model".to_string(),
            project: "fixture-project".to_string(),
            session_id: "fixture-session".to_string(),
            title: None,
            usage: Usage {
                input: 1,
                output: 1,
                read: 0,
                write: 0,
            },
            thinking: 0,
        };

        // 文件按 mtime 顺序处理、行内时间戳可以乱序：中途裁剪过之后，后到的
        // 旧行不能占位，后到的新行仍须进入窗口 —— 结果恒等于「全局最新 500」。
        let mut collector = SourceCollector {
            collect_requests: true,
            ..SourceCollector::default()
        };
        for timestamp in 0..=(REQUEST_COLLECT_LIMIT as i64) {
            collector.push_request(row(timestamp));
        }
        collector.push_request(row(-1));
        for timestamp in 10_000..10_100 {
            collector.push_request(row(timestamp));
        }

        let value = collector.into_value("fixture", 1, "ready");
        let rows = value["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), REQUEST_WINDOW);
        assert_eq!(rows[0]["timestamp"], 10_099);
        assert_eq!(rows[99]["timestamp"], 10_000);
        // 裁剪后残留的旧行必须让位：第 101 条是最新一轮保留里的最新一行。
        assert_eq!(rows[100]["timestamp"], REQUEST_COLLECT_LIMIT as i64);
        // 全局最新 500 = 100 条新行 + 上一轮保留里最新的 400 条（4000..=3601）。
        assert_eq!(rows[REQUEST_WINDOW - 1]["timestamp"], 3_601);
        assert!(rows.iter().all(|row| row["timestamp"] != -1));
    }

    #[test]
    fn request_detail_deduplicates_copied_session_history() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-fork-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let record = json!({
            "timestamp": now,
            "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
        });
        fs::write(
            project.join("session-original.jsonl"),
            format!("{}\n", record),
        )
        .expect("write original fixture");
        fs::write(
            project.join("session-forked.jsonl"),
            format!(
                "{}\n{}\n",
                record,
                json!({
                    "timestamp": now + 1_000,
                    "message": { "usage": { "input_tokens": 7, "output_tokens": 2 } }
                })
            ),
        )
        .expect("write forked fixture");
        // 与聚合去重用例相同：固定 mtime，保证原始会话先于副本被处理。
        pin_mtime(
            project.join("session-original.jsonl"),
            std::time::SystemTime::now() - std::time::Duration::from_secs(60),
        );
        pin_mtime(
            project.join("session-forked.jsonl"),
            std::time::SystemTime::now(),
        );

        let result = source(root.clone(), "fixture", None, true);
        assert_eq!(result["summary"]["records"], 2);
        let rows = result["requests"].as_array().expect("request rows");
        // 复制会话重放的记录沿用同一指纹，明细里只出现一次。
        assert_eq!(rows.len(), 2);
        let inputs: Vec<u64> = rows
            .iter()
            .filter_map(|row| row["input"].as_u64())
            .collect();
        assert_eq!(inputs, [7, 10]);
        assert_eq!(rows[0]["sessionId"], "session-forked");
        assert_eq!(rows[1]["sessionId"], "session-original");

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_skips_records_without_timestamp() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-undated-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n{}\n",
                json!({
                    "timestamp": now,
                    "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
                }),
                // 没有 timestamp 的记录仍然计入聚合，但无法排序，不进明细。
                json!({ "message": { "usage": { "input_tokens": 90, "output_tokens": 9 } } }),
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", None, true);
        assert_eq!(result["summary"]["records"], 2);
        assert_eq!(result["summary"]["input"], 100);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["input"], 10);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_backfills_file_title_after_usage() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-title-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        let record = |timestamp| {
            json!({
                "timestamp": timestamp,
                "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
            })
        };
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                json!({ "type": "summary", "summary": "摘要回退标题" }),
                record(now - 1_000),
                // aiTitle 出现在 usage 之后：文件读完后必须回填到所有明细行。
                json!({ "type": "ai-title", "aiTitle": "最新 AI 标题" }),
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", None, true);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["title"], "最新 AI 标题");

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_thinking_prefers_completion_thinking_tokens() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-thinking-priority-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n",
                json!({
                    "timestamp": now,
                    "message": { "usage": { "input_tokens": 10, "output_tokens": 40 } },
                    // 两个来源同时存在时取扁平的 completion_thinking_tokens。
                    "providerData": { "rawUsage": {
                        "completion_thinking_tokens": 7,
                        "completion_tokens_details": { "reasoning_tokens": 3 }
                    }}
                })
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", None, true);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["thinking"], 7);
        assert_eq!(rows[0]["output"], 40);
        // 思考过程只是 output 的拆分，不改变合计口径。
        assert_eq!(rows[0]["total"], result["summary"]["total"]);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_thinking_falls_back_to_reasoning_tokens_and_defaults_to_zero() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-thinking-fallback-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n{}\n",
                json!({
                    "timestamp": now,
                    "message": { "usage": { "input_tokens": 11, "output_tokens": 21 } },
                    // rawUsage 只有思考计数字段时取 OpenAI 形状的 reasoning_tokens。
                    "providerData": { "rawUsage": {
                        "completion_tokens_details": { "reasoning_tokens": 5 }
                    }}
                }),
                json!({
                    "timestamp": now - 1_000,
                    "message": { "usage": { "input_tokens": 10, "output_tokens": 20 } },
                    // rawUsage 缺少思考计数 -> 0；`reasoning` 是思考正文，
                    // 只用来验证它不会被当成计数读取（隐私红线）。
                    "providerData": {
                        "reasoning": "思考正文不得进入明细",
                        "rawUsage": { "prompt_cache_write_tokens": 1 }
                    }
                })
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", None, true);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["thinking"], 5);
        assert_eq!(rows[1]["thinking"], 0);
        assert_eq!(rows[1]["cacheWrite"], 1);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn request_detail_thinking_over_output_saturates_reply_to_zero() {
        // 实测存在 thinking > output 的异常记录：后端如实返回两个原始计数，
        // 前端的 `output.saturating_sub(thinking)` 必须得到 0 而不是负数。
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-detail-thinking-overflow-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n",
                json!({
                    "timestamp": now,
                    "message": { "usage": { "input_tokens": 10, "output_tokens": 2 } },
                    "providerData": { "rawUsage": { "completion_thinking_tokens": 9 } }
                })
            ),
        )
        .expect("write fixture");

        let result = source(root.clone(), "fixture", None, true);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["output"], 2);
        assert_eq!(rows[0]["thinking"], 9);
        let reply = rows[0]["output"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(rows[0]["thinking"].as_u64().unwrap_or(0));
        assert_eq!(reply, 0);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn ide_source_reads_request_usage_and_skips_message_bodies() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-ide-{}-{now}",
            std::process::id()
        ));
        let history = root
            .join("uid")
            .join("CodeBuddyIDE")
            .join("uid")
            .join("history")
            .join("workspace-hash");
        let conv_a = history.join("conv-a");
        let conv_b = history.join("conv-b");
        let messages = conv_a.join("messages");
        fs::create_dir_all(&messages).expect("create ide fixture dirs");
        fs::create_dir_all(&conv_b).expect("create second conversation");

        fs::write(
            history.join("index.json"),
            json!({
                "conversations": [
                    {
                        "id": "conv-a",
                        "name": "IDE 会话标题",
                        "selectedModelId": "deepseek-v4-flash"
                    },
                    {
                        "id": "conv-b",
                        "name": "范围外会话",
                        "selectedModelId": "hy4-preview"
                    }
                ]
            })
            .to_string(),
        )
        .expect("write workspace index");
        fs::write(
            conv_a.join("index.json"),
            json!({
                "messages": [{ "id": "m1", "role": "assistant", "isComplete": true }],
                "requests": [{
                    "id": "req-1",
                    "state": "complete",
                    "startedAt": now,
                    "usage": {
                        "inputTokens": 100,
                        "outputTokens": 20,
                        "cacheTokens": 40,
                        "cachedWriteTokens": 5
                    }
                }]
            })
            .to_string(),
        )
        .expect("write conversation index");
        fs::write(
            conv_b.join("index.json"),
            json!({
                "requests": [{
                    "id": "req-old",
                    "state": "complete",
                    "startedAt": now - 100_000,
                    "usage": {
                        "inputTokens": 999,
                        "outputTokens": 9,
                        "cacheTokens": 1,
                        "cachedWriteTokens": 0
                    }
                }]
            })
            .to_string(),
        )
        .expect("write out-of-range conversation");
        fs::write(
            messages.join("ignored.json"),
            json!({
                "role": "assistant",
                "usage": { "inputTokens": 10_000, "outputTokens": 10_000 }
            })
            .to_string(),
        )
        .expect("write ignored message body");

        let mut projects = HashMap::new();
        projects.insert("conv-a".to_string(), "example-project".to_string());
        let result = ide_source(
            std::slice::from_ref(&root),
            "codebuddy-ide",
            Some(now - 50_000),
            &projects,
            None,
        );

        assert_eq!(result["source"], "codebuddy-ide");
        assert_eq!(result["availability"], "ready");
        assert_eq!(result["filesScanned"], 2);
        assert_eq!(result["summary"]["records"], 1);
        assert_eq!(result["summary"]["input"], 100);
        assert_eq!(result["summary"]["output"], 20);
        assert_eq!(result["summary"]["cacheRead"], 40);
        assert_eq!(result["summary"]["cacheWrite"], 5);
        assert_eq!(result["summary"]["total"], 125);
        assert_eq!(result["summary"]["uncachedInput"], 60);
        assert_eq!(result["models"][0]["key"], "deepseek-v4-flash");
        assert_eq!(result["projects"][0]["key"], "example-project");
        assert_eq!(result["sessions"][0]["sessionId"], "conv-a");
        assert_eq!(result["sessions"][0]["title"], "IDE 会话标题");
        assert_eq!(result["sessions"].as_array().map(Vec::len), Some(1));
        // IDE 来源不是明细来源，响应形状保持不变。
        assert!(result.get("requests").is_none());
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(result["dailyByModel"]["deepseek-v4-flash"][0]["key"], today);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    /// 切号复制会让同一会话散落在多个账号数据目录里：副本整份重放父历史（请求连时间戳
    /// 一起逐字复制）后各自继续追加，会话 id 还会被重随机。统计必须按请求指纹取**并集**：
    /// 父历史不重复累计，各副本复制后各自追加的请求也不丢。
    #[test]
    fn ide_source_merges_copied_session_history_as_a_union() {
        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-ide-copy-{}-{now}",
            std::process::id()
        ));
        let conversation = |uid: &str, conv: &str| {
            root.join(uid)
                .join("VSCode")
                .join(uid)
                .join("history")
                .join("workspace-hash")
                .join(conv)
        };
        let original = conversation("uid-a", "conv-a");
        // 插件侧副本取新 id：目录名与源不同，但起点请求相同。
        let replay = conversation("uid-b", "conv-replay");
        // 另一个账号从同一份历史往下走：两份分叉后各自独有的请求都要保留。
        let fork = conversation("uid-c", "conv-fork");
        for dir in [&original, &replay, &fork] {
            fs::create_dir_all(dir).expect("create conversation dirs");
        }
        let request = |id: &str, input: u64| {
            json!({
                "id": id,
                "state": "complete",
                "startedAt": now,
                "usage": {
                    "inputTokens": input,
                    "outputTokens": 0,
                    "cacheTokens": 0,
                    "cachedWriteTokens": 0
                }
            })
        };
        fs::write(
            original.join("index.json"),
            json!({ "requests": [request("req-1", 100)] }).to_string(),
        )
        .expect("write original conversation");
        fs::write(
            replay.join("index.json"),
            json!({ "requests": [request("req-1", 100), request("req-2", 200)] }).to_string(),
        )
        .expect("write replayed conversation");
        fs::write(
            fork.join("index.json"),
            json!({ "requests": [request("req-1", 100), request("req-3", 400)] }).to_string(),
        )
        .expect("write forked conversation");

        let result = ide_source(
            std::slice::from_ref(&root),
            "codebuddy-ide",
            None,
            &HashMap::new(),
            None,
        );

        assert_eq!(result["filesScanned"], 3);
        // 并集：100 + 200 + 400；重放的 req-1 只算一次，分叉两边独有的请求都在。
        assert_eq!(result["summary"]["records"], 3);
        assert_eq!(result["summary"]["input"], 700);
        assert_eq!(result["summary"]["total"], 700);
        // 同一个会话只出一行，不出现重复副本。
        assert_eq!(result["sessions"].as_array().map(Vec::len), Some(1));

        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn decode_genie_workspace_recovers_unix_project_path() {
        assert_eq!(
            decode_genie_workspace("L1VzZXJzL2FwcGxlL0RvY3VtZW50cy9Qcm9qZWN0L215LWFnZW50")
                .as_deref(),
            Some("/Users/apple/Documents/Project/my-agent")
        );
    }

    #[test]
    fn get_statistics_returns_six_isolated_sources() {
        let value = get_statistics(None);
        let sources = value["sources"].as_array().expect("sources");
        let names: Vec<_> = sources
            .iter()
            .map(|source| source["source"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            [
                "workbuddy",
                "workbuddy-ai",
                "codebuddy-cli",
                "codebuddy-ide",
                "codebuddy-jetbrains",
                "local-relay"
            ]
        );
        // 国际版与国内版是两个独立 source，不合并。
        assert_ne!(sources[0]["source"], sources[1]["source"]);
        // 每个 source 都带三态可用性，且只会是三者之一。
        for source in sources {
            let availability = source["availability"].as_str().expect("availability");
            assert!(
                matches!(availability, "ready" | "no-data" | "not-installed"),
                "{availability} 不是合法可用性"
            );
        }
    }

    #[test]
    fn relay_usage_source_aggregates_ok_records_only() {
        use crate::modules::model_relay::usage_log::{log_path, RelayUsageRecord};
        let dir = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-relay-{}-{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = log_path(&dir);
        let ts1 = 1_767_225_600_000i64;
        let ts2 = ts1 + 86_400_000;
        let ts3 = ts2 + 1_000;
        let mk = |ts: i64, ok: bool, protocol: &str, model: &str, p: u64, c: u64, r: u64, w: u64| RelayUsageRecord {
            v: 1,
            ts,
            ok,
            protocol: protocol.to_string(),
            stream: false,
            requested_model: model.to_string(),
            model: model.to_string(),
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: p + c,
            cache_read_tokens: r,
            cache_write_tokens: w,
            usage_source: (if ok { "upstream" } else { "none" }).to_string(),
            duration_ms: 5,
            status: if ok { 200 } else { 400 },
            error_code: if ok { None } else { Some("channel_reject".into()) },
            credit: None,
            account_id: None,
        };
        let mut raw = String::new();
        for rec in [
            mk(ts1, true, "openai", "m1", 100, 10, 20, 5),
            mk(ts2, false, "openai", "m2", 0, 0, 0, 0),
            mk(ts2, true, "anthropic", "m2", 50, 5, 0, 0),
            mk(ts3, true, "openai", "m1", 30, 3, 0, 0),
        ] {
            raw.push_str(&serde_json::to_string(&rec).unwrap());
            raw.push('\n');
        }
        raw.push_str("{not-json\n");
        fs::write(&path, raw).unwrap();

        let source = relay_usage_source(None, &path);
        assert_eq!(source["source"], "local-relay");
        assert_eq!(source["availability"], "ready");
        assert_eq!(source["filesScanned"], 1);
        assert_eq!(source["parseErrors"], 1);
        assert_eq!(source["summary"]["records"], 3);
        assert_eq!(source["summary"]["input"], 180);
        assert_eq!(source["summary"]["output"], 18);
        assert_eq!(source["summary"]["cacheRead"], 20);
        assert_eq!(source["summary"]["cacheWrite"], 5);
        assert_eq!(source["summary"]["total"], 203);
        assert_eq!(source["coverageStartAt"], ts1);
        assert_eq!(source["coverageEndAt"], ts3);

        let models = source["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        let model_total = |name: &str| {
            models
                .iter()
                .find(|m| m["key"] == name)
                .map(|m| m["total"].as_u64().unwrap())
                .unwrap()
        };
        assert_eq!(model_total("m1"), 148);
        assert_eq!(model_total("m2"), 55);

        let projects = source["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["key"], "接口转换");

        let sessions = source["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        let mut session_ids: Vec<&str> = sessions
            .iter()
            .map(|s| s["sessionId"].as_str().unwrap())
            .collect();
        session_ids.sort_unstable();
        assert_eq!(session_ids, vec!["Anthropic 兼容", "OpenAI 兼容"]);

        let daily = source["daily"].as_array().unwrap();
        assert_eq!(daily.len(), 2);
        let daily_by_model = source["dailyByModel"].as_object().unwrap();
        assert_eq!(daily_by_model.len(), 2);
        assert!(source["hours"].as_array().is_some_and(|h| !h.is_empty()));

        let requests = source["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 3);
        let stamps: Vec<i64> = requests
            .iter()
            .map(|r| r["timestamp"].as_i64().unwrap())
            .collect();
        assert_eq!(stamps, vec![ts3, ts2, ts1]);
        assert_eq!(requests[0]["model"], "m1");

        // cutoff 过滤。
        let filtered = relay_usage_source(Some(ts2), &path);
        assert_eq!(filtered["summary"]["records"], 2);
        assert_eq!(filtered["requests"].as_array().unwrap().len(), 2);

        // 空文件 / 缺失文件。
        let empty_path = log_path(&dir.join("empty"));
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(&empty_path, "").unwrap();
        let empty = relay_usage_source(None, &empty_path);
        assert_eq!(empty["availability"], "no-data");
        assert_eq!(empty["filesScanned"], 1);
        assert_eq!(empty["summary"]["records"], 0);
        let missing = relay_usage_source(None, &dir.join("nope.jsonl"));
        assert_eq!(missing["availability"], "no-data");
        assert_eq!(missing["filesScanned"], 0);
        assert_eq!(missing["summary"]["records"], 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    /// 经本机「接口转换」的自定义模型请求在会话来源里被剔除并计数：
    /// 第三方自定义模型、不带 `custom-local:` 前缀的记录照常计入；
    /// 集合为空（models.json 缺失/无回环条目）时全部计入。
    #[test]
    fn session_sources_exclude_loopback_relay_custom_models_once() {
        assert_eq!(
            relay_loopback_model_id(&json!({
                "providerData": { "requestModelId": "custom-local:relay-model" }
            })),
            Some("relay-model")
        );
        assert_eq!(
            relay_loopback_model_id(&json!({
                "providerData": { "requestModelId": "relay-model" }
            })),
            None
        );
        assert_eq!(
            relay_loopback_model_id(&json!({ "providerData": { "model": "relay-model" } })),
            None
        );

        let now = crate::modules::config::now_ms();
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-relay-exclude-{}-{now}",
            std::process::id()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create fixture dirs");

        let record = |timestamp: i64,
                      model: &str,
                      request_model_id: Option<&str>,
                      input: u64,
                      output: u64,
                      read: u64,
                      write: u64| {
            let mut provider = json!({ "model": model });
            if let Some(request_model_id) = request_model_id {
                provider["requestModelId"] = json!(request_model_id);
            }
            json!({
                "timestamp": timestamp,
                "providerData": provider,
                "message": { "usage": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_input_tokens": read,
                    "cache_write_input_tokens": write
                }}
            })
        };
        let lines = [
            // 经本机接口转换：应剔除（tokens = 100 + 10 + 5 = 115）。
            record(now - 4_000, "relay-model", Some("custom-local:relay-model"), 100, 10, 20, 5),
            // 第三方自定义模型（id 不在回环集合）：计入。
            record(now - 3_000, "fixture-model", Some("custom-local:external-model"), 10, 3, 1, 0),
            // 前缀缺失：即使 id 字符串等于回环条目也不剔除。
            record(now - 2_000, "prefixless-model", Some("relay-model"), 20, 2, 0, 0),
            // 经本机接口转换：应剔除（tokens = 40 + 4 = 44）。
            record(now - 1_000, "relay-model-b", Some("custom-local:relay-model-b"), 40, 4, 0, 0),
        ];
        fs::write(
            project.join("session.jsonl"),
            lines.iter().map(|line| format!("{line}\n")).collect::<String>(),
        )
        .expect("write fixture");

        let relay_ids: HashSet<String> = ["relay-model", "relay-model-b", "unused"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let result = source_with_relay_ids(root.clone(), "workbuddy", None, true, &relay_ids);
        assert_eq!(result["summary"]["records"], 2);
        assert_eq!(result["summary"]["input"], 30);
        assert_eq!(result["summary"]["output"], 5);
        assert_eq!(result["summary"]["total"], 35);
        assert_eq!(result["relayExcluded"]["requests"], 2);
        assert_eq!(result["relayExcluded"]["tokens"], 159);

        let models = result["models"].as_array().expect("models");
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|model| {
            model["key"] != "relay-model" && model["key"] != "relay-model-b"
        }));
        let daily_total: u64 = result["daily"]
            .as_array()
            .expect("daily")
            .iter()
            .map(|point| point["total"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(daily_total, 35);
        let daily_by_model_total: u64 = result["dailyByModel"]
            .as_object()
            .expect("dailyByModel")
            .values()
            .flat_map(|points| points.as_array().expect("model points"))
            .map(|point| point["total"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(daily_by_model_total, 35);
        let rows = result["requests"].as_array().expect("request rows");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| !matches!(
            row["model"].as_str(),
            Some("relay-model" | "relay-model-b")
        )));

        // models.json 不存在 / 没有回环条目：id 集为空，全部计入。
        let all = source_with_relay_ids(root.clone(), "workbuddy", None, false, &HashSet::new());
        assert_eq!(all["summary"]["records"], 4);
        assert_eq!(all["summary"]["total"], 194);
        assert_eq!(all["relayExcluded"]["requests"], 0);
        assert_eq!(all["relayExcluded"]["tokens"], 0);

        fs::remove_dir_all(root).expect("remove fixture");
    }

    /// 国际版数据根缺少 jsonl 根时返回空集，不报错。
    #[test]
    fn ai_source_is_empty_and_error_free_when_roots_are_missing() {
        let value = source_from_roots(&[], "workbuddy-ai", None, false, None, false, &HashSet::new());
        assert_eq!(value["source"], "workbuddy-ai");
        assert_eq!(value["availability"], "not-installed");
        assert_eq!(value["filesScanned"], 0);
        assert_eq!(value["summary"]["input"], 0);
        assert_eq!(value["parseErrors"], 0);
        assert_eq!(value["sessions"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["projects"].as_array().map(Vec::len), Some(0));
    }

    /// 根存在但一个 jsonl 都没有 → 「装了没数据」，不能报「没装」（B3 的 jsonl 同形）。
    #[test]
    fn source_with_existing_root_and_no_files_is_no_data() {
        let value = source_from_roots(&[], "workbuddy", None, false, None, true, &HashSet::new());
        assert_eq!(value["availability"], "no-data");
        assert_eq!(value["filesScanned"], 0);
    }

    fn jetbrains_fixture_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wb-switch-token-stats-jb-{tag}-{}-{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ))
    }

    /// JetBrains 插件的会话索引落在
    /// `<配置根>/<产品><版本>/plugins/coding-copilot-*/…/history/<workspace>/<会话>/index.json`。
    fn plugin_conversation(config_root: &PathBuf, config_dir: &str, conv: &str) -> PathBuf {
        config_root
            .join(config_dir)
            .join("plugins")
            .join("coding-copilot-jetbrains")
            .join("src")
            .join("history")
            .join("workspace-hash")
            .join(conv)
    }

    fn conversation_index(input: u64) -> String {
        json!({
            "requests": [{
                "id": "req-1",
                "state": "complete",
                "startedAt": crate::modules::config::now_ms(),
                "usage": {
                    "inputTokens": input,
                    "outputTokens": 0,
                    "cacheTokens": 0,
                    "cachedWriteTokens": 0
                }
            }]
        })
        .to_string()
    }

    /// A2 + A3：插件会话被扫到并判 `ready`；`<产品><版本>-backup` 迁移残留目录不进结果。
    #[test]
    fn jetbrains_source_scans_plugin_history_and_reports_ready() {
        let base = jetbrains_fixture_dir("ready");
        let config_root = base.join("JetBrains");
        let conversation = plugin_conversation(&config_root, "PyCharm2026.2", "conv-jb");
        let backup_conversation = plugin_conversation(&config_root, "PyCharm2026.2-backup", "conv-bk");
        fs::create_dir_all(&conversation).expect("create plugin conversation dir");
        fs::create_dir_all(&backup_conversation).expect("create backup conversation dir");
        fs::write(conversation.join("index.json"), conversation_index(42))
            .expect("write plugin conversation");
        fs::write(backup_conversation.join("index.json"), conversation_index(999))
            .expect("write backup conversation");

        let roots = crate::modules::jetbrains::jetbrains_plugin_dirs_under(&config_root);
        assert_eq!(roots.len(), 1, "-backup 残留目录必须被排除");

        let value = ide_source(&roots, "codebuddy-jetbrains", None, &HashMap::new(), None);
        assert_eq!(value["source"], "codebuddy-jetbrains");
        assert_eq!(value["filesScanned"], 1);
        assert_eq!(value["availability"], "ready");
        assert_eq!(value["summary"]["records"], 1);
        assert_eq!(value["summary"]["input"], 42, "backup 目录不得被计入");

        let _ = fs::remove_dir_all(&base);
    }

    /// B1 + B2：没装 JetBrains 和「装了 IDE 没装插件」都判 `not-installed`，全 0 不报错。
    #[test]
    fn jetbrains_source_without_plugin_dirs_is_not_installed() {
        let base = jetbrains_fixture_dir("absent");
        let config_root = base.join("JetBrains");
        fs::create_dir_all(config_root.join("PyCharm2026.2")).expect("create product dir");

        let no_ide = crate::modules::jetbrains::jetbrains_plugin_dirs_under(&base.join("NoSuchIde"));
        let no_plugin = crate::modules::jetbrains::jetbrains_plugin_dirs_under(&config_root);
        assert!(no_ide.is_empty(), "配置根不存在即零命中");
        assert!(no_plugin.is_empty(), "没有 plugins/coding-copilot* 即零命中");

        for roots in [no_ide, no_plugin] {
            let value = ide_source(&roots, "codebuddy-jetbrains", None, &HashMap::new(), None);
            assert_eq!(value["availability"], "not-installed");
            assert_eq!(value["filesScanned"], 0);
            assert_eq!(value["summary"]["records"], 0);
            assert_eq!(value["summary"]["input"], 0);
        }

        let _ = fs::remove_dir_all(&base);
    }

    /// B3：插件装了但一个会话索引都没有 → `no-data`（不能判「没装」）。
    #[test]
    fn jetbrains_source_with_plugin_but_no_index_files_is_no_data() {
        let base = jetbrains_fixture_dir("nofiles");
        let config_root = base.join("JetBrains");
        let plugin = config_root
            .join("IdeaIC2026.1")
            .join("plugins")
            .join("coding-copilot-jetbrains");
        fs::create_dir_all(plugin.join("src")).expect("create plugin dir");

        let roots = crate::modules::jetbrains::jetbrains_plugin_dirs_under(&config_root);
        assert_eq!(roots.len(), 1, "插件目录存在即算装了");

        let value = ide_source(&roots, "codebuddy-jetbrains", None, &HashMap::new(), None);
        assert_eq!(value["availability"], "no-data");
        assert_eq!(value["filesScanned"], 0);
        assert_eq!(value["summary"]["records"], 0);

        let _ = fs::remove_dir_all(&base);
    }

    /// B4：扫到索引文件但里面没有可用 usage → 仍 `no-data`，但 `filesScanned` 如实为 1。
    #[test]
    fn jetbrains_source_with_index_without_usage_is_no_data() {
        let base = jetbrains_fixture_dir("nousage");
        let config_root = base.join("JetBrains");
        let conversation = plugin_conversation(&config_root, "IntelliJIdea2026.2", "conv-empty");
        fs::create_dir_all(&conversation).expect("create plugin conversation dir");
        fs::write(conversation.join("index.json"), json!({ "requests": [] }).to_string())
            .expect("write empty conversation");

        let roots = crate::modules::jetbrains::jetbrains_plugin_dirs_under(&config_root);
        let value = ide_source(&roots, "codebuddy-jetbrains", None, &HashMap::new(), None);
        assert_eq!(value["availability"], "no-data");
        assert_eq!(value["filesScanned"], 1);
        assert_eq!(value["summary"]["records"], 0);

        let _ = fs::remove_dir_all(&base);
    }

    /// 多根共享同一个指纹集：国际版两个根之间重放的同一请求只计一次，
    /// 同时第二个根自身的新记录仍要计入（证明第二个根确实被扫了）。
    #[test]
    fn multi_root_source_deduplicates_across_roots() {
        let now = crate::modules::config::now_ms();
        let base = std::env::temp_dir().join(format!(
            "wb-switch-token-stats-multiroot-{}-{now}",
            std::process::id()
        ));
        let projects = base.join("projects");
        let sessions = base.join("sessions");
        fs::create_dir_all(&projects).expect("create projects root");
        fs::create_dir_all(&sessions).expect("create sessions root");
        let replayed = json!({
            "timestamp": now,
            "cwd": "/fixture/example-project",
            "message": { "usage": { "input_tokens": 10, "output_tokens": 3 } }
        });
        fs::write(
            projects.join("session-original.jsonl"),
            format!("{}\n", replayed),
        )
        .expect("write original fixture");
        // 第二个根里的会话重放了同一个请求，并另有一条自己的新请求。
        fs::write(
            sessions.join("session-root-two.jsonl"),
            format!(
                "{}\n{}\n",
                replayed,
                json!({
                    "timestamp": now + 1_000,
                    "message": { "usage": { "input_tokens": 7, "output_tokens": 2 } }
                })
            ),
        )
        .expect("write second-root fixture");
        // 与 source_deduplicates_copied_session_history 同理：毫秒级 mtime 并列时
        // 顺序退化为 readdir，重放记录可能先被第二个根认领。pin 住 mtime 让
        // 原始会话先处理，断言才稳定。
        pin_mtime(
            projects.join("session-original.jsonl"),
            std::time::SystemTime::now() - std::time::Duration::from_secs(60),
        );
        pin_mtime(
            sessions.join("session-root-two.jsonl"),
            std::time::SystemTime::now(),
        );

        let result = source_from_roots(
            &[projects.clone(), sessions.clone()],
            "workbuddy-ai",
            None,
            false,
            None,
            true,
            &HashSet::new(),
        );
        // 两个根都被扫到；重放记录计一次，第二个根的新记录另计一次。
        assert_eq!(result["filesScanned"], 2);
        assert_eq!(result["summary"]["records"], 2);
        assert_eq!(result["summary"]["input"], 17);
        assert_eq!(result["summary"]["output"], 5);
        fs::remove_dir_all(base).expect("remove fixture");
    }

    /// 候选根按档位不同：国内版单根，国际版双根（无 projects/ 时只扫 sessions/）。
    #[test]
    fn jsonl_root_candidates_differ_by_variant() {
        let root = PathBuf::from("/tmp/wb-root");
        assert_eq!(
            jsonl_root_candidates(WbVariant::Cn, &root),
            vec![PathBuf::from("/tmp/wb-root/projects")]
        );
        assert_eq!(
            jsonl_root_candidates(WbVariant::Ai, &root),
            vec![
                PathBuf::from("/tmp/wb-root/projects"),
                PathBuf::from("/tmp/wb-root/sessions")
            ]
        );
    }

    /// 进度分母必须是真实文件数：首帧 `(0,total)`、每个文件推进一格、末帧
    /// `(total,total)` 且全程不回退——否则前端进度条永远到不了 100%。
    #[test]
    fn progress_advances_once_per_scanned_file() {
        let root = std::env::temp_dir().join(format!(
            "wb-switch-token-progress-{}-{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ));
        let project = root.join("fixture-project");
        fs::create_dir_all(project.join("session").join("subagents")).expect("create fixture dirs");
        let record = json!({
            "timestamp": crate::modules::config::now_ms(),
            "providerData": {
                "model": "fixture-model",
                "usage": { "inputTokens": 1, "outputTokens": 1 }
            },
            "message": { "usage": { "input_tokens": 1, "output_tokens": 1 } }
        });
        fs::write(project.join("session.jsonl"), format!("{record}\n")).expect("write parent");
        fs::write(
            project
                .join("session")
                .join("subagents")
                .join("agent-a.jsonl"),
            format!("{record}\n"),
        )
        .expect("write subagent");

        let seen: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let callback = |done: usize, total: usize| seen.borrow_mut().push((done, total));

        let total = count_files(std::slice::from_ref(&root));
        assert_eq!(total, 2, "父正文 + 1 个子 agent 日志");
        let scan = ScanProgress::new(&callback, total);
        let _ = source_from_roots(
            std::slice::from_ref(&root),
            "fixture",
            None,
            false,
            Some(&scan),
            true,
            &HashSet::new(),
        );

        let frames = seen.borrow();
        assert_eq!(frames.first(), Some(&(0, 2)), "首帧必须报 0/total");
        assert_eq!(frames.last(), Some(&(2, 2)), "末帧必须报满");
        assert_eq!(frames.len(), 1 + total, "首帧 + 每个文件恰好一帧，不得漏计/多计");
        assert!(
            frames.windows(2).all(|pair| pair[1].0 >= pair[0].0 && pair[1].1 == pair[0].1),
            "进度不得回退、分母不得漂移：{frames:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// S3 反例：预枚举 1000、实际只扫到 995（日志被清理/轮转）。
    /// 旧实现 `.min(total)` 只钳上界，末帧停在 `(995,1000)`，前端 running 转
    /// false 后不再刷新 → 进度条永远 99%。`finish()` 必须无条件补到 100%。
    #[test]
    fn progress_finishes_at_total_when_fewer_files_survive() {
        let seen: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let callback = |done: usize, total: usize| seen.borrow_mut().push((done, total));

        let total = 1000usize;
        let scanned = 995usize;
        let scan = ScanProgress::new(&callback, total);
        for _ in 0..scanned {
            scan.advance();
        }
        // 修复前：末帧卡在 995/1000，永远不会自己走到 100%。
        assert_eq!(seen.borrow().last(), Some(&(scanned, total)));

        scan.finish();

        let frames = seen.borrow();
        assert_eq!(frames.first(), Some(&(0, total)), "首帧必须报 0/total");
        assert_eq!(frames.last(), Some(&(total, total)), "末帧必须必达 100%");
        assert_eq!(frames.len(), 1 + scanned + 1, "首帧 + 995 次 advance + 收口帧");
        assert!(
            frames.windows(2).all(|pair| pair[1].0 >= pair[0].0 && pair[1].1 == total),
            "进度单调不回退、分母恒为预枚举快照：{frames:?}"
        );
        assert!(
            frames.iter().all(|&(done, denominator)| done <= denominator),
            "分子不得越过分母：{frames:?}"
        );
    }

    /// `finish()` 无条件且幂等：已经到 100% 或分母为 0 时也不回退、不越界。
    #[test]
    fn progress_finish_is_idempotent_and_never_regresses() {
        let seen: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let callback = |done: usize, total: usize| seen.borrow_mut().push((done, total));

        let scan = ScanProgress::new(&callback, 3);
        for _ in 0..3 {
            scan.advance();
        }
        scan.finish();
        scan.finish();
        let frames = seen.borrow();
        assert_eq!(frames.last(), Some(&(3, 3)), "重复收口仍停在 100%");
        assert!(
            frames.windows(2).all(|pair| pair[1].0 >= pair[0].0 && pair[1].1 == 3),
            "进度不得回退：{frames:?}"
        );

        let zero_seen: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let zero_callback = |done: usize, total: usize| zero_seen.borrow_mut().push((done, total));
        let zero = ScanProgress::new(&zero_callback, 0);
        zero.advance();
        zero.finish();
        assert_eq!(zero_seen.borrow().last(), Some(&(0, 0)), "空扫描末帧仍是 0/0");
    }

    /// 端到端接线：生产入口 `get_statistics_with_progress` 必须真的调用
    /// `finish()`，最后一帧恒定 `(total,total)`，全程分母一致、分子不回退。
    #[test]
    fn get_statistics_with_progress_ends_at_100_percent() {
        let seen: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let callback = |done: usize, total: usize| seen.borrow_mut().push((done, total));
        let _ = get_statistics_with_progress(None, Some(&callback));

        let frames = seen.borrow();
        assert!(frames.len() >= 2, "首帧 + 收口帧必须都在: {frames:?}");
        let total = frames[0].1;
        assert_eq!(frames.first(), Some(&(0, total)), "首帧报 0/total");
        assert_eq!(frames.last(), Some(&(total, total)), "生产入口末帧必须必达 100%");
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[1].0 >= pair[0].0 && pair[1].1 == total),
            "进度不得回退、分母不得漂移：{frames:?}"
        );
        assert!(
            frames.iter().all(|&(done, denominator)| done <= denominator),
            "分子不得越过分母：{frames:?}"
        );
    }
    // ---------- Token 统计文件级缓存 ----------

    fn cached_source_for_test(
        roots: &[PathBuf],
        name: &str,
        detail: bool,
        relay_ids: &HashSet<String>,
        cache_path: &Path,
    ) -> Value {
        let mut cache = StatsCache::load(cache_path.to_path_buf(), relay_ids);
        let root_exists = roots.iter().any(|root| root.is_dir());
        let value = source_from_roots_with_cache(
            roots,
            name,
            None,
            detail,
            None,
            root_exists,
            relay_ids,
            Some(&mut cache),
        );
        cache.save();
        value
    }

    fn cache_base_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wb-switch-token-cache-{tag}-{}-{}",
            std::process::id(),
            crate::modules::config::now_ms()
        ))
    }

    /// 缓存扫描结果必须与无缓存逐行扫描逐字段一致（含子 agent、标题、坏行、切号副本去重）。
    #[test]
    fn stats_cache_matches_uncached_scan_and_reuses_unchanged_files() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("parity");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(project.join("session").join("subagents")).expect("create dirs");
        let record = |ts: i64, input: u64, output: u64, model: &str| {
            json!({
                "timestamp": ts,
                "cwd": "/fixture/example-project",
                "providerData": { "model": model, "usage": { "inputTokens": input, "outputTokens": output } },
                "message": { "usage": { "input_tokens": input, "output_tokens": output } }
            })
        };
        let replayed = record(now - 5_000, 10, 2, "m-a");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n{}\nnot-json\n{{\"a\":1,}}\n\n{}\n",
                record(now - 3_000, 10, 2, "m-a"),
                json!({"aiTitle": "标题"}),
                record(now - 2_000, 20, 4, "m-b")
            ),
        )
        .expect("write session");
        fs::write(
            project
                .join("session")
                .join("subagents")
                .join("agent-a.jsonl"),
            format!("{}\n", record(now - 1_000, 30, 6, "m-a")),
        )
        .expect("write sidecar");
        // 切号副本：重放旧记录 + 自己新增一条；mtime 最新，所以重放记录归原始会话。
        fs::write(
            project.join("copy.jsonl"),
            format!(
                "{}\n{}\n",
                replayed,
                record(now - 500, 50, 5, "m-c")
            ),
        )
        .expect("write copy");
        pin_mtime(
            project.join("session.jsonl"),
            std::time::SystemTime::now() - std::time::Duration::from_secs(120),
        );
        pin_mtime(
            project
                .join("session")
                .join("subagents")
                .join("agent-a.jsonl"),
            std::time::SystemTime::now() - std::time::Duration::from_secs(60),
        );

        let ids = HashSet::new();
        let baseline = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        let cache_path = base.join("token_stats_cache.json");
        let roots = [root.clone()];

        let cold = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        assert_eq!(cold, baseline, "冷缓存首次扫描应与无缓存一致");
        assert!(cache_path.exists(), "扫描后应写出缓存文件");
        let persisted: Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        assert_eq!(persisted["version"], json!(STATS_CACHE_VERSION));
        assert_eq!(
            persisted["entries"].as_object().map(|entries| entries.len()),
            Some(3)
        );

        // 第二次从磁盘加载缓存：结果仍与无缓存一致。
        let warm = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        assert_eq!(warm, baseline, "命中缓存的重扫应与无缓存一致");

        // 缓存确实生效：保持 size/mtime 不变改写文件内容，结果应仍是缓存值。
        let session_path = project.join("session.jsonl");
        let original_mtime = fs::metadata(&session_path).unwrap().modified().unwrap();
        let original_len = fs::metadata(&session_path).unwrap().len();
        let tampered = fs::read_to_string(&session_path)
            .unwrap()
            .replace("\"input_tokens\":10", "\"input_tokens\":99");
        assert_eq!(tampered.len() as u64, original_len, "等长改写");
        fs::write(&session_path, tampered).unwrap();
        pin_mtime(session_path.clone(), original_mtime);
        let cached_hit = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        assert_eq!(cached_hit, baseline, "size/mtime 未变应直接复用缓存");

        let _ = fs::remove_dir_all(&base);
    }

    /// 内容变更（size 或 mtime 变化）会触发重解析；明细模式与无缓存一致。
    #[test]
    fn stats_cache_reparses_on_size_or_mtime_change() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("invalidate");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create dirs");
        let session_path = project.join("session.jsonl");
        let ts = now - 5_000;
        let make = |input: u64| {
            format!(
                "{}\n",
                json!({
                    "timestamp": ts,
                    "message": { "usage": { "input_tokens": input, "output_tokens": 2 } }
                })
            )
        };
        fs::write(&session_path, make(10)).expect("write session");
        let ids = HashSet::new();
        let cache_path = base.join("token_stats_cache.json");
        let roots = [root.clone()];

        let baseline_before = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        let cold = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        assert_eq!(cold, baseline_before);
        let original_mtime = fs::metadata(&session_path).unwrap().modified().unwrap();
        let original_len = fs::metadata(&session_path).unwrap().len();

        // 等长改写 + 还原 mtime → 命中缓存（仍返回旧值 10）。
        fs::write(&session_path, make(99)).expect("rewrite same length");
        assert_eq!(fs::metadata(&session_path).unwrap().len(), original_len);
        pin_mtime(session_path.clone(), original_mtime);
        let stale = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        assert_eq!(stale["summary"]["input"], json!(10), "size/mtime 不变应复用缓存");

        // mtime 变化 → 重解析，与无缓存一致（新值 99）。
        pin_mtime(
            session_path.clone(),
            original_mtime + std::time::Duration::from_secs(2),
        );
        let fresh = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        let uncached_fresh = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        assert_eq!(fresh, uncached_fresh);
        assert_eq!(fresh["summary"]["input"], json!(99));

        // 追加一条（size 变化）→ 重解析并计入两条。
        let mut content = make(99);
        content.push_str(&format!(
            "{}\n",
            json!({
                "timestamp": ts + 1_000,
                "message": { "usage": { "input_tokens": 5, "output_tokens": 1 } }
            })
        ));
        fs::write(&session_path, content).expect("append record");
        let appended = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
        let uncached_appended = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        assert_eq!(appended, uncached_appended);
        assert_eq!(appended["summary"]["input"], json!(104));

        // 明细模式（detail=true）不能复用 detail=false 的缓存，必须补出请求行。
        let detail_baseline = source_with_relay_ids(root.clone(), "codebuddy-cli", None, true, &ids);
        let detail_cached =
            cached_source_for_test(&roots, "codebuddy-cli", true, &ids, &cache_path);
        assert_eq!(detail_cached, detail_baseline);
        assert_eq!(
            detail_cached["requests"].as_array().map(Vec::len),
            Some(2)
        );
        let detail_again = cached_source_for_test(&roots, "codebuddy-cli", true, &ids, &cache_path);
        assert_eq!(detail_again, detail_baseline);

        let _ = fs::remove_dir_all(&base);
    }

    /// 接口转换模型 id 集变化（用户增删了回环模型）会让剔除规则失效 → 缓存自动重解析。
    #[test]
    fn stats_cache_invalidates_when_relay_ids_change() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("relay");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n{}\n",
                json!({
                    "timestamp": now - 2_000,
                    "providerData": {
                        "model": "relay-model",
                        "requestModelId": "custom-local:relay-loop",
                        "usage": { "inputTokens": 10, "outputTokens": 1 }
                    }
                }),
                json!({
                    "timestamp": now - 1_000,
                    "providerData": { "model": "normal-model", "usage": { "inputTokens": 7, "outputTokens": 2 } }
                })
            ),
        )
        .expect("write fixture");
        let with_relay: HashSet<String> = ["relay-loop".to_string()].into_iter().collect();
        let without_relay = HashSet::new();
        let cache_path = base.join("token_stats_cache.json");
        let roots = [root.clone()];

        let expect_with = source_with_relay_ids(root.clone(), "workbuddy", None, false, &with_relay);
        let expect_without =
            source_with_relay_ids(root.clone(), "workbuddy", None, false, &without_relay);
        assert_eq!(expect_with["summary"]["records"], json!(1));
        assert_eq!(expect_with["relayExcluded"]["requests"], json!(1));
        assert_eq!(expect_without["summary"]["records"], json!(2));
        assert_eq!(expect_without["relayExcluded"]["requests"], json!(0));

        assert_eq!(
            cached_source_for_test(&roots, "workbuddy", false, &with_relay, &cache_path),
            expect_with
        );
        assert_eq!(
            cached_source_for_test(&roots, "workbuddy", false, &without_relay, &cache_path),
            expect_without
        );
        assert_eq!(
            cached_source_for_test(&roots, "workbuddy", false, &with_relay, &cache_path),
            expect_with
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// 损坏/未知版本的缓存文件必须被静默丢弃并重新解析，结果与无缓存一致。
    #[test]
    fn stats_cache_discards_corrupt_or_unknown_version_cache() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("corrupt");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create dirs");
        fs::write(
            project.join("session.jsonl"),
            format!(
                "{}\n",
                json!({
                    "timestamp": now - 1_000,
                    "message": { "usage": { "input_tokens": 12, "output_tokens": 3 } }
                })
            ),
        )
        .expect("write fixture");
        let ids = HashSet::new();
        let baseline = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        let cache_path = base.join("token_stats_cache.json");
        let roots = [root.clone()];

        for garbage in [
            "not-json".to_string(),
            "{}".to_string(),
            json!({"version": 999, "entries": {}}).to_string(),
            json!({"version": STATS_CACHE_VERSION, "entries": {"bad": 1}}).to_string(),
        ] {
            fs::write(&cache_path, garbage).expect("write garbage cache");
            let result = cached_source_for_test(&roots, "workbuddy", false, &ids, &cache_path);
            assert_eq!(result, baseline);
            let repaired: Value =
                serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
            assert_eq!(repaired["version"], json!(STATS_CACHE_VERSION));
        }

        let _ = fs::remove_dir_all(&base);
    }

    /// 缓存路径也必须按文件逐个推进扫描进度（首帧 0/total，末帧 total/total，不回退）。
    #[test]
    fn stats_cache_progress_advances_once_per_file() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("progress");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create dirs");
        let record = json!({
            "timestamp": now - 1_000,
            "message": { "usage": { "input_tokens": 1, "output_tokens": 1 } }
        });
        fs::write(project.join("a.jsonl"), format!("{record}\n")).expect("write a");
        fs::write(project.join("b.jsonl"), format!("{record}\n")).expect("write b");
        let ids = HashSet::new();
        let cache_path = base.join("token_stats_cache.json");

        for _round in 0..2 {
            let seen: std::cell::RefCell<Vec<(usize, usize)>> =
                std::cell::RefCell::new(Vec::new());
            let callback = |done: usize, total: usize| seen.borrow_mut().push((done, total));
            let scan = ScanProgress::new(&callback, 2);
            let mut cache = StatsCache::load(cache_path.clone(), &ids);
            let _ = source_from_roots_with_cache(
                std::slice::from_ref(&root),
                "workbuddy",
                None,
                false,
                Some(&scan),
                true,
                &ids,
                Some(&mut cache),
            );
            cache.save();
            let frames = seen.borrow();
            assert_eq!(frames.first(), Some(&(0, 2)));
            assert_eq!(frames.last(), Some(&(2, 2)));
            assert_eq!(frames.len(), 3);
            assert!(frames.windows(2).all(|pair| pair[1].0 >= pair[0].0));
        }

        let _ = fs::remove_dir_all(&base);
    }

    /// 含非法 UTF-8 行：缓存路径与无缓存路径口径一致（跳过坏行计 1 次 parseError 并继续后续行），
    /// 且读异常的文件不落缓存（下次扫描重试）。
    #[test]
    fn stats_cache_matches_uncached_on_invalid_utf8_lines() {
        let now = crate::modules::config::now_ms();
        let base = cache_base_dir("utf8");
        let root = base.join("root");
        let project = root.join("fixture-project");
        fs::create_dir_all(&project).expect("create dirs");
        let rec = |ts: i64, input: u64| {
            json!({
                "timestamp": ts,
                "message": { "usage": { "input_tokens": input, "output_tokens": 1 } }
            })
            .to_string()
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(rec(now - 2_000, 10).as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(&[0xFF, 0xFE, b'\n']);
        bytes.extend_from_slice(rec(now - 1_000, 20).as_bytes());
        bytes.push(b'\n');
        fs::write(project.join("session.jsonl"), bytes).expect("write invalid utf8 fixture");

        let ids = HashSet::new();
        let baseline = source_with_relay_ids(root.clone(), "workbuddy", None, false, &ids);
        assert_eq!(baseline["summary"]["records"], json!(2));
        assert_eq!(baseline["parseErrors"], json!(1));
        let cache_path = base.join("token_stats_cache.json");
        let cached = cached_source_for_test(&[root.clone()], "workbuddy", false, &ids, &cache_path);
        assert_eq!(cached, baseline);
        assert!(
            !cache_path.exists(),
            "含读错误的文件不应写入缓存，下次扫描需要重试"
        );
        let _ = fs::remove_dir_all(&base);
    }

}
