//! 接口转换调用记录（`store_dir/relay_usage.jsonl`）：脱敏记录 + 容量压缩 + 读取。
//!
//! 记录**不含**请求/响应正文、本地 token、账号名/uid/access_token 或上游原始错误文本。

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

pub const MAX_RECORDS: usize = 10_000;
pub const RETENTION_DAYS: i64 = 90;
pub const COMPACT_TO: usize = 5_000;

pub fn log_path(store_dir: &Path) -> PathBuf {
    store_dir.join("relay_usage.jsonl")
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RelayUsageRecord {
    pub v: u8,
    pub ts: i64,
    pub ok: bool,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub requested_model: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub usage_source: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// 上游响应 `usage.credit` 报告的实际扣减积分；缺省 = 上游未返回或旧记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<f64>,
    /// 发起该请求时绑定的扣费账号 id（历史记录没有，归到当前绑定账号）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UpstreamUsage {
    pub prompt: u64,
    pub completion: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// 上游 `usage.credit`：本次请求实际消耗的积分。
    pub credit: Option<f64>,
    /// 本分片是否携带 token 字段（prompt/completion/cache）。仅带 `credit` 的分片为 false，
    /// 合并时不能用它把已收到的 token 覆盖成 0。
    pub has_tokens: bool,
}

const PROMPT_ALIASES: [&str; 4] = [
    "prompt_tokens",
    "input_tokens",
    "promptTokens",
    "inputTokens",
];
const COMPLETION_ALIASES: [&str; 4] = [
    "completion_tokens",
    "output_tokens",
    "completionTokens",
    "outputTokens",
];
const CACHE_READ_ALIASES: [&str; 2] = ["cache_read_input_tokens", "cacheReadInputTokens"];
const CACHE_WRITE_ALIASES: [&str; 3] = [
    "cache_creation_input_tokens",
    "cache_write_input_tokens",
    "cache_write_tokens",
];

fn nonneg_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn nonneg_f64(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn object_field(
    object: &serde_json::Map<String, Value>,
    aliases: &[&str],
) -> Option<u64> {
    aliases
        .iter()
        .find_map(|key| object.get(*key).and_then(nonneg_u64))
}

fn nested_cached_tokens(object: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
    object
        .get(key)
        .and_then(Value::as_object)
        .and_then(|details| details.get("cached_tokens").and_then(nonneg_u64))
}

/// 接受「含 usage 的对象」或 usage 对象本身；别名集按 spec 固定，后续只需改本函数。
pub(crate) fn parse_openai_usage(value: &Value) -> Option<UpstreamUsage> {
    let outer = value.as_object()?;
    let object = outer
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(outer);

    let mut usage = UpstreamUsage::default();
    let mut found = false;
    let mut has_tokens = false;
    if let Some(prompt) = object_field(object, &PROMPT_ALIASES) {
        usage.prompt = prompt;
        found = true;
        has_tokens = true;
    }
    if let Some(completion) = object_field(object, &COMPLETION_ALIASES) {
        usage.completion = completion;
        found = true;
        has_tokens = true;
    }
    let cache_read = nested_cached_tokens(object, "prompt_tokens_details")
        .or_else(|| object_field(object, &CACHE_READ_ALIASES))
        .or_else(|| nested_cached_tokens(object, "input_tokens_details"));
    if let Some(cache_read) = cache_read {
        usage.cache_read = cache_read;
        found = true;
        has_tokens = true;
    }
    if let Some(cache_write) = object_field(object, &CACHE_WRITE_ALIASES) {
        usage.cache_write = cache_write;
        found = true;
        has_tokens = true;
    }
    if let Some(credit) = object.get("credit").and_then(nonneg_f64) {
        usage.credit = Some(credit);
        found = true;
    }
    usage.has_tokens = has_tokens;
    found.then_some(usage)
}

/// 合并同一流里多次到达的 usage：只有携带 token 字段的分片才覆盖 token（取最新一份），
/// 仅带 `credit` 的分片只累加积分——否则会把已收到的 prompt/completion 归零。
/// 积分按各片累加（上游可能在多个分片里分别携带本次 `credit`，与参考实现同口径）。
pub(crate) fn merge_upstream_usage(
    prev: Option<UpstreamUsage>,
    next: UpstreamUsage,
) -> UpstreamUsage {
    let Some(prev) = prev else {
        return next;
    };
    let mut merged = prev;
    if next.has_tokens {
        merged.prompt = next.prompt;
        merged.completion = next.completion;
        merged.cache_read = next.cache_read;
        merged.cache_write = next.cache_write;
        merged.has_tokens = true;
    }
    merged.credit = match (prev.credit, next.credit) {
        (Some(a), Some(b)) => Some(a + b),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    merged
}

struct LogState {
    records: usize,
    max_records: usize,
    compact_to: usize,
    retention_days: i64,
}

pub struct RelayUsageLog {
    path: PathBuf,
    state: Mutex<LogState>,
}

fn count_lines(path: &Path) -> usize {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    BufReader::new(file)
        .lines()
        .filter(|line| line.as_ref().map(|l| !l.trim().is_empty()).unwrap_or(false))
        .count()
}

impl RelayUsageLog {
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub fn new(store_dir: &Path) -> Arc<Self> {
        Self::with_limits(store_dir, MAX_RECORDS, COMPACT_TO, RETENTION_DAYS)
    }

    pub(crate) fn with_limits(
        store_dir: &Path,
        max_records: usize,
        compact_to: usize,
        retention_days: i64,
    ) -> Arc<Self> {
        let path = log_path(store_dir);
        let records = count_lines(&path);
        Arc::new(Self {
            path,
            state: Mutex::new(LogState {
                records,
                max_records,
                compact_to,
                retention_days,
            }),
        })
    }

    /// 进程内串行、永不 panic、永不向调用方返回错（统计失败不影响转发）。
    pub fn record(&self, record: &RelayUsageRecord) {
        let Ok(mut line) = serde_json::to_string(record) else {
            eprintln!("[relay_usage] 序列化记录失败");
            return;
        };
        line.push('\n');
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(parent) = self.path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("[relay_usage] 创建目录失败: {e}");
                return;
            }
        }
        let opened = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path);
        let mut file = match opened {
            Ok(file) => file,
            Err(e) => {
                eprintln!("[relay_usage] 打开记录文件失败: {e}");
                return;
            }
        };
        if let Err(e) = file.write_all(line.as_bytes()) {
            eprintln!("[relay_usage] 写入记录失败: {e}");
            return;
        }
        drop(file);
        state.records = state.records.saturating_add(1);
        if state.records > state.max_records {
            compact_log(&self.path, &mut state);
        }
    }
}

fn compact_log(path: &Path, state: &mut LogState) {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("[relay_usage] 压缩读取失败: {e}");
            state.records = 0;
            return;
        }
    };
    let now = crate::modules::config::now_ms();
    let cutoff = now.saturating_sub(state.retention_days.saturating_mul(86_400_000));
    let mut kept: Vec<String> = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<RelayUsageRecord>(trimmed) else {
            continue;
        };
        if record.ts < cutoff {
            continue;
        }
        kept.push(trimmed.to_string());
    }
    if kept.len() > state.compact_to {
        let drop_count = kept.len() - state.compact_to;
        kept.drain(..drop_count);
    }
    let mut content = kept.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    match crate::modules::config::atomic_write(path, &content) {
        Ok(()) => {
            state.records = kept.len();
        }
        Err(e) => {
            eprintln!("[relay_usage] 压缩写回失败: {e}");
            state.records = count_lines(path);
        }
    }
}

/// 返回 (ok==true 的记录, parse_errors)。cutoff_ms = Some(t) 时只保留 ts >= t。
/// 文件不存在 → (vec![], 0)。
pub(crate) fn read_ok_records(
    path: &Path,
    cutoff_ms: Option<i64>,
) -> (Vec<RelayUsageRecord>, usize) {
    let Ok(file) = File::open(path) else {
        return (Vec::new(), 0);
    };
    let mut records = Vec::new();
    let mut parse_errors = 0usize;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            parse_errors += 1;
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<RelayUsageRecord>(trimmed) {
            Ok(record) => {
                if !record.ok {
                    continue;
                }
                if let Some(min_ts) = cutoff_ms {
                    if record.ts < min_ts {
                        continue;
                    }
                }
                records.push(record);
            }
            Err(_) => parse_errors += 1,
        }
    }
    (records, parse_errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wb-relay-usage-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(ts: i64, ok: bool, model: &str) -> RelayUsageRecord {
        RelayUsageRecord {
            v: 1,
            ts,
            ok,
            protocol: "openai".to_string(),
            stream: false,
            requested_model: model.to_string(),
            model: model.to_string(),
            prompt_tokens: 10,
            completion_tokens: 4,
            total_tokens: 14,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            usage_source: "upstream".to_string(),
            duration_ms: 1,
            status: 200,
            error_code: None,
            credit: None,
            account_id: None,
        }
    }

    #[test]
    fn parse_openai_usage_aliases_and_shapes() {
        assert_eq!(
            parse_openai_usage(&json!({"prompt_tokens": 10, "completion_tokens": 4})),
            Some(UpstreamUsage {
                prompt: 10,
                completion: 4,
                cache_read: 0,
                cache_write: 0,
                credit: None,
                has_tokens: true,
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"input_tokens": 7, "output_tokens": 3}})),
            Some(UpstreamUsage {
                prompt: 7,
                completion: 3,
                cache_read: 0,
                cache_write: 0,
                credit: None,
                has_tokens: true,
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 60},
                "cache_creation_input_tokens": 5
            }})),
            Some(UpstreamUsage {
                prompt: 100,
                completion: 20,
                cache_read: 60,
                cache_write: 5,
                credit: None,
                has_tokens: true,
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"cache_read_input_tokens": 9, "inputTokens": "11", "outputTokens": "2"})),
            Some(UpstreamUsage {
                prompt: 11,
                completion: 2,
                cache_read: 9,
                cache_write: 0,
                credit: None,
                has_tokens: true,
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"input_tokens_details": {"cached_tokens": 3}, "cache_write_tokens": 2})),
            Some(UpstreamUsage {
                prompt: 0,
                completion: 0,
                cache_read: 3,
                cache_write: 2,
                credit: None,
                has_tokens: true,
            })
        );
        // 全缺 → None；全 0 仍视为有效。
        assert_eq!(parse_openai_usage(&json!({})), None);
        assert_eq!(parse_openai_usage(&json!({"usage": {}})), None);
        assert_eq!(parse_openai_usage(&json!({"foo": 1})), None);
        assert_eq!(parse_openai_usage(&json!(null)), None);
        assert_eq!(
            parse_openai_usage(&json!({"prompt_tokens": 0, "completion_tokens": 0})),
            Some(UpstreamUsage {
                has_tokens: true,
                ..UpstreamUsage::default()
            })
        );
        // 负数/非数字字符串忽略。
        assert_eq!(
            parse_openai_usage(&json!({"prompt_tokens": -1, "completion_tokens": "x"})),
            None
        );
    }

    #[test]
    fn parse_credit_and_merge_stream_credit() {
        assert_eq!(
            parse_openai_usage(&json!({"usage": {
                "prompt_tokens": 10,
                "completion_tokens": 4,
                "credit": 0.31
            }})),
            Some(UpstreamUsage {
                prompt: 10,
                completion: 4,
                cache_read: 0,
                cache_write: 0,
                credit: Some(0.31),
                has_tokens: true,
            })
        );
        // 字符串数字 / 0 积分 / 只有 credit 的分片都识别。
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"credit": "2.50"}})),
            Some(UpstreamUsage {
                credit: Some(2.5),
                ..UpstreamUsage::default()
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"credit": 0}})).map(|u| u.credit),
            Some(Some(0.0))
        );
        // 负值 / 非数字忽略；缺 credit 时仍为 None。
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"credit": -1, "input_tokens": 3}})),
            Some(UpstreamUsage {
                prompt: 3,
                has_tokens: true,
                ..UpstreamUsage::default()
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"credit": "x", "input_tokens": 3}})),
            Some(UpstreamUsage {
                prompt: 3,
                has_tokens: true,
                ..UpstreamUsage::default()
            })
        );
        assert_eq!(
            parse_openai_usage(&json!({"usage": {"credit": "inf"}})),
            None
        );

        // 只有 credit 的分片 has_tokens=false，不会覆盖已有 token。
        let credit_only = parse_openai_usage(&json!({"usage": {"credit": 0.7}})).unwrap();
        assert!(!credit_only.has_tokens);

        // 流式多分片：token 取最新，credit 累加；只有一侧有 credit 时保留已有值。
        let first = UpstreamUsage {
            prompt: 10,
            completion: 1,
            cache_read: 0,
            cache_write: 0,
            credit: Some(0.2),
            has_tokens: true,
        };
        let mut second = first;
        second.completion = 4;
        second.credit = Some(0.3);
        let merged = merge_upstream_usage(Some(first), second);
        assert_eq!(merged.completion, 4);
        assert_eq!(merged.credit, Some(0.5));
        let mut no_credit = first;
        no_credit.credit = None;
        assert_eq!(merge_upstream_usage(Some(first), no_credit).credit, Some(0.2));
        assert_eq!(merge_upstream_usage(None, first).credit, Some(0.2));

        // 后到的 credit-only 分片：保留先到的 prompt/completion/cache，只把积分累加上去。
        let after_credit_only = merge_upstream_usage(Some(first), credit_only);
        assert_eq!(after_credit_only.prompt, 10);
        assert_eq!(after_credit_only.completion, 1);
        assert!((after_credit_only.credit.unwrap() - 0.9).abs() < 1e-9);
        assert!(after_credit_only.has_tokens);
        // 再往后的 token 分片仍能覆盖 token，并继续累加积分。
        let last = parse_openai_usage(&json!({"usage": {
            "prompt_tokens": 12,
            "completion_tokens": 6,
            "credit": 0.1
        }}))
        .unwrap();
        let final_usage = merge_upstream_usage(Some(after_credit_only), last);
        assert_eq!(final_usage.prompt, 12);
        assert_eq!(final_usage.completion, 6);
        assert!((final_usage.credit.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn record_serializes_credit_and_account_id_only_when_present() {
        let mut rec = record(1000, true, "m1");
        rec.credit = Some(0.31);
        rec.account_id = Some("acc-1".to_string());
        let text = serde_json::to_string(&rec).unwrap();
        assert!(text.contains("\"credit\":0.31"), "{text}");
        assert!(text.contains("\"accountId\":\"acc-1\""), "{text}");
        let legacy = r#"{"v":1,"ts":1000,"ok":true,"model":"m1"}"#;
        let parsed: RelayUsageRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.credit, None);
        assert_eq!(parsed.account_id, None);
        let plain = serde_json::to_string(&record(2000, true, "m2")).unwrap();
        assert!(!plain.contains("credit"));
        assert!(!plain.contains("accountId"));
    }

    #[test]
    fn record_appends_one_line_per_call_and_reads_ok_records() {
        let dir = temp_dir("append");
        let log = RelayUsageLog::new(&dir);
        log.record(&record(1000, true, "m1"));
        log.record(&record(2000, false, "m2"));
        log.record(&record(3000, true, "m3"));
        let path = log_path(&dir);
        let lines: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 3);
        // 序列化必须 camelCase 且失败记录无 token 数字由构造端保证；验证键名。
        assert!(lines[0].contains("\"requestedModel\""));
        assert!(lines[0].contains("\"completionTokens\""));

        let (ok_records, errors) = read_ok_records(&path, None);
        assert_eq!(errors, 0);
        let models: Vec<&str> = ok_records.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec!["m1", "m3"]);
        let (filtered, errors) = read_ok_records(&path, Some(2500));
        assert_eq!(errors, 0);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].model, "m3");

        // 坏行计 parse_errors，不影响其他记录。
        let mut content = std::fs::read_to_string(&path).unwrap();
        content.push_str("not json\n");
        std::fs::write(&path, content).unwrap();
        let (ok_records, errors) = read_ok_records(&path, None);
        assert_eq!(ok_records.len(), 2);
        assert_eq!(errors, 1);

        // 文件不存在。
        let (none, errors) = read_ok_records(&dir.join("missing.jsonl"), None);
        assert!(none.is_empty());
        assert_eq!(errors, 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_keeps_newest_within_limits_and_retention() {
        let dir = temp_dir("compact");
        let log = crate::modules::model_relay::usage_log::RelayUsageLog::with_limits(&dir, 5, 3, 90);
        let now = crate::modules::config::now_ms();
        for i in 0..6 {
            log.record(&record(now - 1000 + i * 10, true, &format!("m{i}")));
        }
        let path = log_path(&dir);
        let (records, errors) = read_ok_records(&path, None);
        assert_eq!(errors, 0);
        let models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec!["m3", "m4", "m5"]);
        let line_count = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(line_count, 3);

        // 过期记录在压缩时被丢弃。
        let dir2 = temp_dir("retention");
        let log2 = RelayUsageLog::with_limits(&dir2, 4, 4, 90);
        let old_ts = now - 91 * 86_400_000;
        log2.record(&record(old_ts, true, "old"));
        for i in 0..4 {
            log2.record(&record(now - 100 + i, true, &format!("n{i}")));
        }
        let (records, errors) = read_ok_records(&log_path(&dir2), None);
        assert_eq!(errors, 0);
        let models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec!["n0", "n1", "n2", "n3"]);

        // 非法行在压缩时丢弃且文件仍可读。
        let dir3 = temp_dir("badlines");
        let path3 = log_path(&dir3);
        let mut raw = String::new();
        for i in 0..3 {
            raw.push_str(&serde_json::to_string(&record(now - 10 + i, true, &format!("k{i}"))).unwrap());
            raw.push('\n');
        }
        raw.push_str("broken-line\n");
        std::fs::write(&path3, &raw).unwrap();
        let log3 = RelayUsageLog::with_limits(&dir3, 3, 2, 90);
        log3.record(&record(now, true, "final"));
        let text = std::fs::read_to_string(&path3).unwrap();
        assert!(!text.contains("broken-line"));
        let (records, errors) = read_ok_records(&path3, None);
        assert_eq!(errors, 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records.last().unwrap().model, "final");

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&dir2).unwrap();
        std::fs::remove_dir_all(&dir3).unwrap();
    }

    #[test]
    fn record_does_not_panic_when_directory_is_unwritable_path() {
        let dir = temp_dir("badpath");
        // 把日志路径占成目录，写入应静默失败且不 panic。
        std::fs::create_dir_all(log_path(&dir)).unwrap();
        let log = RelayUsageLog::new(&dir);
        log.record(&record(1, true, "m1"));
        let (records, _) = read_ok_records(&log_path(&dir), None);
        assert!(records.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
