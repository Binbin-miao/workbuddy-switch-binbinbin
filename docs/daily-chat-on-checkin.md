# 签到后自动上报活跃（点亮额度活跃地图）

服务端的「月活跃地图」只认**当天有活跃行为**，光签到不记录。实测（2027-01-01，账号「秘制硅脂」CN 档，
见 `.scratch/active-map-audit/report_probe_result.md`）：向 `POST https://www.workbuddy.cn/v2/report`
发一条 `eventCode=chat_request_send` 的单元素 JSON 数组，HTTP 200 受理后约 2 分钟，`GET /activity/growth/streak`
的 `days` / `month_total_days` 即 +1。因此签到后只发这一条**活跃上报**——不调用任何对话接口、不消耗积分。

## 数据流

```
run_checkin_all(手动/网页点击)          run_checkin_cycle(启动 + 每 30 分钟)
        │                                        │
        ├── checkin_all_rows() 逐号签到           ├── maybe_daily_chat(eligible)   ← 先上报，与签到窗口无关
        │                                        │        │
        └── maybe_daily_chat(accounts) ──────────┤        ├── 今天没成功上报过的账号
                                                 ▼        ▼
                                     daily_chat::ensure_sent_today(accounts)
                                                 │
                        ┌────────────────────────┼─────────────────────────┐
                        ▼                        ▼                         ▼
                  load_logs()        串行上报 + 3~8 秒间隔        prune + 一次落盘
              已报过 → skipped  读 streak(daysBefore) →        daily_chat_logs.json
                                 POST /v2/report（单事件）
```

## 三条不变量

1. **每号每天最多成功一次**：`daily_chat_logs.json` 里当天有 `ok: true` 就不再上报。
   失败行也记录（`ok: false`），但**不算数**——下一轮会自动重试。
2. **失败绝不影响签到**：上报结果只进 `chat` 汇总字段，签到行的 `result` / `error` 一个字段都不改。
3. **串行 + 间隔，且有发送下限**：账号之间隔 3~8 秒逐个报（同一天同一账号间隔恒定），
   **本地 09:00 前整轮不发**（`chat_after_hour`，默认 9；0 表示不限制）；同一进程内由
   `RunFlagGuard` 防重入。00:25 并发齐发点不亮活跃地图，正是这次要修的根因。

## 上报契约（`POST /v2/report`）

- **URL**：`https://www.workbuddy.cn/v2/report`（国际版 `www.workbuddy.ai`，生产只走 `allows_auto_checkin` 过滤后的 CN 账号）。
- **Body**：顶层 JSON 数组、恰好 1 个事件对象、36 个字段（`eventCode=chat_request_send`、`mode=craft`、
  `conversationId` 为 UUIDv4、`requestId="{conv}-r1"`、`requestModelId=deepseek-v4.1-flash` 等），
  字段集与实测脚本 `.scratch/active-map-audit/report_probe.py` 逐字一致；改字段集必须同步更新
  `build_report_event` 与用例 `build_report_event_has_exactly_36_probe_fields`。
- **请求头**：`Authorization: Bearer {access_token}`、`Accept: application/json, text/plain, */*`、
  `X-User-Id`（账号有 uid 时）、`X-Domain`（= `report_host`）、`X-Product: SaaS`、`X-Request-ID`（32 位小写 hex，
  每次请求新生成，与事件内 `requestId` 不同）、三段式桌面 `User-Agent`、**单一** `Content-Type: application/json;charset=UTF-8`。
  不带 `X-Device-Token` / `Origin` / `Referer` 等对话头。
- **成功判据**：HTTP 200 且业务 `code` 为 0 或缺省（`parse_report_response`）。不依赖 2 分钟后的 streak 变化。
- **不重试、不回落**：失败（含 401 / 传输错误 / 业务码非 0）只记 `ok:false`，本轮不重试、不换域名；
  下一轮由 `sent_today`（只认成功）自然重试。`401` 也不再写任何「停用」标记。

## 日志格式

`~/.wb-switch/daily_chat_logs.json`（文件名沿用旧名以兼容历史记录），新行：

```json
{
  "ts": 1798764000000,
  "day": "2027-01-01",
  "accountKey": "acc-id-or-email",
  "email": "账号展示名",
  "event": "chat_request_send",
  "conversationId": "0f1c…-uuid4",
  "requestId": "0f1c…-uuid4-r1",
  "daysBefore": 0,
  "ok": true
}
```

失败行同样落盘，外加 `"ok": false` 与 `"error": "活跃上报失败（HTTP 500）：…"`（令牌明文已替换为 `***`；先脱敏后截断，业务码非 0 时 `msg` 取自已解析 JSON，JSON 转义形态的回显也会在截断前替换）。
不写 token / 请求头 / `phrase` / `verify` / `daysAfter`。旧格式行（带 `phrase`/`verify`/`daysAfter`）原样兼容：
读路径只看 `day` / `accountKey` / `ok`，30 天内旧行保留、超期按原逻辑裁剪。

## 文件索引

| 位置 | 作用 |
|---|---|
| `crates/wb-switch-core/src/modules/daily_chat.rs:194` | `build_report_event` 36 字段事件（纯函数，便于测试） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:241` | `report_headers` 上报请求头（移除 Content-Type，由传输层独占写入） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:274` | `parse_report_response` 成功判据（HTTP 200 + code 0/缺省；业务错误 msg 先脱敏再截断） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:309` | `send_report_event` 发送单事件数组（不重试、错误脱敏） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:359` | `ensure_sent_today` 时间窗拦截 + 串行上报（3~8 秒间隔）+ 落盘 |
| `crates/wb-switch-core/src/modules/daily_chat.rs:64` | `should_chat_now` 发送下限判定（`after_hour = 0` 不限时；`web_activity` 复用） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:72` | `chat_gap_ms` 账号间隔（3000~8000 ms，同输入恒定；`web_activity` 复用） |
| `crates/wb-switch-core/src/modules/daily_chat.rs:98` | `sent_today` 当天是否已成功上报（只认 `ok: true`） |
| `crates/wb-switch-core/src/modules/checkin.rs:956` | `maybe_daily_chat` 开关与名单过滤，并传出 `chat_after_hour` |
| `crates/wb-switch-core/src/modules/checkin.rs:935` | 手动 / 网页签到后的接线 |
| `crates/wb-switch-core/src/modules/checkin.rs:767` | 定时轮次的接线（在窗口判断之前） |
| `crates/wb-switch-core/src/modules/config.rs:314` | `chat_on_checkin` 默认 `true` |
| `crates/wb-switch-core/src/modules/config.rs:317` | `chat_after_hour` 默认 `9`（本地 09:00 前不发，0 = 不限制） |
| `crates/wb-switch-core/src/modules/config.rs:1415` | `http_request_raw_with_content_type`（单一 Content-Type，上报独占使用） |
| `src/pages/SettingsPage.tsx:764` | 设置页开关行 |
| `src/lib/types.ts:787` | 前端配置字段 `chat_on_checkin` |

## 避坑备忘

- **别把上报塞进签到循环里逐号发**：签到循环刻意有 3–8 秒随机间隔（防自动化指纹），
  上报塞进去会让「同时开启」变成排长队。必须**签完之后独立成轮，串行发送并保留 3~8 秒
  账号间隔**，别塞进签到账号循环 —— 也别退回「同一秒多号齐发」，那正是点不亮活跃地图的根因。
- **别去掉发送下限**：本地 09:00 前整轮不发（`chat_after_hour`，默认 9，0 = 不限制）。
  00:25 那一批落在服务端跨日结算边界上，发了也不点亮当天。
- **别用签到日志判断「今天报过没有」**：签到日志只在真正提交签到时写，白天手动签过的账号
  不会再有新行，会把活跃漏掉。所以单独用 `daily_chat_logs.json`。
- **别在每个账号的任务里各自写盘**：4 个账号各自 `read → append → write` 会互相覆盖，
  统一在 `ensure_sent_today_with` 收尾时写一次。
- **别把失败行当成「已报」**：`sent_today` 只看 `ok: true`，否则一次网络抖动就整天不补。
- **别重试 / 别回落 / 别写停用标记**：一次上报失败只记 `ok:false`，本轮不重试、不换第二域名；
  旧版因「对话后秒吊销」写入的 `chat_auto_disabled` / `chat_auto_disabled_at` /
  `chat_auto_disabled_reason` **不再读取、不再写入、也不删除**（账号库原样保留，重新扫码登录仍会按
  `account.rs` 原逻辑清除）。
- **别写双 Content-Type**：`reqwest` 的 `.header()` 是追加语义，上报必须走
  `http_request_raw_with_content_type` 独占写入唯一 `Content-Type`，`report_headers` 里先移除它。
- **别忘了刷 token**：签到路径刷的是它手里那份副本，`ensure_sent_today` 拿到的账号可能还是旧
  token。每个账号先 `ensure_fresh_token`，否则「最该补活跃的那批账号」会整片 401。
- **别让单号 panic 拖垮整轮**：每个账号的计算体跑在独立 `tokio::spawn` 里，`JoinError` 只记一次
  `failed`。改回 inline await 的话，一个 panic 会 unwind 整个后台签到 loop。
- **国际版没有成长中心**：`allows_auto_checkin` 已经用 `supports_checkin()` 挡掉了，
  新增入口时别绕开这个过滤，否则会朝不存在的接口发请求。
