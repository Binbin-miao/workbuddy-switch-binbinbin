//! WorkBuddy 官方请求用量投影。
//!
//! 这里负责请求最近 31 个自然日、连续扫描明细、校验和归一化，并只向上层
//! 暴露统计字段与有限的请求摘要。投影会写入本地缓存，避免每次打开统计页
//! 都打官方用量接口；上游可能携带的 prompt/input 等字段永远不会被复制。
//!
//! 取数方式受服务端限制：单次查询最多返回 [`OFFICIAL_USAGE_PAGE_SIZE`] 条，
//! 超过时**保留区间内最早的一批**（`total` 也一起被截断成同一数字），翻页
//! 拿不到更新的记录。因此这里不靠 `total` 判断是否取完，而是「取满即把起点
//! 推进到本轮最新一条的时间戳」反复扫描，直到某一轮取不满为止。

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone};
#[cfg(test)]
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::modules::account::{account_display_name, get_str, variant_of};
use crate::modules::config::{atomic_write, official_usage_cache_file, store_dir};
use crate::modules::credits::authenticated_post;
use crate::modules::variant::WbVariant;

pub const OFFICIAL_USAGE_URL: &str =
    "https://www.workbuddy.cn/billing/meter/get-user-request-usage";
/// 国际版同构接口（实测存在），形态与 `credits` 的国际版 billing 路径一致，无 `/v2` 前缀。
pub const AI_OFFICIAL_USAGE_URL: &str =
    "https://www.workbuddy.ai/billing/meter/get-user-request-usage";

/// 按账号档位选择官方用量接口 URL，这是唯一的档位分派点。
/// 绝不跨档位请求：国际版 token 不打国内域，国内版 token 也不打国际域
/// （会污染统计并触发网关一致性校验失败）。
fn official_usage_url_for(account: &Value) -> &'static str {
    match variant_of(account) {
        WbVariant::Cn => OFFICIAL_USAGE_URL,
        WbVariant::Ai => AI_OFFICIAL_USAGE_URL,
    }
}
pub const OFFICIAL_USAGE_PAGE_SIZE: usize = 3_000;
/// 每个账号落进 `requests` 明细的条数上限。
///
/// 官方接口已全量扫回（见 [`OFFICIAL_USAGE_PAGE_SIZE`] 的分页扫描），这里只是
/// 「明细对外暴露多少条」的闸门：定得太低，用户排查高消耗请求时看不到更早的
/// 记录；不设上限，重度账号会把明细撑到几万条，缓存文件与前端渲染一起变慢。
/// 1000 条配合前端分页与按消耗排序，足够覆盖排查场景，同时保持有界。
pub const OFFICIAL_USAGE_DETAIL_LIMIT: usize = 1_000;
/// 连续扫描的轮数上限：每轮最多 [`OFFICIAL_USAGE_PAGE_SIZE`] 条，100 轮足够覆盖
/// 单账号单窗口的任何真实量级，同时兜住「服务端异常回同样一页」的死循环。
const OFFICIAL_USAGE_MAX_ROUNDS: usize = 100;
/// 单次采集同时在途的账号数上限。
///
/// 账号之间彼此独立（各自请求、各自的分页起点与去重集合），串行等待会把每个账号的
/// 多轮翻页耗时线性叠加；限制并发上限既缩短首屏等待，又避免几十个账号一起打官方接口。
/// 结果仍严格按 `accounts` 原顺序消费，输出与串行完全一致。
const OFFICIAL_USAGE_ACCOUNT_CONCURRENCY: usize = 4;
static OFFICIAL_USAGE_MEMORY: Mutex<Option<Value>> = Mutex::new(None);

fn official_usage_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn take_object_fields(value: &Value, keys: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(object) = value.as_object() else {
        return out;
    };
    for key in keys {
        if let Some(field) = object.get(*key) {
            out.insert((*key).to_string(), field.clone());
        }
    }
    out
}

fn sanitize_models(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|item| {
                Value::Object(take_object_fields(
                    item,
                    &["model", "requestCount", "credit"],
                ))
            })
            .collect(),
    )
}

fn sanitize_daily(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|item| {
                let mut point = take_object_fields(item, &["date", "usage"]);
                point.insert("models".into(), sanitize_models(item.get("models")));
                Value::Object(point)
            })
            .collect(),
    )
}

fn sanitize_requests(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|item| {
                Value::Object(take_object_fields(
                    item,
                    &[
                        "accountId",
                        "accountName",
                        "requestId",
                        "credit",
                        "model",
                        "client",
                        "requestTime",
                    ],
                ))
            })
            .collect(),
    )
}

fn sanitize_accounts(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|item| {
                let mut account = take_object_fields(
                    item,
                    &[
                        "accountId",
                        "accountName",
                        "ok",
                        "requestCount",
                        "detailTruncated",
                        "usageToday",
                        "usage7Days",
                        "usageThisMonth",
                        "error",
                        "reportedTotal",
                        "fetchedCount",
                    ],
                );
                account.insert("models".into(), sanitize_models(item.get("models")));
                account.insert("daily".into(), sanitize_daily(item.get("daily")));
                Value::Object(account)
            })
            .collect(),
    )
}

fn sanitize_cached_payload(value: &Value) -> Option<Value> {
    let status = value.get("status")?.as_str()?;
    if !matches!(status, "complete" | "partial" | "unavailable") {
        return None;
    }
    let mut payload = take_object_fields(
        value,
        &[
            "status",
            "rangeStart",
            "rangeEnd",
            "summary",
            "detailLimitPerAccount",
            "collectedAt",
            "errors",
        ],
    );
    payload.insert("daily".into(), sanitize_daily(value.get("daily")));
    payload.insert("models".into(), sanitize_models(value.get("models")));
    payload.insert("accounts".into(), sanitize_accounts(value.get("accounts")));
    payload.insert("requests".into(), sanitize_requests(value.get("requests")));
    Some(Value::Object(payload))
}

fn parse_official_usage_cache(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text).ok()?;
    let payload = value.get("payload").unwrap_or(&value);
    sanitize_cached_payload(payload)
}

fn load_official_usage_cache_from(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_official_usage_cache(&text)
}

fn save_official_usage_cache_to(path: &Path, payload: &Value) {
    let body = json!({ "payload": payload });
    let content = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    let parent = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(store_dir);
    let _ = std::fs::create_dir_all(parent).and_then(|_| atomic_write(path, &content));
}

fn remembered_official_usage() -> Option<Value> {
    if let Ok(guard) = OFFICIAL_USAGE_MEMORY.lock() {
        if let Some(cached) = guard.as_ref() {
            return Some(cached.clone());
        }
    }
    let loaded = load_official_usage_cache_from(&official_usage_cache_file())?;
    if let Ok(mut guard) = OFFICIAL_USAGE_MEMORY.lock() {
        *guard = Some(loaded.clone());
    }
    Some(loaded)
}

fn remember_official_usage(payload: &Value) {
    if let Ok(mut guard) = OFFICIAL_USAGE_MEMORY.lock() {
        *guard = Some(payload.clone());
    }
    save_official_usage_cache_to(&official_usage_cache_file(), payload);
}

/// 统计页默认读缓存；`refresh = true` 时才重新请求官方用量接口。
/// 返回前把本机接口转换的积分消耗（上游 `usage.credit`）并入投影，缓存本身保持官方原始数据。
pub async fn official_usage_for_statistics(accounts: &[Value], at_ms: i64, refresh: bool) -> Value {
    let mut usage = official_usage_base(accounts, at_ms, refresh).await;
    merge_relay_credits_into_official_usage(&mut usage, accounts, at_ms);
    usage
}

async fn official_usage_base(accounts: &[Value], at_ms: i64, refresh: bool) -> Value {
    if !refresh {
        if let Some(cached) = remembered_official_usage() {
            return cached;
        }
    }
    let _guard = official_usage_fetch_lock().lock().await;
    if !refresh {
        if let Some(cached) = remembered_official_usage() {
            return cached;
        }
    }
    let usage = collect_official_usage(accounts, at_ms).await;
    remember_official_usage(&usage);
    usage
}

/// 把接口转换（`relay_usage.jsonl`）的积分消耗并入官方用量投影。
///
/// 官方 `get-user-request-usage` 不返回经本机接口转换发出的请求；上游响应 `usage.credit`
/// 才是实际扣除的积分。这里把带 `credit` 的成功记录并入（记录自带 `accountId` 优先，
/// 缺省归到当前绑定扣费账号），让积分统计的今日/近 7 天/本月、账号构成、模型与明细都含接口转换。
pub(crate) fn merge_relay_credits_into_official_usage(
    payload: &mut Value,
    accounts: &[Value],
    at_ms: i64,
) {
    let store = store_dir();
    let bound = crate::modules::model_relay::RelayConfig::load_from(&store).account_id;
    let log = crate::modules::model_relay::usage_log::log_path(&store);
    merge_relay_credits_with(payload, accounts, at_ms, &log, bound.as_deref());
}

fn merge_relay_credits_with(
    payload: &mut Value,
    accounts: &[Value],
    at_ms: i64,
    log_path: &Path,
    bound_account_id: Option<&str>,
) {
    let today = local_date_at(at_ms);
    let range_start = today - Duration::days(30);
    let Some(cutoff_ms) = range_start
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).single())
        .map(|dt| dt.timestamp_millis())
    else {
        return;
    };
    let Some(root) = payload.as_object_mut() else {
        return;
    };
    let (records, _) =
        crate::modules::model_relay::usage_log::read_ok_records(log_path, Some(cutoff_ms));
    if records.is_empty() {
        return;
    }
    for key in ["accounts", "requests", "models", "daily"] {
        if !matches!(root.get(key), Some(Value::Array(_))) {
            root.insert(key.to_string(), json!([]));
        }
    }

    let mut merged_any = false;
    for (index, record) in records.iter().enumerate() {
        let Some(credit) = record.credit.filter(|c| c.is_finite() && *c >= 0.0) else {
            continue;
        };
        let Some(dt) = Local.timestamp_millis_opt(record.ts).single() else {
            continue;
        };
        let date = dt.date_naive();
        if date < range_start || date > today {
            continue;
        }
        let Some(account_id) = record
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| bound_account_id.map(str::to_string))
        else {
            continue;
        };
        let account_meta = accounts
            .iter()
            .find(|account| get_str(account, "id").as_deref() == Some(account_id.as_str()));
        let account_name = account_meta
            .map(account_display_name)
            .unwrap_or_else(|| account_id.clone());
        let variant = account_meta.map(variant_of).unwrap_or(WbVariant::Cn);
        let model = if record.model.trim().is_empty() {
            "未知模型".to_string()
        } else {
            record.model.clone()
        };
        let date_key = date.format("%Y-%m-%d").to_string();
        let distance = (today - date).num_days();
        let today_hit = distance == 0;
        let week_hit = (0..7).contains(&distance);
        let month_hit = date.year() == today.year() && date.month() == today.month();
        let request_time = dt.format("%Y-%m-%d %H:%M:%S").to_string();

        let accounts_array = root
            .get_mut("accounts")
            .and_then(Value::as_array_mut)
            .expect("accounts array ensured");
        let account_position = accounts_array.iter().position(|item| {
            item.get("accountId").and_then(Value::as_str) == Some(account_id.as_str())
        });
        let account_row = match account_position {
            Some(position) => {
                // 官方拉取失败的账号：保持官方字段为 null（前端显示“—”），
                // 不把接口转换积分冒充官方数值，也不计入总览。
                if accounts_array[position].get("ok").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                &mut accounts_array[position]
            }
            None => {
                accounts_array.push(json!({
                    "accountId": account_id,
                    "accountName": account_name,
                    "variant": variant.as_str(),
                    "ok": true,
                    "requestCount": 0,
                    "detailTruncated": false,
                    "usageToday": 0.0,
                    "usage7Days": 0.0,
                    "usageThisMonth": 0.0,
                    "error": Value::Null,
                    "reportedTotal": 0,
                    "fetchedCount": 0,
                    "models": [],
                    "daily": [],
                }));
                accounts_array.last_mut().expect("just pushed")
            }
        };
        if let Some(object) = account_row.as_object_mut() {
            let count = object.get("requestCount").and_then(Value::as_u64).unwrap_or(0) + 1;
            object.insert("requestCount".into(), json!(count));
            if object.get("reportedTotal").is_some_and(Value::is_number) {
                let reported = object
                    .get("reportedTotal")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + 1;
                object.insert("reportedTotal".into(), json!(reported));
                object.insert(
                    "detailTruncated".into(),
                    json!(reported > OFFICIAL_USAGE_DETAIL_LIMIT as u64),
                );
            }
            add_number_field(object, "usageToday", if today_hit { credit } else { 0.0 });
            add_number_field(object, "usage7Days", if week_hit { credit } else { 0.0 });
            add_number_field(
                object,
                "usageThisMonth",
                if month_hit { credit } else { 0.0 },
            );
            ensure_array_field(object, "models");
            ensure_array_field(object, "daily");
            if let Some(models) = object.get_mut("models").and_then(Value::as_array_mut) {
                bump_model_list(models, &model, credit);
            }
            if let Some(daily) = object.get_mut("daily").and_then(Value::as_array_mut) {
                bump_daily_list(daily, &date_key, &model, credit);
            }
        }

        merged_any = true;
        if let Some(summary) = root.get_mut("summary").and_then(Value::as_object_mut) {
            add_number_field(summary, "usageToday", if today_hit { credit } else { 0.0 });
            add_number_field(summary, "usage7Days", if week_hit { credit } else { 0.0 });
            add_number_field(
                summary,
                "usageThisMonth",
                if month_hit { credit } else { 0.0 },
            );
        }
        if let Some(daily) = root.get_mut("daily").and_then(Value::as_array_mut) {
            bump_daily_list(daily, &date_key, &model, credit);
        }
        if let Some(models) = root.get_mut("models").and_then(Value::as_array_mut) {
            bump_model_list(models, &model, credit);
        }
        if let Some(requests) = root.get_mut("requests").and_then(Value::as_array_mut) {
            requests.push(json!({
                "accountId": account_id,
                "accountName": account_name,
                "requestId": format!("relay-{}-{index}", record.ts),
                "credit": credit,
                "model": model,
                "client": "接口转换",
                "requestTime": request_time,
            }));
        }
    }
    if !merged_any {
        return;
    }
    if let Some(requests) = root.get_mut("requests").and_then(Value::as_array_mut) {
        requests.sort_by(|left, right| {
            let lt = left.get("requestTime").and_then(Value::as_str).unwrap_or("");
            let rt = right.get("requestTime").and_then(Value::as_str).unwrap_or("");
            rt.cmp(lt)
        });
    }
    if let Some(models) = root.get_mut("models").and_then(Value::as_array_mut) {
        sort_model_list(models);
    }
    if let Some(accounts) = root.get_mut("accounts").and_then(Value::as_array_mut) {
        for account in accounts.iter_mut() {
            if let Some(models) = account.get_mut("models").and_then(Value::as_array_mut) {
                sort_model_list(models);
            }
            if let Some(daily) = account.get_mut("daily").and_then(Value::as_array_mut) {
                for point in daily.iter_mut() {
                    if let Some(models) = point.get_mut("models").and_then(Value::as_array_mut) {
                        sort_model_list(models);
                    }
                }
            }
        }
    }
    if let Some(daily) = root.get_mut("daily").and_then(Value::as_array_mut) {
        for point in daily.iter_mut() {
            if let Some(models) = point.get_mut("models").and_then(Value::as_array_mut) {
                sort_model_list(models);
            }
        }
    }
    // 与前端 officialStatusFromAccounts 同口径：有接口转换数据后状态不会停在 unavailable。
    let accounts_slice = root
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ok_count = accounts_slice
        .iter()
        .filter(|item| item.get("ok").and_then(Value::as_bool) == Some(true))
        .count();
    let status = if accounts_slice.is_empty() {
        "unavailable"
    } else if ok_count == accounts_slice.len() {
        "complete"
    } else if ok_count > 0 {
        "partial"
    } else {
        "unavailable"
    };
    root.insert("status".into(), json!(status));
}

fn add_number_field(object: &mut Map<String, Value>, key: &str, delta: f64) {
    if delta == 0.0 {
        if !object.get(key).is_some_and(Value::is_number) {
            object.insert(key.to_string(), json!(0.0));
        }
        return;
    }
    let current = object.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    object.insert(key.to_string(), json!(current + delta));
}

fn ensure_array_field(object: &mut Map<String, Value>, key: &str) {
    if !matches!(object.get(key), Some(Value::Array(_))) {
        object.insert(key.to_string(), json!([]));
    }
}

fn bump_model_list(list: &mut Vec<Value>, model: &str, credit: f64) {
    for item in list.iter_mut() {
        if item.get("model").and_then(Value::as_str) == Some(model) {
            if let Some(object) = item.as_object_mut() {
                let count = object.get("requestCount").and_then(Value::as_u64).unwrap_or(0) + 1;
                let total = object.get("credit").and_then(Value::as_f64).unwrap_or(0.0) + credit;
                object.insert("requestCount".into(), json!(count));
                object.insert("credit".into(), json!(total));
            }
            return;
        }
    }
    list.push(json!({"model": model, "requestCount": 1, "credit": credit}));
}

fn sort_model_list(list: &mut Vec<Value>) {
    list.sort_by(|left, right| {
        let left_credit = left.get("credit").and_then(Value::as_f64).unwrap_or(0.0);
        let right_credit = right.get("credit").and_then(Value::as_f64).unwrap_or(0.0);
        let left_count = left.get("requestCount").and_then(Value::as_u64).unwrap_or(0);
        let right_count = right.get("requestCount").and_then(Value::as_u64).unwrap_or(0);
        let left_model = left.get("model").and_then(Value::as_str).unwrap_or("");
        let right_model = right.get("model").and_then(Value::as_str).unwrap_or("");
        right_credit
            .partial_cmp(&left_credit)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right_count.cmp(&left_count))
            .then_with(|| left_model.cmp(right_model))
    });
}

fn bump_daily_list(list: &mut Vec<Value>, date_key: &str, model: &str, credit: f64) {
    let position = list
        .iter()
        .position(|item| item.get("date").and_then(Value::as_str) == Some(date_key));
    let index = match position {
        Some(index) => index,
        None => {
            list.push(json!({"date": date_key, "usage": 0.0, "models": []}));
            list.len() - 1
        }
    };
    if let Some(object) = list[index].as_object_mut() {
        add_number_field(object, "usage", credit);
        ensure_array_field(object, "models");
        if let Some(models) = object.get_mut("models").and_then(Value::as_array_mut) {
            bump_model_list(models, model, credit);
        }
    }
}

#[derive(Clone, Debug)]
struct RequestRow {
    request_id: String,
    credit: f64,
    model: String,
    client: String,
    request_time: String,
    request_ts: i64,
    date: NaiveDate,
}

#[derive(Clone, Debug)]
struct OfficialPage {
    /// 服务端实际返回的条数（含未通过归一化的记录），用于判断本页是否取满。
    raw_len: usize,
    rows: Vec<RequestRow>,
}

#[derive(Clone, Debug)]
struct AccountFetch {
    rows: Vec<RequestRow>,
    reported_total: usize,
    fetched_raw: usize,
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from)
}

fn parse_number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(value)) => value.as_f64(),
        Some(Value::String(value)) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn response_code(response: &Value) -> Option<i64> {
    response.get("code").and_then(|value| {
        value.as_i64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
    })
}

fn error_message(response: &Value) -> String {
    let upstream_message = response
        .get("message")
        .or_else(|| response.get("msg"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(|message| message.chars().take(160).collect::<String>());
    match response_code(response) {
        Some(-1) => "官方请求失败（网络或服务不可达）".to_string(),
        Some(code) => upstream_message
            .map(|message| format!("官方请求失败（code={code}）：{message}"))
            .unwrap_or_else(|| format!("官方请求失败（code={code}）")),
        None => "官方响应格式无效".to_string(),
    }
}

fn local_datetime_to_parts(value: NaiveDateTime) -> Option<(NaiveDate, i64)> {
    Local
        .from_local_datetime(&value)
        .single()
        .map(|date| (date.date_naive(), date.timestamp_millis()))
}

fn timestamp_to_parts(ts: i64) -> Option<(NaiveDate, i64)> {
    Local
        .timestamp_millis_opt(ts)
        .single()
        .map(|date| (date.date_naive(), ts))
}

fn parse_request_time(value: Option<&Value>) -> Option<(NaiveDate, i64, String)> {
    let value = value?;
    if let Some(number) = parse_number(Some(value)) {
        if !number.is_finite() {
            return None;
        }
        let ts = if number.abs() < 10_000_000_000.0 {
            (number * 1000.0).round() as i64
        } else {
            number.round() as i64
        };
        let (date, ts) = timestamp_to_parts(ts)?;
        return Some((date, ts, ts.to_string()));
    }

    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text) {
        let ts = parsed.timestamp_millis();
        let date = Local.timestamp_millis_opt(ts).single()?.date_naive();
        return Some((date, ts, text.to_string()));
    }
    for pattern in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, pattern) {
            let (date, ts) = local_datetime_to_parts(parsed)?;
            return Some((date, ts, text.to_string()));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let parsed = date.and_hms_opt(12, 0, 0)?;
        let (date, ts) = local_datetime_to_parts(parsed)?;
        return Some((date, ts, text.to_string()));
    }
    None
}

fn compact_string(value: Option<&Value>, fallback: &str) -> String {
    let text = non_empty(value).unwrap_or_else(|| fallback.to_string());
    text.chars().take(160).collect()
}

fn normalize_row(value: &Value) -> Option<RequestRow> {
    let credit = parse_number(value.get("credit"))?;
    if !credit.is_finite() || credit < 0.0 {
        return None;
    }
    let (date, request_ts, request_time) = parse_request_time(
        value
            .get("requestTime")
            .or_else(|| value.get("request_time")),
    )?;
    Some(RequestRow {
        request_id: compact_string(
            value.get("requestId").or_else(|| value.get("request_id")),
            "unknown",
        ),
        credit,
        model: compact_string(value.get("model"), "—"),
        client: compact_string(value.get("client"), "—"),
        request_time,
        request_ts,
        date,
    })
}

fn parse_page(response: &Value) -> Result<OfficialPage, String> {
    if response_code(response) != Some(0) && response_code(response) != Some(200) {
        return Err(error_message(response));
    }
    let Some(data) = response.get("data").and_then(Value::as_object) else {
        return Err("官方响应格式无效".to_string());
    };
    let Some(raw_rows) = data.get("data").and_then(Value::as_array) else {
        return Err("官方响应格式无效".to_string());
    };
    // `data.total` 会被服务端一起截断（31 天窗口固定回报 3000），不能当总数用。
    Ok(OfficialPage {
        raw_len: raw_rows.len(),
        rows: raw_rows.iter().filter_map(normalize_row).collect(),
    })
}

/// 本轮之后如何继续扫描。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepDecision {
    /// 本轮没取满：窗口内的记录已经取完。
    Complete,
    /// 本轮取满：从该时间戳（含）继续向后取。
    Continue(i64),
    /// 本轮取满但起点无法推进（记录挤在同一时间点）：停止并保留已取到的数据。
    Stalled,
}

fn decide_sweep(
    page_len: usize,
    newest_ts: Option<i64>,
    previous_newest: Option<i64>,
) -> SweepDecision {
    if page_len < OFFICIAL_USAGE_PAGE_SIZE {
        return SweepDecision::Complete;
    }
    let Some(newest_ts) = newest_ts else {
        return SweepDecision::Stalled;
    };
    match previous_newest {
        Some(previous) if newest_ts <= previous => SweepDecision::Stalled,
        _ => SweepDecision::Continue(newest_ts),
    }
}

/// 下一轮起点（含边界那条，靠去重去掉重复），格式对齐接口要求。
fn start_time_at(ts: i64) -> Option<String> {
    Local
        .timestamp_millis_opt(ts)
        .single()
        .map(|value| value.format("%Y-%m-%d %H:%M:%S").to_string())
}

/// 合并一轮结果：只保留窗口内的记录，并按 (requestId, requestTime) 去重。
/// 相邻两轮在边界时间戳上必然重复，去重是连续扫描正确性的前提。
fn merge_rows(
    rows: &mut Vec<RequestRow>,
    seen_request_ids: &mut HashSet<(String, i64)>,
    incoming: Vec<RequestRow>,
    range_start: NaiveDate,
    range_end: NaiveDate,
) {
    for row in incoming
        .into_iter()
        .filter(|row| row.date >= range_start && row.date <= range_end)
    {
        if seen_request_ids.insert((row.request_id.clone(), row.request_ts)) {
            rows.push(row);
        }
    }
}

fn local_date_at(ts: i64) -> NaiveDate {
    Local
        .timestamp_millis_opt(ts)
        .single()
        .map(|date| date.date_naive())
        .unwrap_or_else(|| Local::now().date_naive())
}

async fn fetch_account_usage(
    account: &Value,
    range_start: NaiveDate,
    range_end: NaiveDate,
) -> Result<AccountFetch, String> {
    let url = official_usage_url_for(account);
    let end_time = format!("{range_end} 23:59:59");
    let mut start_time = format!("{range_start} 00:00:00");
    let mut rounds = 0usize;
    let mut fetched_raw = 0;
    let mut rows = Vec::new();
    let mut seen_request_ids = HashSet::new();
    let mut previous_newest: Option<i64> = None;

    loop {
        let response = authenticated_post(
            account,
            url,
            json!({
                "startTime": start_time,
                "endTime": end_time,
                "pageNum": 1,
                "pageSize": OFFICIAL_USAGE_PAGE_SIZE,
            }),
        )
        .await;
        let page = parse_page(&response)?;
        fetched_raw += page.raw_len;
        let newest_ts = page.rows.iter().map(|row| row.request_ts).max();
        merge_rows(
            &mut rows,
            &mut seen_request_ids,
            page.rows,
            range_start,
            range_end,
        );

        match decide_sweep(page.raw_len, newest_ts, previous_newest) {
            SweepDecision::Complete => break,
            SweepDecision::Stalled => {
                eprintln!(
                    "[官方用量] 取数起点无法继续推进，已保留 {} 条记录",
                    rows.len()
                );
                break;
            }
            SweepDecision::Continue(newest_ts) => {
                rounds += 1;
                if rounds >= OFFICIAL_USAGE_MAX_ROUNDS {
                    return Err("官方用量分页超过安全上限".to_string());
                }
                start_time =
                    start_time_at(newest_ts).ok_or_else(|| "官方用量分页时间无效".to_string())?;
                previous_newest = Some(newest_ts);
            }
        }
    }

    Ok(AccountFetch {
        // 服务端的 total 不可信，这里回报窗口内实际取回并去重后的条数。
        reported_total: rows.len(),
        fetched_raw,
        rows,
    })
}

fn aggregate_rows(
    rows: &[RequestRow],
    today: NaiveDate,
) -> (f64, f64, f64, HashMap<NaiveDate, f64>) {
    let mut today_usage = 0.0;
    let mut week_usage = 0.0;
    let mut month_usage = 0.0;
    let mut daily = HashMap::new();
    for row in rows {
        let distance = (today - row.date).num_days();
        if distance == 0 {
            today_usage += row.credit;
        }
        if (0..7).contains(&distance) {
            week_usage += row.credit;
        }
        if row.date.year() == today.year() && row.date.month() == today.month() {
            month_usage += row.credit;
        }
        *daily.entry(row.date).or_insert(0.0) += row.credit;
    }
    (today_usage, week_usage, month_usage, daily)
}

fn model_name(model: &str) -> String {
    let model = model.trim();
    if model.is_empty() || model == "—" {
        "未知模型".to_string()
    } else {
        model.to_string()
    }
}

fn add_model_usage(usage: &mut HashMap<String, (usize, f64)>, row: &RequestRow) {
    let entry = usage.entry(model_name(&row.model)).or_insert((0, 0.0));
    entry.0 += 1;
    entry.1 += row.credit;
}

fn model_usage_values(usage: HashMap<String, (usize, f64)>) -> Vec<Value> {
    let mut models: Vec<(String, (usize, f64))> = usage.into_iter().collect();
    models.sort_by(
        |(left_name, (left_count, left_credit)), (right_name, (right_count, right_credit))| {
            right_credit
                .partial_cmp(left_credit)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right_count.cmp(left_count))
                .then_with(|| left_name.cmp(right_name))
        },
    );
    models
        .into_iter()
        .map(|(model, (request_count, credit))| {
            json!({
                "model": model,
                "requestCount": request_count,
                "credit": credit,
            })
        })
        .collect()
}

fn aggregate_models(rows: &[RequestRow]) -> Vec<Value> {
    let mut usage = HashMap::new();
    for row in rows {
        add_model_usage(&mut usage, row);
    }
    model_usage_values(usage)
}

/// 生成 range_start..=range_end 的逐日序列（无数据的天补 0，模型聚合缺省为空）。
fn daily_series(
    totals: &HashMap<NaiveDate, f64>,
    models: &HashMap<NaiveDate, HashMap<String, (usize, f64)>>,
    range_start: NaiveDate,
    range_end: NaiveDate,
) -> Vec<Value> {
    let mut daily = Vec::new();
    let mut date = range_start;
    while date <= range_end {
        daily.push(json!({
            "date": date.format("%Y-%m-%d").to_string(),
            "usage": totals.get(&date).copied().unwrap_or(0.0),
            "models": models
                .get(&date)
                .map(|models| model_usage_values(models.clone()))
                .unwrap_or_default(),
        }));
        date += Duration::days(1);
    }
    daily
}

fn request_value(account_id: &str, account_name: &str, row: &RequestRow) -> Value {
    json!({
        "accountId": account_id,
        "accountName": account_name,
        "requestId": row.request_id,
        "credit": row.credit,
        "model": row.model,
        "client": row.client,
        "requestTime": row.request_time,
    })
}

/// 有界并发地等待一组 future，输出顺序与输入顺序一致（与逐个 `.await` 等价）。
#[cfg(test)]
async fn buffered_ordered<I, Fut, T>(futures: I, limit: usize) -> Vec<T>
where
    I: IntoIterator<Item = Fut>,
    Fut: std::future::Future<Output = T>,
{
    stream::iter(futures)
        .buffered(limit.max(1))
        .collect()
        .await
}

/// 查询全部当前账号并生成官方请求用量投影。
pub async fn collect_official_usage(accounts: &[Value], at_ms: i64) -> Value {
    let today = local_date_at(at_ms);
    let range_start = today - Duration::days(30);
    let range_end = today;
    let range_start_text = range_start.format("%Y-%m-%d").to_string();
    let range_end_text = range_end.format("%Y-%m-%d").to_string();

    let mut successful_accounts = 0usize;
    let mut account_rows = Vec::new();
    let mut errors = Vec::new();
    let mut daily_totals: HashMap<NaiveDate, f64> = HashMap::new();
    let mut daily_models: HashMap<NaiveDate, HashMap<String, (usize, f64)>> = HashMap::new();
    let mut account_daily_totals: HashMap<String, HashMap<NaiveDate, f64>> = HashMap::new();
    type AccountDailyModels = HashMap<String, HashMap<NaiveDate, HashMap<String, (usize, f64)>>>;
    let mut account_daily_models: AccountDailyModels = HashMap::new();
    let mut total_today = 0.0;
    let mut total_week = 0.0;
    let mut total_month = 0.0;
    let mut recent_requests: Vec<(i64, Value)> = Vec::new();
    let mut model_totals: HashMap<String, (usize, f64)> = HashMap::new();

    // 账号间有界并发拉取；`buffered_ordered` 保持输入顺序，下方聚合仍按原账号顺序执行，
    // 与逐账号串行 `.await` 的投影结果完全一致。
    // 账号间有界并发拉取：按批（最多 OFFICIAL_USAGE_ACCOUNT_CONCURRENCY 个）用 join_all，
    // 批次内并发、批次间顺序、结果顺序与输入账号一致。账号值克隆进 async move 块，
    // future 不借用入参，避免下游 Tauri 命令/axum 处理器的高阶生命周期（HRTB）报错。
    let mut fetches: Vec<Result<AccountFetch, String>> = Vec::with_capacity(accounts.len());
    for chunk in accounts.chunks(OFFICIAL_USAGE_ACCOUNT_CONCURRENCY.max(1)) {
        let batch = chunk.iter().map(|account| {
            let account = account.clone();
            async move { fetch_account_usage(&account, range_start, range_end).await }
        });
        fetches.extend(futures_util::future::join_all(batch).await);
    }

    for (index, (account, fetch)) in accounts.iter().zip(fetches).enumerate() {
        let account_id = get_str(account, "id").unwrap_or_else(|| format!("unknown-{index}"));
        let account_name = account_display_name(account);
        match fetch {
            Ok(result) => {
                successful_accounts += 1;
                let (usage_today, usage_week, usage_month, daily) =
                    aggregate_rows(&result.rows, today);
                total_today += usage_today;
                total_week += usage_week;
                total_month += usage_month;
                for row in &result.rows {
                    add_model_usage(&mut model_totals, row);
                    // 每日按模型聚合（全量，不受 100 条明细限制）
                    add_model_usage(daily_models.entry(row.date).or_default(), row);
                    // 单账号每日按模型聚合（同样不受明细条数限制）
                    add_model_usage(
                        account_daily_models
                            .entry(account_id.clone())
                            .or_default()
                            .entry(row.date)
                            .or_default(),
                        row,
                    );
                }
                for (date, amount) in daily {
                    *daily_totals.entry(date).or_insert(0.0) += amount;
                    *account_daily_totals
                        .entry(account_id.clone())
                        .or_default()
                        .entry(date)
                        .or_insert(0.0) += amount;
                }

                let mut sorted_rows = result.rows.clone();
                sorted_rows.sort_by_key(|row| Reverse(row.request_ts));
                for row in sorted_rows.iter().take(OFFICIAL_USAGE_DETAIL_LIMIT) {
                    recent_requests.push((
                        row.request_ts,
                        request_value(&account_id, &account_name, row),
                    ));
                }
                account_rows.push(json!({
                    "accountId": account_id,
                    "accountName": account_name,
                    "ok": true,
                    "requestCount": result.reported_total,
                    "detailTruncated": result.reported_total > OFFICIAL_USAGE_DETAIL_LIMIT,
                    "usageToday": usage_today,
                    "usage7Days": usage_week,
                    "usageThisMonth": usage_month,
                    "error": Value::Null,
                    "reportedTotal": result.reported_total,
                    "fetchedCount": result.fetched_raw,
                    "models": aggregate_models(&result.rows),
                    "daily": daily_series(
                        account_daily_totals
                            .get(&account_id)
                            .unwrap_or(&HashMap::new()),
                        account_daily_models
                            .get(&account_id)
                            .unwrap_or(&HashMap::new()),
                        range_start,
                        range_end,
                    ),
                }));
            }
            Err(error) => {
                errors.push(json!({
                    "accountId": account_id,
                    "accountName": account_name,
                    "error": error,
                }));
                account_rows.push(json!({
                    "accountId": account_id,
                    "accountName": account_name,
                    "ok": false,
                    "requestCount": 0,
                    "detailTruncated": false,
                    "usageToday": Value::Null,
                    "usage7Days": Value::Null,
                    "usageThisMonth": Value::Null,
                    "error": errors.last().and_then(|item| item.get("error")).cloned().unwrap_or(Value::Null),
                    "reportedTotal": Value::Null,
                    "fetchedCount": 0,
                    "models": [],
                    "daily": [],
                }));
            }
        }
    }

    recent_requests.sort_by_key(|(ts, _)| Reverse(*ts));
    let requests: Vec<Value> = recent_requests
        .into_iter()
        .map(|(_, value)| value)
        .collect();

    let daily = daily_series(&daily_totals, &daily_models, range_start, range_end);

    let status = if accounts.is_empty() {
        "unavailable"
    } else if successful_accounts == accounts.len() {
        "complete"
    } else if successful_accounts > 0 {
        "partial"
    } else {
        "unavailable"
    };

    json!({
        "status": status,
        "rangeStart": range_start_text,
        "rangeEnd": range_end_text,
        "collectedAt": at_ms,
        "summary": {
            "usageToday": total_today,
            "usage7Days": total_week,
            "usageThisMonth": total_month,
        },
        "daily": daily,
        "accounts": account_rows,
        "requests": requests,
        "models": model_usage_values(model_totals),
        "detailLimitPerAccount": OFFICIAL_USAGE_DETAIL_LIMIT,
        "errors": errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_date(days_ago: i64, hour: u32) -> (NaiveDate, i64) {
        let date = Local::now().date_naive() - Duration::days(days_ago);
        let timestamp = Local
            .with_ymd_and_hms(date.year(), date.month(), date.day(), hour, 0, 0)
            .single()
            .expect("valid local test date")
            .timestamp_millis();
        (date, timestamp)
    }

    fn row(date: NaiveDate, ts: i64, credit: f64) -> RequestRow {
        RequestRow {
            request_id: "request-1".to_string(),
            credit,
            model: "model-a".to_string(),
            client: "client-a".to_string(),
            request_time: format!("{date} 12:00:00"),
            request_ts: ts,
            date,
        }
    }

    #[test]
    fn parses_success_page_and_does_not_copy_prompt_fields() {
        let page = parse_page(&json!({
            "code": 0,
            "data": {
                "total": "1",
                "data": [{
                    "requestId": "req-1",
                    "credit": "1.25",
                    "model": "model-a",
                    "client": "cli",
                    "requestTime": "2026-08-24 12:34:56",
                    "input": "do not expose this prompt",
                    "inputTrunc": "also secret"
                }]
            }
        }))
        .expect("valid official page");

        assert_eq!(page.raw_len, 1);
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].credit, 1.25);
        let output = request_value("account-1", "one@example.com", &page.rows[0]);
        let text = output.to_string();
        assert!(!text.contains("do not expose"));
        assert!(!text.contains("inputTrunc"));
        assert_eq!(output["requestId"], "req-1");
    }

    #[test]
    fn parse_page_keeps_row_count_without_trusting_capped_total() {
        let page = parse_page(&json!({
            "code": 0,
            "data": {
                "total": "3000",
                "data": [
                    {"requestId": "valid", "credit": 2, "requestTime": "2026-08-24 12:00:00"},
                    {"requestId": "negative", "credit": -1, "requestTime": "2026-08-24 12:00:00"},
                    {"requestId": "bad-time", "credit": 4, "requestTime": "not-a-date"}
                ]
            }
        }))
        .expect("valid official page");

        // 原始条数用于判断「本页是否取满」，其中无法解析的记录不能当作 0 计入。
        assert_eq!(page.raw_len, 3);
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].credit, 2.0);
    }

    /// 连续扫描：只有「取满」才继续，且起点必须严格前进，否则会空转。
    #[test]
    fn sweep_decision_only_advances_on_full_pages() {
        assert_eq!(decide_sweep(0, None, None), SweepDecision::Complete);
        assert_eq!(
            decide_sweep(OFFICIAL_USAGE_PAGE_SIZE - 1, Some(100), None),
            SweepDecision::Complete
        );
        assert_eq!(
            decide_sweep(OFFICIAL_USAGE_PAGE_SIZE, Some(100), None),
            SweepDecision::Continue(100)
        );
        assert_eq!(
            decide_sweep(OFFICIAL_USAGE_PAGE_SIZE, Some(200), Some(100)),
            SweepDecision::Continue(200)
        );
        // 取满但时间戳没有前进：记录挤在同一时间点，只能停下
        assert_eq!(
            decide_sweep(OFFICIAL_USAGE_PAGE_SIZE, Some(100), Some(100)),
            SweepDecision::Stalled
        );
        assert_eq!(
            decide_sweep(OFFICIAL_USAGE_PAGE_SIZE, None, Some(100)),
            SweepDecision::Stalled
        );
    }

    /// 相邻两轮的边界记录（同一 requestId + 时间戳）只算一次，窗口外的记录被丢弃。
    #[test]
    fn merged_rounds_dedupe_boundary_rows() {
        let (today, today_ts) = local_date(0, 12);
        let (yesterday, _) = local_date(1, 12);
        let mut rows = Vec::new();
        let mut seen = HashSet::new();

        let boundary = row(today, today_ts, 1.0);
        merge_rows(
            &mut rows,
            &mut seen,
            vec![boundary.clone()],
            yesterday,
            today,
        );
        merge_rows(&mut rows, &mut seen, vec![boundary], yesterday, today);
        assert_eq!(rows.len(), 1);

        let mut out_of_window = row(today - Duration::days(30), today_ts, 5.0);
        out_of_window.request_id = "request-2".to_string();
        merge_rows(&mut rows, &mut seen, vec![out_of_window], yesterday, today);
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn aggregation_uses_positive_credits_and_local_today_windows() {
        let (today, today_ts) = local_date(0, 12);
        let (yesterday, yesterday_ts) = local_date(1, 12);
        let (last_month, last_month_ts) = local_date(40, 12);
        let rows = vec![
            row(today, today_ts, 1.5),
            row(yesterday, yesterday_ts, 2.0),
            row(last_month, last_month_ts, 5.0),
        ];

        let (today_usage, week_usage, month_usage, daily) = aggregate_rows(&rows, today);
        assert_eq!(today_usage, 1.5);
        assert_eq!(week_usage, 3.5);
        // 月初时“昨天”可能属于上月（甚至跨年），此时本月仅包含今天这条。
        let expected_month_usage =
            if yesterday.year() == today.year() && yesterday.month() == today.month() {
                3.5
            } else {
                1.5
            };
        assert_eq!(month_usage, expected_month_usage);
        assert_eq!(daily[&today], 1.5);
        assert_eq!(daily[&yesterday], 2.0);
    }

    #[test]
    fn model_aggregation_sorts_by_credit_and_groups_requests() {
        let (today, today_ts) = local_date(0, 12);
        let mut first = row(today, today_ts, 1.0);
        first.model = "model-a".to_string();
        let mut second = row(today, today_ts + 1, 4.0);
        second.model = "model-b".to_string();
        let mut third = row(today, today_ts + 2, 2.0);
        third.model = "model-a".to_string();

        let models = aggregate_models(&[first, second, third]);
        assert_eq!(models[0]["model"], "model-b");
        assert_eq!(models[0]["requestCount"], 1);
        assert_eq!(models[0]["credit"], 4.0);
        assert_eq!(models[1]["model"], "model-a");
        assert_eq!(models[1]["requestCount"], 2);
        assert_eq!(models[1]["credit"], 3.0);
    }

    #[test]
    fn rejects_error_and_missing_data_shapes() {
        assert!(matches!(
            parse_page(&json!({"code": 500, "msg": "bad"})),
            Err(error) if error == "官方请求失败（code=500）：bad"
        ));
        assert!(matches!(
            parse_page(&json!({"code": 0, "data": {"total": 0}})),
            Err(error) if error == "官方响应格式无效"
        ));
        assert_eq!(
            error_message(&json!({"code": -1, "message": "secret token"})),
            "官方请求失败（网络或服务不可达）"
        );
    }

    #[test]
    fn cache_round_trip_keeps_projection_and_strips_prompt_fields() {
        let payload = json!({
            "status": "complete",
            "rangeStart": "2026-07-26",
            "rangeEnd": "2026-08-25",
            "collectedAt": 1,
            "summary": { "usageToday": 1.5, "usage7Days": 3.0, "usageThisMonth": 3.0 },
            "daily": [{ "date": "2026-08-25", "usage": 1.5, "models": [{ "model": "model-a", "requestCount": 1, "credit": 1.5 }] }],
            "models": [{ "model": "model-a", "requestCount": 1, "credit": 1.5 }],
            "accounts": [{
                "accountId": "account-1",
                "accountName": "one@example.com",
                "ok": true,
                "requestCount": 1,
                "detailTruncated": false,
                "usageToday": 1.5,
                "usage7Days": 1.5,
                "usageThisMonth": 1.5,
                "error": null,
                "reportedTotal": 1,
                "fetchedCount": 1,
                "models": [{ "model": "model-a", "requestCount": 1, "credit": 1.5 }],
                "daily": []
            }],
            "requests": [{
                "accountId": "account-1",
                "accountName": "one@example.com",
                "requestId": "req-1",
                "credit": 1.5,
                "model": "model-a",
                "client": "cli",
                "requestTime": "2026-08-25 12:00:00",
                "input": "do not persist this prompt"
            }],
            "detailLimitPerAccount": 100,
            "errors": [],
            "secret": "drop-me"
        });
        let path = std::env::temp_dir().join(format!(
            "wb-switch-official-usage-cache-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        save_official_usage_cache_to(&path, &payload);
        let loaded = load_official_usage_cache_from(&path).expect("valid cache");
        let _ = std::fs::remove_file(&path);

        assert_eq!(loaded["status"], "complete");
        assert_eq!(loaded["summary"]["usageToday"], 1.5);
        assert_eq!(loaded["requests"][0]["requestId"], "req-1");
        assert!(loaded.get("secret").is_none());
        let text = loaded.to_string();
        assert!(!text.contains("do not persist"));
        assert!(!text.contains("drop-me"));
    }

    #[test]
    fn cache_parser_rejects_corrupt_and_unknown_status() {
        assert!(parse_official_usage_cache("not-json").is_none());
        assert!(parse_official_usage_cache("{}").is_none());
        assert!(parse_official_usage_cache(r#"{"payload":{"status":"nope"}}"#).is_none());
    }

    /// 档位分派：两档各走自己的域，绝不跨档位。
    #[test]
    fn relay_credits_merge_into_official_usage_projection() {
        let (today, now) = local_date(0, 12);
        let range_start = today - Duration::days(30);
        let empty_totals: HashMap<NaiveDate, f64> = HashMap::new();
        let empty_models: HashMap<NaiveDate, HashMap<String, (usize, f64)>> = HashMap::new();
        let mut payload = json!({
            "status": "complete",
            "rangeStart": range_start.format("%Y-%m-%d").to_string(),
            "rangeEnd": today.format("%Y-%m-%d").to_string(),
            "collectedAt": now,
            "summary": {"usageToday": 1.0, "usage7Days": 1.0, "usageThisMonth": 1.0},
            "daily": daily_series(&empty_totals, &empty_models, range_start, today),
            "accounts": [{
                "accountId": "acc-1",
                "accountName": "甲",
                "ok": true,
                "requestCount": 2,
                "detailTruncated": false,
                "usageToday": 1.0,
                "usage7Days": 1.0,
                "usageThisMonth": 1.0,
                "error": Value::Null,
                "reportedTotal": 2,
                "fetchedCount": 2,
                "models": [{"model": "m-old", "requestCount": 2, "credit": 1.0}],
                "daily": daily_series(&empty_totals, &empty_models, range_start, today),
            }],
            "requests": [{
                "accountId": "acc-1",
                "accountName": "甲",
                "requestId": "req-1",
                "credit": 1.0,
                "model": "m-old",
                "client": "WorkBuddy",
                "requestTime": format!("{} 12:00:00", today.format("%Y-%m-%d")),
            }],
            "models": [{"model": "m-old", "requestCount": 2, "credit": 1.0}],
            "detailLimitPerAccount": 1000,
            "errors": [],
        });
        let dir = std::env::temp_dir().join(format!(
            "wb-official-relay-merge-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("relay_usage.jsonl");
        let lines = [
            json!({"v":1,"ts":now - 1000,"ok":true,"model":"relay-paid","credit":2.5,"accountId":"acc-1"}).to_string(),
            json!({"v":1,"ts":now - 2000,"ok":true,"model":"relay-bound","credit":0.0}).to_string(),
            json!({"v":1,"ts":now - 3000,"ok":true,"model":"legacy-no-credit"}).to_string(),
            json!({"v":1,"ts":now - 4000,"ok":false,"model":"failed","credit":9.0,"accountId":"acc-1"}).to_string(),
            json!({"v":1,"ts":now - 31 * 86_400_000,"ok":true,"model":"too-old","credit":7.0,"accountId":"acc-1"}).to_string(),
        ];
        std::fs::write(&log_path, lines.join("\n")).unwrap();

        let accounts = vec![
            json!({"id": "acc-1", "nickname": "甲", "domain": "www.workbuddy.cn"}),
            json!({"id": "acc-2", "nickname": "乙", "domain": "www.workbuddy.cn"}),
        ];
        merge_relay_credits_with(&mut payload, &accounts, now, &log_path, Some("acc-2"));

        assert_eq!(payload["summary"]["usageToday"], json!(3.5));
        assert_eq!(payload["summary"]["usage7Days"], json!(3.5));
        let accounts_out = payload["accounts"].as_array().unwrap();
        assert_eq!(accounts_out.len(), 2);
        assert_eq!(accounts_out[0]["usageToday"], json!(3.5));
        assert_eq!(accounts_out[0]["requestCount"], json!(3));
        assert_eq!(accounts_out[1]["accountId"], json!("acc-2"));
        assert_eq!(accounts_out[1]["usageToday"], json!(0.0));
        assert_eq!(accounts_out[1]["requestCount"], json!(1));
        assert_eq!(accounts_out[0]["models"][0]["model"], json!("relay-paid"));
        let requests = payload["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests.iter().find(|r| r["model"] == "relay-paid").unwrap()["client"], json!("接口转换"));
        assert!(requests
            .iter()
            .any(|r| r["model"] == "relay-bound" && r["accountId"] == "acc-2"));
        assert!(!requests.iter().any(|r| r["model"] == "legacy-no-credit"));
        assert!(!requests.iter().any(|r| r["model"] == "failed"));
        assert!(!requests.iter().any(|r| r["model"] == "too-old"));
        let today_key = today.format("%Y-%m-%d").to_string();
        let today_row = payload["daily"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["date"] == today_key)
            .unwrap();
        assert_eq!(today_row["usage"], json!(2.5));
        assert!(payload["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "relay-paid" && m["credit"] == json!(2.5)));
        assert_eq!(payload["status"], json!("complete"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 官方拉取失败的账号：接口转换积分不能写进它的官方字段（保持 null，“—”）。
    #[test]
    fn relay_credits_skip_failed_official_account_row() {
        let (today, now) = local_date(0, 12);
        let range_start = today - Duration::days(30);
        let empty_totals: HashMap<NaiveDate, f64> = HashMap::new();
        let empty_models: HashMap<NaiveDate, HashMap<String, (usize, f64)>> = HashMap::new();
        let mut payload = json!({
            "status": "partial",
            "rangeStart": range_start.format("%Y-%m-%d").to_string(),
            "rangeEnd": today.format("%Y-%m-%d").to_string(),
            "collectedAt": now,
            "summary": {"usageToday": 1.0, "usage7Days": 1.0, "usageThisMonth": 1.0},
            "daily": daily_series(&empty_totals, &empty_models, range_start, today),
            "accounts": [
                {
                    "accountId": "acc-ok",
                    "accountName": "正常",
                    "ok": true,
                    "requestCount": 1,
                    "detailTruncated": false,
                    "usageToday": 1.0,
                    "usage7Days": 1.0,
                    "usageThisMonth": 1.0,
                    "error": Value::Null,
                    "reportedTotal": 1,
                    "fetchedCount": 1,
                    "models": [],
                    "daily": daily_series(&empty_totals, &empty_models, range_start, today),
                },
                {
                    "accountId": "acc-failed",
                    "accountName": "失败",
                    "ok": false,
                    "requestCount": 0,
                    "detailTruncated": false,
                    "usageToday": Value::Null,
                    "usage7Days": Value::Null,
                    "usageThisMonth": Value::Null,
                    "error": "官方请求失败",
                    "reportedTotal": Value::Null,
                    "fetchedCount": 0,
                    "models": [],
                    "daily": [],
                }
            ],
            "requests": [],
            "models": [],
            "detailLimitPerAccount": OFFICIAL_USAGE_DETAIL_LIMIT,
            "errors": [],
        });
        let dir = std::env::temp_dir().join(format!(
            "wb-official-relay-failed-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("relay_usage.jsonl");
        let lines = [
            json!({"v":1,"ts":now - 1000,"ok":true,"model":"relay-ok","credit":2.0,"accountId":"acc-ok"}).to_string(),
            json!({"v":1,"ts":now - 2000,"ok":true,"model":"relay-failed","credit":5.0,"accountId":"acc-failed"}).to_string(),
        ];
        std::fs::write(&log_path, lines.join("\n")).unwrap();

        let accounts = vec![
            json!({"id": "acc-ok", "nickname": "正常", "domain": "www.workbuddy.cn"}),
            json!({"id": "acc-failed", "nickname": "失败", "domain": "www.workbuddy.cn"}),
        ];
        merge_relay_credits_with(&mut payload, &accounts, now, &log_path, None);

        let rows = payload["accounts"].as_array().unwrap();
        assert_eq!(rows[0]["usageToday"], json!(3.0));
        assert_eq!(rows[0]["reportedTotal"], json!(2));
        assert_eq!(rows[0]["requestCount"], json!(2));
        assert!(rows[1]["usageToday"].is_null());
        assert!(rows[1]["usage7Days"].is_null());
        assert!(rows[1]["usageThisMonth"].is_null());
        assert_eq!(rows[1]["requestCount"], json!(0));
        assert!(rows[1]["reportedTotal"].is_null());
        assert_eq!(payload["summary"]["usageToday"], json!(3.0));
        assert!(!payload["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["accountId"] == "acc-failed"));
        assert!(!payload["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "relay-failed"));
        assert_eq!(payload["status"], json!("partial"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 账号并发拉取：输出严格保持输入顺序，同时在途数不超过上限。
    #[tokio::test]
    async fn buffered_ordered_keeps_input_order_and_bounds_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let futures = (0..12usize).map(|index| {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // 越靠前的任务越慢：若按完成先后收集，顺序会被打乱。
                let delay = (12 - index as u64) * 4;
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                index
            }
        });

        let results = buffered_ordered(futures, OFFICIAL_USAGE_ACCOUNT_CONCURRENCY).await;

        assert_eq!(results, (0..12).collect::<Vec<_>>());
        assert_eq!(
            peak.load(Ordering::SeqCst),
            OFFICIAL_USAGE_ACCOUNT_CONCURRENCY,
            "并发数应达到且不超过上限"
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    /// 空账号列表不启动任何拉取，仍给出 unavailable 投影。
    #[tokio::test]
    async fn collect_official_usage_empty_accounts_is_unavailable() {
        let (_, at_ms) = local_date(0, 12);
        let payload = collect_official_usage(&[], at_ms).await;
        assert_eq!(payload["status"], "unavailable");
        assert_eq!(payload["accounts"], json!([]));
        assert_eq!(payload["errors"], json!([]));
        assert_eq!(payload["collectedAt"], json!(at_ms));
    }

    #[test]
    fn official_usage_url_follows_account_variant() {
        assert_eq!(
            official_usage_url_for(&json!({"uid": "u-1"})),
            OFFICIAL_USAGE_URL
        );
        assert_eq!(
            official_usage_url_for(&json!({"uid": "u-1", "variant": "cn"})),
            OFFICIAL_USAGE_URL
        );
        assert_eq!(
            official_usage_url_for(&json!({"uid": "u-2", "variant": "ai"})),
            AI_OFFICIAL_USAGE_URL
        );
        assert_eq!(
            official_usage_url_for(&json!({"uid": "u-3", "domain": "www.workbuddy.ai"})),
            AI_OFFICIAL_USAGE_URL
        );
    }
}
