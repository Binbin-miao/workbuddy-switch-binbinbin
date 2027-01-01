//! 签到后的「每日活跃上报」：给每个账号每天上报一条活跃事件，点亮额度活跃地图。
//!
//! 为什么需要它：服务端的月活跃地图要求「当天有活跃行为」才记录，光签到不算。
//! 实测（`.scratch/active-map-audit/report_probe_result.md`）：`POST /v2/report` 发一条
//! `eventCode=chat_request_send` 的单元素事件数组，HTTP 200 受理后约 2 分钟即点亮 streak。
//! 本模块只发上报事件，**不调用任何对话接口**，不消耗积分。
//!
//! 三条硬约束：
//! 1. **每号每天最多成功一次**：记录落 `daily_chat_logs.json`（文件名沿用旧名兼容历史记录），
//!    重启后不会重复上报；
//! 2. **串行 + 间隔**：账号之间隔 3~8 秒逐个发，且本地 9 点前整轮不发 —— 同一秒多号齐发
//!    既点不亮活跃地图，也是最明显的自动化指纹（见 `spec-daily-chat-active-map.md`）；
//! 3. **失败不影响签到**：上报失败只记一行（`ok:false`，下一轮自然重试），签到结果照原样返回。

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{Local, Timelike};
use serde_json::{json, Value};

use crate::modules::config::{atomic_write, now_ms, store_dir, RunFlagGuard};

/// 并发发送的互斥：签到与定时轮次可能在同一进程里前后脚触发。
static CHAT_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 日志保留天数。
const KEEP_DAYS: i64 = 30;

/// 上报事件常量：与 2027-01-01 实测报文（`.scratch/active-map-audit/report_probe.py`）一致。
const REPORT_EVENT_CODE: &str = "chat_request_send";
const REPORT_MODEL_ID: &str = "deepseek-v4.1-flash";
const REPORT_MODEL_NAME: &str = "DeepSeek V4.1 Flash";
const REPORT_INPUT_LENGTH: i64 = 12;
/// 上报请求的媒体类型：按实测报文保留 `charset=UTF-8`，线上只出现这一份。
const REPORT_CONTENT_TYPE: &str = "application/json;charset=UTF-8";

/// 账号标识：优先稳定 id，缺失时退回展示名。
fn account_key(account: &Value) -> String {
    account
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(String::from)
        .or_else(|| {
            account
                .get("email")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default()
}

fn local_hour(now: i64) -> u32 {
    chrono::DateTime::from_timestamp_millis(now)
        .map(|dt| dt.with_timezone(&Local).hour())
        .unwrap_or(12)
}

/// 是否到了可以上报「每日活跃」的时刻。
///
/// `after_hour = 0` 表示不限制（旧行为，可一键关掉时间窗）；否则要求本地小时已过下界。
/// 窗口**只有下界**：本地 0~8:59 不发，9:00 到午夜都发，跨过午夜再拦 —— 因为 8:00 之后
/// UTC 才跨日，9:00~23:59 都落在安全区（spec [D1] 边界②）。
pub fn should_chat_now(hour: u32, after_hour: u32) -> bool {
    after_hour == 0 || hour >= after_hour
}

/// 账号之间的发送间隔（毫秒）：`3000 + fnv1a(key + day) % 5001` → 区间 [3000, 8000]。
///
/// 用哈希而非随机数：同一天、同一账号的间隔恒定，既让多账号不挤在同一毫秒，
/// 又保证结果可复现（spec [D2]）。
pub fn chat_gap_ms(key: &str, day: &str) -> u64 {
    3000 + fnv1a(&format!("{key}{day}")) % 5001
}

/// FNV-1a：把账号 id 摊成一个稳定的散列，供 `chat_gap_ms` 使用。
fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn logs_file() -> PathBuf {
    store_dir().join("daily_chat_logs.json")
}

pub fn load_logs() -> Vec<Value> {
    std::fs::read_to_string(logs_file())
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
        .unwrap_or_default()
}

/// 今天这个账号是否已经成功上报过（只看成功记录）。
pub fn sent_today(rows: &[Value], key: &str, day: &str) -> bool {
    rows.iter().any(|row| {
        row.get("day").and_then(Value::as_str) == Some(day)
            && row.get("accountKey").and_then(Value::as_str) == Some(key)
            && row.get("ok").and_then(Value::as_bool) == Some(true)
    })
}

/// 只保留最近 [`KEEP_DAYS`] 天的记录（`YYYY-MM-DD` 字典序即时间序）。
fn prune_rows(rows: Vec<Value>, day: &str) -> Vec<Value> {
    let cutoff = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.checked_sub_signed(chrono::Duration::days(KEEP_DAYS)))
        .map(|date| date.format("%Y-%m-%d").to_string());
    let Some(cutoff) = cutoff else {
        return rows;
    };
    rows.into_iter()
        .filter(|row| {
            row.get("day")
                .and_then(Value::as_str)
                .is_some_and(|value| value >= cutoff.as_str())
        })
        .collect()
}

fn today_str() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// 成长域 base URL。主机名与上报通道共用一张表，不再多一处 `.cn` / `.ai` 分叉。
fn growth_base(account: &Value) -> String {
    format!(
        "https://{}",
        crate::modules::official_chat::report_host(account)
    )
}

/// 从 `/activity/growth/streak` 的响应里取连登天数。
///
/// `code != 0`、`data` / `streak.days` 缺失或不是整数一律 `Err`：回读只用于记录
/// 上报前基线（`daysBefore`），读不到就当「不知道」，绝不影响上报结果。
fn parse_streak_days(resp: &Value) -> Result<i64, String> {
    if let Some(code) = resp.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("msg")
                .or_else(|| resp.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("上游返回错误");
            return Err(format!("{msg}（code {code}）"));
        }
    }
    resp.get("data")
        .and_then(|data| data.get("streak"))
        .and_then(|streak| streak.get("days"))
        .and_then(Value::as_i64)
        .ok_or_else(|| "响应缺少 data.streak.days".to_string())
}

/// 测试注入端点（生产 `None`；测试指向本地 mock HTTP 服务）。
#[derive(Clone, Debug)]
pub(crate) struct ReportEndpoints {
    pub report_url: String,
    pub streak_url: String,
}

fn report_url_for(account: &Value) -> String {
    format!(
        "https://{}/v2/report",
        crate::modules::official_chat::report_host(account)
    )
}

fn streak_url_for(account: &Value) -> String {
    format!("{}/activity/growth/streak", growth_base(account))
}

fn endpoints_for(account: &Value, inject: Option<&ReportEndpoints>) -> ReportEndpoints {
    match inject {
        Some(endpoints) => endpoints.clone(),
        None => ReportEndpoints {
            report_url: report_url_for(account),
            streak_url: streak_url_for(account),
        },
    }
}

/// `(conversationId, requestId)`：带连字符小写 UUIDv4；`requestId = "{conv}-r1"`。
fn new_report_ids() -> (String, String) {
    let conversation_id = uuid::Uuid::new_v4().to_string();
    let request_id = format!("{conversation_id}-r1");
    (conversation_id, request_id)
}

/// 36 字段上报事件（不增不减，与实测报文逐字一致）。`now` 由调用方传入便于测试。
fn build_report_event(account: &Value, conversation_id: &str, now: i64) -> Value {
    let user_id = crate::modules::account::get_str(account, "uid").unwrap_or_default();
    let request_id = format!("{conversation_id}-r1");
    json!({
        "eventCode": REPORT_EVENT_CODE,
        "timestamp": now,
        "reportDelay": 0,
        "mode": "craft",
        "conversationId": conversation_id,
        "requestId": request_id,
        "inputLength": REPORT_INPUT_LENGTH,
        "requestModelId": REPORT_MODEL_ID,
        "requestModelName": REPORT_MODEL_NAME,
        "presentAt": now,
        "rootRequestId": conversation_id,
        "parentConversationId": conversation_id,
        "agentName": "default",
        "agentType": "conversation",
        "userId": user_id,
        "isPlan": false,
        "isAutoExecuteTerminal": false,
        "isAutoModify": false,
        "codebaseEnable": false,
        "maxToken": 0,
        "maxSteps": 0,
        "temperature": 0,
        "maxRetries": 0,
        "mentionContexts": [],
        "knowledgeId": [],
        "knowledgeName": [],
        "codebaseId": "",
        "mentionContextCount": 0,
        "command": "",
        "expertId": "",
        "recommendId": "",
        "skillId": "",
        "skillCount": 0,
        "totalCount": 0,
        "fileUri": "",
        "traceId": "",
    })
}

/// 上报请求头（纯函数）：`build_auth_headers` 起步，覆盖/新增成长域与上报专用头。
///
/// 必须移除 `Content-Type`：真正的唯一 `Content-Type` 由
/// [`crate::modules::config::http_request_raw_with_content_type`] 单独写入，避免双头。
fn report_headers(account: &Value, request_id: &str) -> HashMap<String, String> {
    let mut headers = crate::modules::account::build_auth_headers(account);
    headers.remove("Content-Type");
    headers.insert(
        "Accept".to_string(),
        "application/json, text/plain, */*".to_string(),
    );
    headers.insert(
        "X-Domain".to_string(),
        crate::modules::official_chat::report_host(account).to_string(),
    );
    headers.insert("X-Product".to_string(), "SaaS".to_string());
    headers.insert("X-Request-ID".to_string(), request_id.to_string());
    headers.insert(
        "User-Agent".to_string(),
        crate::modules::official::desktop_user_agent(crate::modules::account::variant_of(account)),
    );
    headers
}

/// 把令牌明文从错误文本里替换成 `***`；空令牌原样返回。
fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "***")
    }
}

/// 上报响应判定（纯函数）：唯一成功判据是 HTTP 200 且 `code` 为 0 或缺省。
///
/// `token` 用于业务错误分支的二次脱敏：`msg` 取自已解析 JSON（可能已反转义，
/// 原始 body 的 replace 匹配不到），必须在 `short` 截断前替换成 `***`。
fn parse_report_response(status: u16, body: &str, token: &str) -> Result<(), String> {
    let short = |text: &str| -> String {
        crate::modules::config::normalize_error_body(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect()
    };
    if status != 200 {
        return Err(format!(
            "活跃上报失败（HTTP {status}）：{}",
            short(body)
        ));
    }
    let parsed: Value = serde_json::from_str(body)
        .map_err(|_| format!("活跃上报响应无法解析：{}", short(body)))?;
    match parsed.get("code").and_then(Value::as_i64) {
        Some(0) | None => Ok(()),
        Some(code) => {
            let msg = parsed
                .get("msg")
                .or_else(|| parsed.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("上游返回错误");
            Err(format!(
                "活跃上报被拒绝（code {code}）：{}",
                short(&redact_token(msg, token))
            ))
        }
    }
}

/// 发送一次单事件数组到 `url`（不重试、不回落）；失败文本已脱敏。
async fn send_report_event(account: &Value, event: &Value, url: &str) -> Result<(), String> {
    let token = crate::modules::account::get_str(account, "access_token").unwrap_or_default();
    let request_id = crate::modules::official_chat::new_compact_uuid_v7();
    let headers = report_headers(account, &request_id);
    let body = Value::Array(vec![event.clone()]);
    let (status, _resp_headers, text) =
        crate::modules::config::http_request_raw_with_content_type(
            url,
            "POST",
            Some(body),
            Some(&headers),
            None,
            false,
            Some(REPORT_CONTENT_TYPE),
        )
        .await;
    // 必须在 parse_report_response 的 normalize/160 截断之前对完整响应脱敏：
    // 否则 token 跨越截断边界时，截断后才替换匹配不到完整 token，会留下前缀残片。
    // 业务错误分支的 msg 取自已解析 JSON，parse_report_response 内还会用 token 再脱敏一次
    // （防 JSON 转义形态绕过原始文本替换）。
    parse_report_response(status, &redact_token(&text, &token), &token)
}

/// 只读探测服务端连登天数：`GET {url}`。信封/托管守卫命中或解析失败一律 `None`。
///
/// 绝不调用任何刷新或写盘逻辑。
async fn read_streak_days_at(account: &Value, url: &str) -> Option<i64> {
    // 信封凭据 / 旧明文代次落后于桌面快照：回读也绝不拿旧令牌发请求。
    if crate::modules::account::envelope_token_error(account).is_some() {
        return None;
    }
    let mut headers = crate::modules::account::build_auth_headers(account);
    // 与同域调用对齐，补两个成长域头（服务端当前不强制，纯防御性对齐）。
    headers.insert("X-Product".to_string(), "SaaS".to_string());
    headers.insert(
        "X-Domain".to_string(),
        crate::modules::official_chat::report_host(account).to_string(),
    );
    let resp = crate::modules::config::http_request(url, "GET", None, Some(&headers)).await;
    parse_streak_days(&resp).ok()
}

/// 给这批账号各上报一条每日活跃事件（每号每天最多成功一次）。
///
/// `accounts` 由调用方先过滤好（国内版、未被排除）；`after_hour` 是本地发送下界小时
/// （`0` = 不限时）。返回汇总：
/// `{"sent": n, "skipped": m, "failed": k, "results": [...]}`。
///
/// shortcut: App 白天没运行 → 当天不会发（无法远程唤醒）。这是 [D1] 边界④ 的已知边界，
/// 不试图用后台服务补，只保证「运行时一定发得对」。
pub async fn ensure_sent_today(accounts: Vec<Value>, after_hour: u32) -> Value {
    ensure_sent_today_with(accounts, after_hour, None).await
}

/// `ensure_sent_today` 的端点注入版（`pub(crate)`：只供单测与 `ensure_sent_today` 调用）。
pub(crate) async fn ensure_sent_today_with(
    accounts: Vec<Value>,
    after_hour: u32,
    endpoints: Option<ReportEndpoints>,
) -> Value {
    if accounts.is_empty() {
        return json!({"sent": 0, "skipped": 0, "failed": 0, "results": []});
    }
    let now = now_ms();
    let hour = local_hour(now);
    // 时间窗拦截放在写日志、发请求之前：整轮跳过不是失败，留给当天后续轮次。
    if !should_chat_now(hour, after_hour) {
        return json!({
            "sent": 0, "skipped": 0, "failed": 0, "results": [],
            "reason": "before_chat_hour",
            "hour": hour,
        });
    }
    let Some(_guard) = RunFlagGuard::try_acquire(&CHAT_RUNNING) else {
        return json!({"sent": 0, "skipped": 0, "failed": 0, "results": [], "reason": "already_running"});
    };

    let day = today_str();
    let rows = load_logs();

    let mut pending: Vec<(String, Value)> = Vec::new();
    let mut skipped = 0usize;
    for account in accounts {
        let key = account_key(&account);
        if key.is_empty() || sent_today(&rows, &key, &day) {
            skipped += 1;
            continue;
        }
        pending.push((key, account));
    }

    if pending.is_empty() {
        return json!({"sent": 0, "skipped": skipped, "failed": 0, "results": []});
    }

    // 串行发：账号之间留 3~8 秒间隔，避开「同一秒多号齐发」这种自动化指纹（spec [D2]）。
    //
    // 每个账号先过一遍 `ensure_fresh_token`：签到路径刷新的是它的副本，这里拿到的可能
    // 还是旧 token；不刷新的话，最需要补活跃的那批账号反而会 401 失败。
    let cfg = crate::modules::config::load_checkin_config();
    let last_index = pending.len().saturating_sub(1);
    let mut results: Vec<Value> = Vec::new();
    let mut sent = 0usize;
    let mut failed = 0usize;
    let mut new_rows: Vec<Value> = Vec::new();

    for (index, (key, account)) in pending.into_iter().enumerate() {
        let email = crate::modules::account::account_display_name(&account);
        // 客户端信封账号「现解现用」：先解析出客户端当前会话的明文请求副本，再走守卫与派生。
        // 解不出就保持原账号，由下方信封 / 托管守卫照旧拦截。
        let resolved = crate::modules::at_rest::client_backed_account(&account).await;
        let account = resolved.as_ref().unwrap_or(&account);
        // 解不出客户端信封（或明文族更新 / 被禁用 / 非 Windows）且命中信封 / 托管守卫：
        // 连 `ensure_fresh_token` 与回读都不跑，直接记一次失败（与下方失败行同键同形）。
        // 只写结果不写日志：`sent_today` 只看成功行，下一轮会自然重试。
        if let Some(error) = crate::modules::account::envelope_token_error(account) {
            failed += 1;
            results.push(json!({
                "email": email, "ok": false, "error": error,
                "daysBefore": Value::Null,
                "conversationId": Value::Null, "requestId": Value::Null,
            }));
            continue;
        }
        // 每个账号单独成一个任务再 await：任一账号 panic 只会变成 `JoinError`，损失这一个
        // 账号；inline await 则是整个 `ensure_sent_today_with` unwind，顺着 `run_checkin_cycle`
        // 打穿 src-tauri 的后台 loop（无 catch_unwind、无外层重启）→ 签到一起停摆。
        let account = account.clone(); // 供 spawn 移入（副本无 refresh_token，不会触发刷新）
        let task_cfg = cfg.clone();
        let ep = endpoints_for(&account, endpoints.as_ref());
        let job = tokio::spawn(async move {
            let account = crate::modules::refresh::ensure_fresh_token(account, &task_cfg).await;
            let days_before = read_streak_days_at(&account, &ep.streak_url).await;
            let (conversation_id, request_id) = new_report_ids();
            let event = build_report_event(&account, &conversation_id, now_ms());
            let outcome = send_report_event(&account, &event, &ep.report_url).await;
            (days_before, conversation_id, request_id, outcome)
        })
        .await;

        // 把「任务 panic」折成与「上报失败」同形的一次结果，后面只走一条记账路径。
        let (days_before, conversation_id, request_id, outcome) = match job {
            Ok(parts) => parts,
            Err(join_error) => (
                None,
                String::new(),
                String::new(),
                Err(format!("任务异常：{join_error}")),
            ),
        };
        let mut row = json!({
            "ts": now_ms(),
            "day": day,
            "accountKey": key,
            "email": email,
            "event": REPORT_EVENT_CODE,
            "conversationId": conversation_id,
            "requestId": request_id,
            "daysBefore": days_before,
        });
        match outcome {
            Ok(()) => {
                sent += 1;
                row["ok"] = json!(true);
                results.push(json!({
                    "email": email, "ok": true,
                    "daysBefore": days_before,
                    "conversationId": conversation_id,
                    "requestId": request_id,
                }));
            }
            Err(error) => {
                failed += 1;
                // 失败也落盘（`ok: false`）：`sent_today` 只看成功记录，下一轮会自动重试，
                // 但日志里能看到到底为什么没上报成功。
                row["ok"] = json!(false);
                row["error"] = json!(error);
                results.push(json!({
                    "email": email, "ok": false, "error": error,
                    "daysBefore": days_before,
                    "conversationId": conversation_id,
                    "requestId": request_id,
                }));
            }
        }
        new_rows.push(row);

        // 最后一个账号之后不 sleep：间隔只为隔开相邻两次发送。
        if index < last_index {
            let gap = chat_gap_ms(&key, &day);
            tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
        }
    }

    // 统一一次写入：逐账号写盘会互相覆盖。
    let mut merged = prune_rows(load_logs(), &day);
    merged.append(&mut new_rows);
    let _ = std::fs::create_dir_all(store_dir());
    let _ = atomic_write(
        &logs_file(),
        &serde_json::to_string_pretty(&merged).unwrap_or_default(),
    );

    json!({"sent": sent, "skipped": skipped, "failed": failed, "results": results})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn sent_today_only_counts_successful_rows() {
        let rows = vec![
            json!({"day": "2026-11-06", "accountKey": "a", "ok": true}),
            json!({"day": "2026-11-06", "accountKey": "b", "ok": false}),
            json!({"day": "2026-11-05", "accountKey": "c", "ok": true}),
        ];
        assert!(sent_today(&rows, "a", "2026-11-06"));
        assert!(!sent_today(&rows, "b", "2026-11-06"), "失败记录不算今天的额度");
        assert!(!sent_today(&rows, "c", "2026-11-06"));
    }

    #[test]
    fn prune_keeps_recent_rows_only() {
        let rows = vec![
            json!({"day": "2026-11-06", "accountKey": "a"}),
            json!({"day": "2026-10-07", "accountKey": "b"}),
            json!({"day": "2026-09-01", "accountKey": "c"}),
            json!({"accountKey": "no-day"}),
        ];
        let kept = prune_rows(rows, "2026-11-06");
        let keys: Vec<&str> = kept
            .iter()
            .filter_map(|row| row.get("accountKey").and_then(Value::as_str))
            .collect();
        assert_eq!(keys, vec!["a", "b"], "30 天内的保留，超期的和缺日期的丢弃");
    }

    #[test]
    fn empty_input_short_circuits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let value = runtime.block_on(ensure_sent_today(Vec::new(), 0));
        assert_eq!(value["sent"], 0);
        assert_eq!(value["results"].as_array().map(Vec::len), Some(0));
    }

    /// [D1] 时间窗：`after_hour = 0` 退回旧行为（不限时），否则按本地小时判下界。
    #[test]
    fn should_chat_now_respects_floor_hour() {
        assert!(!should_chat_now(8, 9));
        assert!(should_chat_now(9, 9));
        assert!(should_chat_now(23, 9));
        assert!(should_chat_now(0, 0), "after_hour=0 时 0 点也要发");
        assert!(should_chat_now(5, 0));
    }

    /// 窗口只有下界：`after_hour = 9` 时 0~8 点全不发、9~23 点全发，覆盖全部 24 小时。
    #[test]
    fn should_chat_now_covers_every_hour() {
        for hour in 0..24 {
            assert_eq!(should_chat_now(hour, 9), hour >= 9, "{hour} 点判断错误");
        }
    }

    /// [D2] 间隔恒定落在 [3000, 8000] ms，同一天同一账号结果不变。
    #[test]
    fn chat_gap_stays_within_three_to_eight_seconds() {
        for (key, day) in [
            ("uid-1", "2026-11-08"),
            ("uid-2", "2026-11-08"),
            ("uid-3", "2026-11-09"),
            ("user@example.com", "2026-11-09"),
            ("", "2026-11-09"),
        ] {
            let gap = chat_gap_ms(key, day);
            assert!((3000..=8000).contains(&gap), "{key}/{day} 间隔越界：{gap}");
            assert_eq!(gap, chat_gap_ms(key, day), "{key}/{day} 两次结果不一致");
        }
    }

    /// 回读只接受 `code == 0` + `data.streak.days` 整数，其余一律 Err（不 panic）。
    #[test]
    fn parse_streak_days_accepts_only_well_formed_payloads() {
        assert_eq!(
            parse_streak_days(&json!({"code": 0, "data": {"streak": {"days": 3}}})),
            Ok(3)
        );
        assert_eq!(
            parse_streak_days(&json!({"data": {"streak": {"days": 0}}})),
            Ok(0),
            "上游省略 code 时按成功处理"
        );
        for bad in [
            json!({"code": 5, "message": "token 失效"}),
            json!({"code": 0, "data": {}}),
            json!({"code": 0, "data": {"streak": {}}}),
            json!({"code": 0, "data": {"streak": {"days": "3"}}}),
            json!({"code": -1, "message": "网络错误"}),
        ] {
            assert!(parse_streak_days(&bad).is_err(), "{bad} 应当报错");
        }
    }

    #[test]
    fn build_report_event_has_exactly_36_probe_fields() {
        let conv = "11111111-1111-4111-8111-111111111111";
        let now = 1_798_764_000_000_i64;
        let event = build_report_event(&json!({"uid": "uid-1"}), conv, now);
        let object = event.as_object().expect("事件应为 JSON 对象");
        assert_eq!(object.len(), 36, "字段数必须与实测报文一致（不增不减）");
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        actual.sort_unstable();
        let mut expected = vec![
            "eventCode",
            "timestamp",
            "reportDelay",
            "mode",
            "conversationId",
            "requestId",
            "inputLength",
            "requestModelId",
            "requestModelName",
            "presentAt",
            "rootRequestId",
            "parentConversationId",
            "agentName",
            "agentType",
            "userId",
            "isPlan",
            "isAutoExecuteTerminal",
            "isAutoModify",
            "codebaseEnable",
            "maxToken",
            "maxSteps",
            "temperature",
            "maxRetries",
            "mentionContexts",
            "knowledgeId",
            "knowledgeName",
            "codebaseId",
            "mentionContextCount",
            "command",
            "expertId",
            "recommendId",
            "skillId",
            "skillCount",
            "totalCount",
            "fileUri",
            "traceId",
        ];
        expected.sort_unstable();
        assert_eq!(actual, expected);
        assert_eq!(event["eventCode"], "chat_request_send");
        assert_eq!(event["requestId"], format!("{conv}-r1"));
        assert_eq!(event["rootRequestId"], conv);
        assert_eq!(event["parentConversationId"], conv);
        assert_eq!(event["conversationId"], conv);
        assert_eq!(event["timestamp"], now);
        assert_eq!(event["presentAt"], now);
        assert_eq!(event["userId"], "uid-1");
        assert_eq!(event["reportDelay"], 0);
        assert_eq!(event["inputLength"], 12);
        assert_eq!(event["maxToken"], 0);
        assert_eq!(event["mentionContexts"], json!([]));
        assert_eq!(event["traceId"], "");
        // 缺 uid 时 userId 为空串（不 panic、不省略字段）。
        let no_uid = build_report_event(&json!({}), conv, now);
        assert_eq!(no_uid["userId"], "");
        assert_eq!(no_uid.as_object().map(|o| o.len()), Some(36));
    }

    #[test]
    fn report_headers_cn_matches_contract() {
        let account = json!({
            "uid": "uid-1",
            "variant": "cn",
            "domain": "stale.example",
            "access_token": "TEST-AT",
        });
        assert_eq!(
            report_url_for(&account),
            "https://www.workbuddy.cn/v2/report"
        );
        let headers = report_headers(&account, "0123456789abcdef0123456789abcdef");
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.cn"),
            "X-Domain 必须以 report_host 为准，覆盖账号 domain 字段"
        );
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer TEST-AT")
        );
        assert_eq!(headers.get("X-User-Id").map(String::as_str), Some("uid-1"));
        assert_eq!(headers.get("X-Product").map(String::as_str), Some("SaaS"));
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json, text/plain, */*")
        );
        assert_eq!(
            headers.get("X-Request-ID").map(String::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some(
                crate::modules::official::desktop_user_agent(crate::modules::variant::WbVariant::Cn)
                    .as_str()
            )
        );
        assert!(
            !headers.contains_key("Content-Type"),
            "Content-Type 由 http_request_raw_with_content_type 独占写入，不得出现双头"
        );
        for forbidden in [
            "X-Device-Token",
            "X-Device-Token-Error",
            "X-Requested-With",
            "Origin",
            "Referer",
        ] {
            assert!(!headers.contains_key(forbidden), "{forbidden} 不该出现在上报头里");
        }
        // 缺失 uid 时不得手工补空串。
        let no_uid = report_headers(&json!({"variant": "cn", "access_token": "T"}), "rid");
        assert!(!no_uid.contains_key("X-User-Id"));
    }

    #[test]
    fn report_headers_ai_uses_ai_host_and_ua() {
        let account = json!({"variant": "ai", "uid": "u2", "access_token": "T"});
        assert_eq!(
            report_url_for(&account),
            "https://www.workbuddy.ai/v2/report"
        );
        let headers = report_headers(&account, "rid");
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.ai")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some(
                crate::modules::official::desktop_user_agent(crate::modules::variant::WbVariant::Ai)
                    .as_str()
            )
        );
    }

    #[test]
    fn new_report_ids_are_uuid_and_suffixed() {
        let (conv_a, rid_a) = new_report_ids();
        let (conv_b, rid_b) = new_report_ids();
        let unique: std::collections::HashSet<&String> =
            [&conv_a, &rid_a, &conv_b, &rid_b].into_iter().collect();
        assert_eq!(unique.len(), 4, "连调两次应得到 4 个互异 id");
        for (conv, rid) in [(&conv_a, &rid_a), (&conv_b, &rid_b)] {
            assert_eq!(conv.len(), 36);
            assert!(uuid::Uuid::parse_str(conv).is_ok(), "conversationId 应为合法 UUID");
            assert_eq!(&conv[14..15], "4", "UUIDv4 版本位");
            assert!(
                matches!(&conv[19..20], "8" | "9" | "a" | "b"),
                "RFC4122 variant 位"
            );
            assert_eq!(rid, &format!("{conv}-r1"));
        }
    }

    #[test]
    fn parse_report_response_accepts_only_http_200_and_zero_or_missing_code() {
        assert_eq!(
            parse_report_response(200, r#"{"code":0,"msg":"OK","requestId":"x"}"#, ""),
            Ok(())
        );
        assert_eq!(parse_report_response(200, r#"{"msg":"ok"}"#, ""), Ok(()));
        assert_eq!(
            parse_report_response(200, r#"{"code":"0"}"#, ""),
            Ok(()),
            "非整数 code 按缺省处理"
        );
        let rejected = parse_report_response(200, r#"{"code":10085,"msg":"blocked"}"#, "")
            .expect_err("code != 0 必须失败");
        assert!(rejected.contains("10085"), "{rejected}");
        assert!(rejected.contains("blocked"), "{rejected}");
        let unparsable = parse_report_response(200, "<html>gateway</html>", "")
            .expect_err("非 JSON 必须失败");
        assert!(unparsable.contains("无法解析"), "{unparsable}");
        let server_error = parse_report_response(500, r#"{"code":500,"message":"boom"}"#, "")
            .expect_err("HTTP 500 必须失败");
        assert!(server_error.contains("HTTP 500"), "{server_error}");
        let transport = parse_report_response(0, "error sending request", "")
            .expect_err("传输失败必须失败");
        assert!(transport.contains("HTTP 0"), "{transport}");
        assert!(parse_report_response(302, "", "").is_err());
    }

    /// 业务错误分支的 `msg` 取自已解析 JSON：若 token 在原始 body 里是 JSON 转义形态
    /// （如 `\u0054`），原始文本的 replace 匹配不到，必须在 `short()` 截断之前对 `msg` 再脱敏。
    #[test]
    fn parse_report_response_redacts_escaped_token_in_msg_before_truncation() {
        let token = "TEST-AT-ESC-SECRET";
        let escaped = r#"\u0054EST-AT-ESC-SECRET"#;
        let body = format!(r#"{{"code":10085,"msg":"rejected token {escaped}"}}"#);
        let error = parse_report_response(200, &body, token).expect_err("code != 0 必须失败");
        assert!(error.contains("10085"), "{error}");
        assert!(error.contains("***"), "转义回显的 token 应被脱敏：{error}");
        assert!(!error.contains(token), "错误不得泄露 token：{error}");
        assert!(!error.contains("EST-AT"), "不得留下 token 残片：{error}");

        // 解析后的 msg 里 token 跨过 160 字符截断边界：也必须先脱敏再截断，不留前缀。
        let long_body = format!(
            r#"{{"code":10085,"msg":"{}{escaped}{}"}}"#,
            "x".repeat(150),
            "y".repeat(20)
        );
        let error = parse_report_response(200, &long_body, token).expect_err("code != 0 必须失败");
        assert!(error.contains("***"), "{error}");
        assert!(error.chars().count() <= 220, "{error}");
        assert!(!error.contains("EST-AT"), "跨截断边界不得留残片：{error}");
    }

    #[test]
    fn redact_token_replaces_secret_and_ignores_empty() {
        assert_eq!(redact_token("bad TEST-AT here", "TEST-AT"), "bad *** here");
        assert_eq!(redact_token("unchanged", ""), "unchanged");
    }

    /// 把 `WB_SWITCH_HOME` 指向临时目录并在 drop 时还原：测试绝不读写真实 `~/.wb-switch`。
    struct HomeGuard {
        previous: Option<std::ffi::OsString>,
        root: PathBuf,
    }

    impl HomeGuard {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "wb-daily-chat-{label}-{}-{}",
                std::process::id(),
                now_ms()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let previous = std::env::var_os(crate::modules::config::HOME_ENV_VAR);
            std::env::set_var(crate::modules::config::HOME_ENV_VAR, &root);
            Self { previous, root }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(crate::modules::config::HOME_ENV_VAR, value),
                None => std::env::remove_var(crate::modules::config::HOME_ENV_VAR),
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// `WB_SWITCH_HOME` 是进程级全局变量：全 crate 改写它的用例共用 config 的串行锁。
    async fn lock_home_env() -> tokio::sync::MutexGuard<'static, ()> {
        crate::modules::config::test_support::lock_home_env().await
    }

    // ---------------------------------------------------------------------
    // 本地 mock HTTP 服务（仿 update_download.rs 的 RangeServer，不访问外网）
    // ---------------------------------------------------------------------

    #[derive(Clone, Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl CapturedRequest {
        fn header_values(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect()
        }
    }

    struct MockState {
        requests: Vec<CapturedRequest>,
        streak_days: i64,
        report_status: u16,
        report_body: String,
        drop_report: bool,
    }

    /// 迷你上报服务：`GET /activity/growth/streak` 回连登天数，`POST /v2/report` 回可配响应。
    struct ReportMock {
        address: String,
        state: Arc<Mutex<MockState>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ReportMock {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定 mock 端口失败");
            listener.set_nonblocking(true).expect("设置非阻塞失败");
            let address = listener
                .local_addr()
                .expect("读取 mock 地址失败")
                .to_string();
            let state = Arc::new(Mutex::new(MockState {
                requests: Vec::new(),
                streak_days: 0,
                report_status: 200,
                report_body: r#"{"code":0,"msg":"OK"}"#.to_string(),
                drop_report: false,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let handle = {
                let state = Arc::clone(&state);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let state = Arc::clone(&state);
                                std::thread::spawn(move || serve_mock(stream, &state));
                            }
                            Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock =>
                            {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                address,
                state,
                stop,
                handle: Some(handle),
            }
        }

        fn endpoints(&self) -> ReportEndpoints {
            ReportEndpoints {
                report_url: format!("http://{}/v2/report", self.address),
                streak_url: format!("http://{}/activity/growth/streak", self.address),
            }
        }

        fn set_report(&self, status: u16, body: &str) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.report_status = status;
            state.report_body = body.to_string();
        }

        fn set_drop_report(&self, drop_it: bool) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.drop_report = drop_it;
        }

        fn set_streak_days(&self, days: i64) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.streak_days = days;
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .requests
                .clone()
        }

        fn request_count(&self, method: &str, path: &str) -> usize {
            self.requests()
                .iter()
                .filter(|request| request.method == method && request.path == path)
                .count()
        }
    }

    impl Drop for ReportMock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve_mock(mut stream: TcpStream, state: &Arc<Mutex<MockState>>) {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(_) => return,
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_string();
                let value = value.trim().to_string();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        while buffer.len() < head_end + content_length {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(_) => break,
            }
        }
        let body_end = (head_end + content_length).min(buffer.len());
        let body = String::from_utf8_lossy(&buffer[head_end..body_end]).to_string();
        let (status, response_body, drop_report) = {
            let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
            state.requests.push(CapturedRequest {
                method: method.clone(),
                path: path.clone(),
                headers,
                body,
            });
            if method == "GET" && path == "/activity/growth/streak" {
                (
                    200,
                    format!(
                        r#"{{"code":0,"data":{{"streak":{{"days":{}}}}}}}"#,
                        state.streak_days
                    ),
                    false,
                )
            } else if method == "POST" && path == "/v2/report" {
                (
                    state.report_status,
                    state.report_body.clone(),
                    state.drop_report,
                )
            } else {
                (
                    404,
                    r#"{"code":404,"message":"not found"}"#.to_string(),
                    false,
                )
            }
        };
        if drop_report {
            // 不回包直接断连：模拟传输层失败。
            return;
        }
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    /// 测试账号：明文假 token 一眼可辨；`expiresAt` 设到 2100 年，确保 `ensure_fresh_token`
    /// 判定「未过期」而不去发真实刷新请求。
    fn cn_account(id: &str, uid: &str, token: &str) -> Value {
        json!({
            "id": id,
            "uid": uid,
            "nickname": format!("测试号-{id}"),
            "variant": "cn",
            "access_token": token,
            "refresh_token": "TEST-RT",
            "expiresAt": 4_102_444_800_000_i64,
        })
    }

    #[tokio::test]
    async fn ensure_sent_posts_single_event_array_with_contract_headers_and_logs_ok() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a1-a2");
        let mock = ReportMock::start();
        let account = cn_account("acc-1", "uid-1", "TEST-AT-1");

        let first = ensure_sent_today_with(vec![account.clone()], 0, Some(mock.endpoints())).await;
        assert_eq!(first["sent"], 1);
        assert_eq!(first["skipped"], 0);
        assert_eq!(first["failed"], 0);
        assert_eq!(mock.request_count("POST", "/v2/report"), 1);
        assert_eq!(mock.request_count("GET", "/activity/growth/streak"), 1);

        let requests = mock.requests();
        let post = requests
            .iter()
            .find(|request| request.method == "POST")
            .expect("应有 POST /v2/report");
        let body: Value = serde_json::from_str(&post.body).expect("请求体应为 JSON");
        let events = body.as_array().expect("请求体应为 JSON 数组");
        assert_eq!(events.len(), 1, "顶层数组恰好 1 个事件");
        assert_eq!(events[0].as_object().map(|object| object.len()), Some(36));
        assert_eq!(events[0]["userId"], "uid-1");
        assert_eq!(events[0]["eventCode"], "chat_request_send");

        assert_eq!(
            post.header_values("content-type"),
            vec!["application/json;charset=UTF-8"],
            "Content-Type 线上只能出现一次且与实测一致"
        );
        assert_eq!(post.header_values("x-domain"), vec!["www.workbuddy.cn"]);
        assert_eq!(post.header_values("x-product"), vec!["SaaS"]);
        assert_eq!(
            post.header_values("accept"),
            vec!["application/json, text/plain, */*"]
        );
        assert_eq!(post.header_values("authorization"), vec!["Bearer TEST-AT-1"]);
        assert_eq!(post.header_values("x-user-id"), vec!["uid-1"]);
        let request_id = post.header_values("x-request-id");
        assert_eq!(request_id.len(), 1);
        assert_eq!(request_id[0].len(), 32, "X-Request-ID 应为 32 位 hex");
        assert!(
            request_id[0]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "X-Request-ID 应为小写 hex：{}",
            request_id[0]
        );
        assert_ne!(
            request_id[0],
            events[0]["requestId"].as_str().unwrap_or_default(),
            "头内 X-Request-ID 与事件内 requestId 不同源"
        );
        assert!(post.header_values("x-device-token").is_empty());
        let ua = post.header_values("user-agent");
        assert_eq!(ua.len(), 1, "User-Agent 只应有一份：{ua:?}");
        assert!(
            ua[0].starts_with("WorkBuddy/"),
            "三段式桌面 UA，实际：{}",
            ua[0]
        );

        let logs = load_logs();
        assert_eq!(logs.len(), 1);
        let row = &logs[0];
        assert_eq!(row["ok"], true);
        assert_eq!(row["event"], "chat_request_send");
        assert_eq!(row["daysBefore"], 0);
        assert_eq!(row["email"], "测试号-acc-1");
        let conv = events[0]["conversationId"].as_str().expect("事件应带 conversationId");
        assert_eq!(row["conversationId"], conv);
        assert_eq!(row["requestId"], format!("{conv}-r1"));
        for legacy_key in [
            "phrase",
            "verify",
            "daysAfter",
            "chatSent",
            "sessionRevokedAfterChat",
        ] {
            assert!(
                row.get(legacy_key).is_none(),
                "新日志行不得再写 {legacy_key}"
            );
        }
        let log_text = std::fs::read_to_string(logs_file()).unwrap();
        assert!(!log_text.contains("TEST-AT-1"), "日志不得包含 token 子串");
        assert!(!log_text.contains("TEST-RT"), "日志不得包含 refresh_token 子串");

        // A2 同日幂等：再跑一轮只 skipped，不再发请求、不再写日志。
        let second = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(second["sent"], 0);
        assert_eq!(second["skipped"], 1);
        assert_eq!(mock.request_count("POST", "/v2/report"), 1);
        assert_eq!(mock.request_count("GET", "/activity/growth/streak"), 1);
        assert_eq!(load_logs().len(), 1);
    }

    #[tokio::test]
    async fn ensure_sent_failure_marks_not_ok_and_next_round_retries() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a3");
        let mock = ReportMock::start();
        mock.set_report(500, r#"{"code":500,"message":"boom"}"#);
        let account = cn_account("acc-3", "uid-3", "TEST-AT-3");

        let first = ensure_sent_today_with(vec![account.clone()], 0, Some(mock.endpoints())).await;
        assert_eq!(first["failed"], 1);
        assert_eq!(first["sent"], 0);
        let results = first["results"].as_array().expect("results 应为数组");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], false);
        let error = results[0]["error"].as_str().expect("失败行应带 error");
        assert!(error.contains("HTTP 500"), "{error}");
        let logs = load_logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["ok"], false);
        assert!(!sent_today(&logs, "acc-3", &today_str()));

        mock.set_report(200, r#"{"code":0,"msg":"OK"}"#);
        let second = ensure_sent_today_with(vec![account.clone()], 0, Some(mock.endpoints())).await;
        assert_eq!(second["sent"], 1);
        assert_eq!(second["failed"], 0);
        let logs = load_logs();
        assert_eq!(logs.len(), 2, "当天保留 1 条失败 + 1 条成功");
        assert_eq!(logs.iter().filter(|row| row["ok"] == true).count(), 1);

        let third = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(third["sent"], 0);
        assert_eq!(third["skipped"], 1);
        assert_eq!(mock.request_count("POST", "/v2/report"), 2);
    }

    #[tokio::test]
    async fn ensure_sent_code_nonzero_fails_without_retry() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a4");
        let mock = ReportMock::start();
        mock.set_report(200, r#"{"code":10085,"msg":"blocked"}"#);
        let account = cn_account("acc-4", "uid-4", "TEST-AT-4");

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        assert_eq!(result["sent"], 0);
        let error = result["results"][0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("10085"), "{error}");
        assert_eq!(mock.request_count("POST", "/v2/report"), 1, "同轮不得重试");
        assert!(load_logs().iter().all(|row| row["ok"] != true));
    }

    /// 业务码非 0 时服务端回显的 token 是 JSON 转义形态：端到端仍必须脱敏为 `***`。
    #[tokio::test]
    async fn ensure_sent_code_nonzero_redacts_json_escaped_token_in_msg() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a13-escaped");
        let mock = ReportMock::start();
        let token = "TEST-AT-ESC-13";
        mock.set_report(
            200,
            r#"{"code":10085,"msg":"rejected token \u0054EST-AT-ESC-13"}"#,
        );
        let account = cn_account("acc-13-escaped", "uid-13", token);

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        let error = result["results"][0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("***"), "转义回显的 token 应被替换：{error}");
        assert!(!error.contains(token), "结果不得泄露 token：{error}");
        assert!(!error.contains("EST-AT"), "不得留下 token 残片：{error}");
        let logs = load_logs();
        let log_error = logs[0]["error"].as_str().unwrap_or_default();
        assert!(log_error.contains("***"), "{log_error}");
        assert!(!log_error.contains(token), "日志不得泄露 token：{log_error}");
        let log_text = std::fs::read_to_string(logs_file()).unwrap();
        assert!(!log_text.contains("EST-AT"));
    }

    #[tokio::test]
    async fn ensure_sent_401_does_not_retry_fallback_or_write_auto_disabled() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a5");
        let mock = ReportMock::start();
        mock.set_report(401, r#"{"message":"Session has been revoked"}"#);
        let account = cn_account("acc-5", "uid-5", "TEST-AT-5");

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        assert_eq!(mock.request_count("POST", "/v2/report"), 1, "401 不得重试");
        assert_eq!(mock.requests().len(), 2, "只允许 1 次 GET streak + 1 次 POST");
        let result_text = result.to_string();
        assert!(!result_text.contains("chat_auto_disabled"));
        assert!(!result_text.contains("sessionRevokedAfterChat"));
        let logs = load_logs();
        assert!(logs.iter().all(|row| row["ok"] != true));
        let log_text = std::fs::read_to_string(logs_file()).unwrap();
        assert!(!log_text.contains("chat_auto_disabled"));
        assert!(!log_text.contains("sessionRevokedAfterChat"));
        assert!(
            !crate::modules::config::accounts_file().exists(),
            "上报链路不得写账号库（旧停用键不落盘）"
        );
    }

    #[tokio::test]
    async fn ensure_sent_ignores_legacy_chat_auto_disabled_flag() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a6");
        let mock = ReportMock::start();
        let mut account = cn_account("acc-6", "uid-6", "TEST-AT-6");
        account["chat_auto_disabled"] = json!(true);
        account["chat_auto_disabled_at"] = json!(1_798_000_000_000_i64);
        account["chat_auto_disabled_reason"] = json!("旧版秒吊销暂停");

        let result = ensure_sent_today_with(vec![account.clone()], 0, Some(mock.endpoints())).await;
        assert_eq!(result["sent"], 1, "旧停用键不再拦截上报");
        assert_eq!(mock.request_count("POST", "/v2/report"), 1);
        assert_eq!(account["chat_auto_disabled"], true, "旧键原样不动");
        assert_eq!(account["chat_auto_disabled_reason"], "旧版秒吊销暂停");
    }

    #[tokio::test]
    async fn ensure_sent_respects_legacy_success_log_and_prunes_old_rows() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a7");
        let mock = ReportMock::start();
        let day = today_str();
        let old_day = (chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d").unwrap()
            - chrono::Duration::days(40))
        .format("%Y-%m-%d")
        .to_string();
        let legacy_row = json!({
            "ts": 1_798_700_000_000_i64,
            "day": day,
            "accountKey": "a",
            "email": "旧号",
            "phrase": "早上好",
            "daysBefore": 0,
            "daysAfter": 1,
            "verify": "new",
            "ok": true,
            "conversationId": "conv-old",
            "requestId": "cmb-old",
        });
        let stale_row = json!({
            "ts": 1_i64, "day": old_day, "accountKey": "c", "email": "旧号2", "ok": true,
        });
        std::fs::create_dir_all(store_dir()).unwrap();
        std::fs::write(
            logs_file(),
            serde_json::to_string_pretty(&json!([legacy_row, stale_row])).unwrap(),
        )
        .unwrap();

        let account_a = cn_account("a", "uid-a", "TEST-AT-A");
        let account_b = cn_account("b", "uid-b", "TEST-AT-B");
        let result =
            ensure_sent_today_with(vec![account_a, account_b], 0, Some(mock.endpoints())).await;
        assert_eq!(result["skipped"], 1, "旧格式今日成功行阻止重发");
        assert_eq!(result["sent"], 1);
        assert_eq!(mock.request_count("POST", "/v2/report"), 1);
        let requests = mock.requests();
        let post = requests
            .iter()
            .find(|request| request.method == "POST")
            .expect("应有 POST /v2/report");
        let body: Value = serde_json::from_str(&post.body).unwrap();
        assert_eq!(body[0]["userId"], "uid-b", "只给没有今日成功行的 b 上报");

        let logs = load_logs();
        assert_eq!(logs.len(), 2, "40 天前旧行被裁剪，今日旧行 + b 新行保留");
        let kept_legacy = logs
            .iter()
            .find(|row| row["accountKey"] == "a")
            .expect("旧成功行必须保留");
        assert_eq!(kept_legacy["phrase"], "早上好");
        assert_eq!(kept_legacy["verify"], "new");
        assert_eq!(kept_legacy["ok"], true);
        assert!(logs.iter().all(|row| row["accountKey"] != "c"));
        let new_row = logs
            .iter()
            .find(|row| row["accountKey"] == "b")
            .expect("b 应有新日志行");
        assert_eq!(new_row["ok"], true);
        assert_eq!(new_row["event"], "chat_request_send");
    }

    #[tokio::test]
    async fn ensure_sent_before_hour_short_circuits_without_requests() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a8");
        let mock = ReportMock::start();
        let account = cn_account("acc-8", "uid-8", "TEST-AT-8");

        let blocked =
            ensure_sent_today_with(vec![account.clone()], 24, Some(mock.endpoints())).await;
        assert_eq!(blocked["reason"], "before_chat_hour");
        assert_eq!(blocked["sent"], 0);
        assert!(mock.requests().is_empty(), "时间窗外不得发任何请求");
        assert!(!logs_file().exists(), "时间窗外不得写日志");

        let allowed = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(allowed["sent"], 1);
    }

    /// 旧明文 + 快照新：连登只读探测在发请求前短路，不发起网络请求。
    #[tokio::test]
    async fn stale_plaintext_streak_read_short_circuits_with_managed_message() {
        let mock = ReportMock::start();
        let api_marker = 1_700_000_000_000_i64;
        let stale = json!({
            "id": "stale-plain",
            "variant": "cn",
            "access_token": "OLD_AT",
            "refresh_token": "OLD_RT",
            "refreshedAt": api_marker,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": true, "envelope": "…"},
                "refreshedAt": api_marker + 60_000,
            },
        });
        assert_eq!(
            read_streak_days_at(&stale, &mock.endpoints().streak_url).await,
            None
        );
        assert!(mock.requests().is_empty(), "托管守卫命中时不得发出请求");
    }

    /// 旧明文 + 快照新：`ensure_sent_today_with` 对该账号不发任何请求，逐账号记失败并带托管提示，
    /// 且不伪造成功记录（下一轮仍会重试）。
    #[tokio::test]
    async fn ensure_sent_today_skips_managed_account_without_request() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("managed-skip");
        let mock = ReportMock::start();
        let api_marker = 1_700_000_000_000_i64;
        let stale = json!({
            "id": "stale-plain-daily",
            "nickname": "托管测试号",
            "variant": "cn",
            "access_token": "OLD_AT",
            "refresh_token": "OLD_RT",
            "refreshedAt": api_marker,
            "desktop_credentials": {
                "access_token": {"$wbEncrypted": true, "envelope": "…"},
                "refreshedAt": api_marker + 60_000,
            },
        });
        let value = ensure_sent_today_with(vec![stale], 0, Some(mock.endpoints())).await;
        assert_eq!(value["sent"], 0);
        assert_eq!(value["failed"], 1);
        let results = value["results"].as_array().expect("results 应为数组");
        assert_eq!(results.len(), 1);
        let row = &results[0];
        assert_eq!(row["email"], "托管测试号");
        assert_eq!(row["ok"], false);
        assert!(row["daysBefore"].is_null());
        assert!(row["conversationId"].is_null());
        let error = row["error"].as_str().expect("失败行应带 error");
        assert!(error.contains("托管"), "失败原因应是托管提示：{error}");
        assert!(!error.contains("OLD_AT"), "失败原因不得泄露 token：{error}");
        assert!(mock.requests().is_empty(), "托管账号不得发任何请求");

        // 不写成功记录：日志为空，`sent_today` 不认为今天已上报。
        let logs = load_logs();
        assert!(logs.is_empty(), "托管账号不应落任何日志：{logs:?}");
        assert!(!sent_today(&logs, "stale-plain-daily", &today_str()));
    }

    #[tokio::test]
    async fn ensure_sent_transport_error_is_failure_not_panic() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a10");
        let mock = ReportMock::start();
        mock.set_drop_report(true);
        let account = cn_account("acc-10", "uid-10", "TEST-AT-10");

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        assert_eq!(result["sent"], 0);
        let error = result["results"][0]["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with("活跃上报失败（HTTP 0）"),
            "传输失败应归类为 HTTP 0：{error}"
        );
        assert_eq!(mock.request_count("POST", "/v2/report"), 1, "传输失败不得同轮重试");
        assert_eq!(load_logs().len(), 1);
        assert_eq!(load_logs()[0]["ok"], false);
    }

    #[tokio::test]
    async fn ensure_sent_redacts_token_echoed_by_server() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a11");
        let mock = ReportMock::start();
        let token = "TEST-AT-ECHO-SECRET";
        mock.set_report(
            401,
            r#"{"message":"Session has been revoked for token TEST-AT-ECHO-SECRET"}"#,
        );
        let account = cn_account("acc-11", "uid-11", token);

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        let error = result["results"][0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("***"), "回显 token 应被替换：{error}");
        assert!(!error.contains(token), "结果不得泄露 token：{error}");
        assert!(
            error.chars().count() <= 220,
            "错误文本过长（{} 字符）：{error}",
            error.chars().count()
        );
        let logs = load_logs();
        let log_error = logs[0]["error"].as_str().unwrap_or_default();
        assert!(log_error.contains("***"), "{log_error}");
        assert!(!log_error.contains(token), "日志不得泄露 token：{log_error}");
        let log_text = std::fs::read_to_string(logs_file()).unwrap();
        assert!(!log_text.contains(token));
    }

    /// 长 token 被服务端回显且跨越 160 字符截断边界：必须先脱敏再截断，不能留 token 前缀残片。
    #[tokio::test]
    async fn ensure_sent_long_token_spanning_truncation_boundary_is_not_leaked() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("a11-boundary");
        let mock = ReportMock::start();
        let token = format!("TEST-AT-BOUNDARY-{}", "Z".repeat(48));
        // `{"message":"` 占 12 字符，补 138 个 x 让 token 从第 150 字符开始；
        // 旧实现先截 160 字符会把 token 前 10 个字符 ("TEST-AT-BO") 留在错误文本里。
        let body = format!(
            r#"{{"message":"{}{}"}}"#,
            "x".repeat(138),
            token
        );
        mock.set_report(401, &body);
        let account = cn_account("acc-11-boundary", "uid-11-boundary", &token);

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["failed"], 1);
        let error = result["results"][0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(error.contains("***"), "回显 token 应被替换：{error}");
        assert!(
            error.chars().count() <= 220,
            "错误文本过长（{} 字符）：{error}",
            error.chars().count()
        );
        let logs = load_logs();
        let log_error = logs[0]["error"].as_str().unwrap_or_default();
        let log_text = std::fs::read_to_string(logs_file()).unwrap();
        for text in [error, log_error, log_text.as_str()] {
            for len in 8..=token.len() {
                let prefix = &token[..len];
                assert!(
                    !text.contains(prefix),
                    "泄露 token {len} 字符前缀（{prefix}）：{text}"
                );
            }
        }
    }

    /// 回读响应带天数时 `daysBefore` 如实入日志（用于事后抽样对账）。
    #[tokio::test]
    async fn ensure_sent_records_days_before_from_streak() {
        let _serial = lock_home_env().await;
        let _home = HomeGuard::new("days-before");
        let mock = ReportMock::start();
        mock.set_streak_days(4);
        let account = cn_account("acc-12", "uid-12", "TEST-AT-12");

        let result = ensure_sent_today_with(vec![account], 0, Some(mock.endpoints())).await;
        assert_eq!(result["sent"], 1);
        assert_eq!(result["results"][0]["daysBefore"], 4);
        assert_eq!(load_logs()[0]["daysBefore"], 4);
    }
}
