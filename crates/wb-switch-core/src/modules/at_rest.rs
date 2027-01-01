//! WorkBuddy 客户端「加密信封」凭据的现解现用（`$wbEncrypted` 字段信封）。
//!
//! ## 为什么需要它
//!
//! WorkBuddy 5.6 起把登录态里的 `accessToken` / `refreshToken` 以本地 at-rest 密钥
//! 加密成 `{"$wbEncrypted":1,"envelope":"<base64(JSON)>"}` 信封。账号库里因此可能出现
//! 两类「没有明文可用」的账号：
//!
//! - **纯信封账号**：顶层 `access_token` 本身就是信封（没有明文族可回落）；
//! - **双凭据账号**（`dual_credentials`）：工具明文族与客户端快照族（`desktop_credentials`）
//!   并存，而客户端侧（快照或 live 认证文件）的代次更新，明文族已经落后。
//!
//! 跨机实测（18h，2026-12-27~28）的会话模型：同账号可同时存在多条会话（不同机器 /
//! IP），同 sid 刷新不会吊销其它 sid，官方客户端每小时刷新自己的会话并持续有效。
//! 所以客户端信封族是**当前最鲜凭据**：只要它不比明文族旧（见
//! [`prefer_client_envelope_with`]）就优先用它；纯信封账号没有明文可回落；反过来明文族
//! 确实更新（门控为 `false`）时也绝不把请求钉到旧信封上。
//!
//! 客户端信封本身是可解的：本机 WorkBuddy 自带 Electron 在 `ELECTRON_RUN_AS_NODE=1`
//! 时就是 Node，`process._linkedBinding('electron_browser_workbuddy_storage').loggerGet()`
//! 会返回 `{"atRestSecretKey":…}`；`key = SHA-256(atRestSecretKey)`，
//! `keyId = hex_lower(SHA-256(key))[..16]`，信封内层是 AES-256-GCM（`suite=1`），
//! AAD 逐字段带长度前缀绑定（见 [`field_aad`]）。
//!
//! 所以这里做「现解现用」：在签到、积分、每日对话、成长任务等**全部自动化活动路径**
//! 按需（每个入口一次）解出客户端当前会话的明文 AT，构造一个**请求副本**（去掉
//! refresh 族与信封字段、只带明文 `access_token`），请求完即丢。
//!
//! ## 硬约束（改这个模块前先读）
//!
//! - 明文 token、派生 key、`atRestSecretKey` **绝不落盘、不进日志、不进错误文案**，
//!   也不写回账号库；副本只在内存里活一次请求的时间。
//! - 解不出来就是解不出来：任何失败都返回 `None`，调用方回落原有逻辑（原有 401 /
//!   托管提示语义原样保留），绝不 panic、绝不发空 Bearer。
//! - 副本没有 `refresh_token`，因此上游的 401 刷新分支不会因本次改动被触发——
//!   本次改动**不引入任何刷新/写库行为**。
//! - 仅 Windows 能取到 at-rest 密钥，其它平台 `client_backed_account` 直接 `None`
//!   （`account_has_client_envelope` / `client_account_with_token` 仍可用、可测）。
//! - 国内版 / 国际版（两档 `WbVariant`）都支持：live 认证文件按账号档位读取；取 key 时
//!   先试本档位 exe，再回退另一档位 exe（两档客户端共用同一 at-rest 密钥派生，跨机实测
//!   国内版 exe 的 `loggerGet()` 也能解国际版信封）。

use serde_json::{json, Value};

use crate::modules::account::{credentials_marker, get_str, is_envelope_value, variant_of};
use crate::modules::config::norm_ts;
use crate::modules::variant::WbVariant;

#[cfg(any(windows, test))]
use aes_gcm::aead::AeadInPlace;
#[cfg(any(windows, test))]
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
#[cfg(any(windows, test))]
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
#[cfg(any(windows, test))]
use base64::Engine as _;
#[cfg(any(windows, test))]
use sha2::{Digest, Sha256};

#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::process::Stdio;
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};
#[cfg(windows)]
use std::sync::Mutex;

/// 信封外层标记字段；值必须为 `1`（suite 之外的整信封版本）。
#[cfg(any(windows, test))]
const ENCRYPTED_FIELD: &str = "$wbEncrypted";
/// 信封外层承载 base64(内层 JSON) 的字段名。
#[cfg(any(windows, test))]
const ENVELOPE_PAYLOAD_FIELD: &str = "envelope";
/// 信封套件号：AES-256-GCM + 字段级 AAD。
#[cfg(any(windows, test))]
const SUITE_AES_256_GCM: u32 = 1;
/// AAD 里的协议魔数（`WB-AAD` + NUL，共 7 字节）。
#[cfg(any(windows, test))]
const AAD_MAGIC: &[u8] = b"WB-AAD\0";
/// AAD 里的版本字节。
#[cfg(any(windows, test))]
const AAD_VERSION: u8 = 0x01;
/// AAD 里的编码方案标签与算法标签（长度前缀）。
#[cfg(any(windows, test))]
const AAD_ENVELOPE_SCHEME: &[u8] = b"WBEV1";
#[cfg(any(windows, test))]
const AAD_ALGORITHM: &[u8] = b"sym-v1";
/// AAD 结尾的三个字节：framing（field）+ 两个保留零字节。
#[cfg(any(windows, test))]
const AAD_FRAMING_FIELD: u8 = 0x02;
/// GCM nonce / 认证标签的固定长度（令牌）。
#[cfg(any(windows, test))]
const NONCE_LEN: usize = 12;
#[cfg(any(windows, test))]
const TAG_LEN: usize = 16;
/// `keyId` 的固定形态：16 位小写十六进制。
#[cfg(any(windows, test))]
const KEY_ID_LEN: usize = 16;

/// 请求副本必须移除的凭据/健康字段：refresh 族、客户端快照、重登标记与失败痕迹。
///
/// 全移除而不是改写，是为了让副本在上游眼里就是一个「只有明文 AT 的普通账号」：
/// 没有 `refresh_token` 就不会触发 401 刷新，没有 `desktop_credentials` 就不会被判
/// 成信封态或「明文代次落后」（`envelope_token_error` 自然为 `None`）。
const STRIPPED_REQUEST_FIELDS: [&str; 9] = [
    "refresh_token",
    "refreshExpiresAt",
    "desktop_credentials",
    "dual_credentials",
    "needs_relogin",
    "needs_relogin_reason",
    "session_revoked",
    "refresh_failed_at",
    "refresh_failed_reason",
];

/// 是否被环境变量显式禁用信封解密（测试/离线排障开关）。
pub(crate) fn disabled_by_env() -> bool {
    std::env::var_os("WB_SWITCH_DISABLE_AT_REST").is_some()
}

/// 账号是否持有「客户端信封凭据」：`desktop_credentials.access_token` 为 `$wbEncrypted`
/// 对象，或顶层 `access_token` 为 `$wbEncrypted` 对象（纯信封账号）。
///
/// 纯函数、便宜，不 spawn 子进程、不读盘：用作 [`client_backed_account`] 的快速前置
/// 判断，绝大多数明文账号在这里就返回 `false`，不会为它们启动任何辅助进程。
pub fn account_has_client_envelope(account: &Value) -> bool {
    let snapshot_envelope = account
        .get("desktop_credentials")
        .and_then(|snapshot| snapshot.get("access_token"))
        .is_some_and(is_envelope_value);
    let top_level_envelope = account.get("access_token").is_some_and(is_envelope_value);
    snapshot_envelope || top_level_envelope
}

/// 客户端信封凭据是否该被当作权威凭据（纯函数，`live_root` 注入以便单测不读真实文件）。
///
/// 判定规则（两个凭据族谁刷新得更晚，谁作权威）：
///
/// - 顶层 `access_token` 即信封（纯信封账号，没有明文族可回落）→ `true`；
/// - 明文族没有代次标记（[`credentials_marker`] 为 `None`）→ `true`（沿既有行为）；
/// - 客户端侧代次 `c = max(快照 marker, live 同 uid 信封的 auth.lastRefreshTime)`：
///   `c > api_marker` → `true`，其余（含 `c == api_marker` 与客户端无有效标记）→ `false`。
///
/// `false` 时调用方回落既有逻辑：明文代次更新就用明文，托管态照旧走托管短路。
fn prefer_client_envelope_with(account: &Value, live_root: Option<&Value>) -> bool {
    // 纯信封账号：快路径，不需要 live 根、也不看任何 marker。
    if account.get("access_token").is_some_and(is_envelope_value) {
        return true;
    }
    let Some(api_marker) = credentials_marker(account) else {
        return true;
    };
    let snapshot_marker = account
        .get("desktop_credentials")
        .and_then(credentials_marker);
    let live_marker = get_str(account, "uid").and_then(|uid| live_envelope_marker(live_root, &uid));
    let client_marker = snapshot_marker.max(live_marker);
    client_marker.is_some_and(|client_marker| client_marker > api_marker)
}

/// live 认证文件里「同 uid 且 `auth.accessToken` 为信封」时的 `auth.lastRefreshTime`
/// （秒/毫秒统一为毫秒）；uid 不匹配 / 不是信封 / 无时间戳 → `None`。
fn live_envelope_marker(live_root: Option<&Value>, uid: &str) -> Option<i64> {
    let root = live_root?;
    live_envelope_from_root(root, uid)?;
    norm_ts(root.get("auth").and_then(|auth| auth.get("lastRefreshTime")))
}

/// 同步前置判定：本机此刻是否「有资格」把该账号解析成客户端请求副本。
/// 不发子进程、不取 key、不解密。纯信封账号不读 live 文件；其余读一次 live 根。
/// 契约：`can_resolve_client_account(a) == false` ⇒ `client_backed_account(a).await` 必为 `None`；
/// 反之不保证成功（取 key / 解密 / JWT 过期仍可能失败，调用方照常回落）。
pub fn can_resolve_client_account(account: &Value) -> bool {
    if disabled_by_env() || !cfg!(windows) {
        return false;
    }
    if !account_has_client_envelope(account) {
        return false;
    }
    if account.get("access_token").is_some_and(is_envelope_value) {
        return true;
    }
    can_resolve_with_live_root(account, live_auth_root_for(account).as_ref())
}

/// 纯判定（live 根注入；不看环境/平台、不读盘），供单测。
fn can_resolve_with_live_root(account: &Value, live_root: Option<&Value>) -> bool {
    account_has_client_envelope(account) && prefer_client_envelope_with(account, live_root)
}

/// 测试专用：串行化会修改 / 读取 `WB_SWITCH_DISABLE_AT_REST` 或密钥缓存的单测，防并发抖动。
#[cfg(test)]
pub(crate) static AT_REST_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 测试专用：把固定测试密钥种入本进程密钥缓存，返回用同一密钥封装的合成信封。
///
/// 供跨模块单测验证 `client_backed_account` 成功解出副本的分支：全程本地 AES-GCM，
/// 命中缓存不 spawn Electron 子进程、不读真实密钥、不联网。信封里封的是假字符串。
#[cfg(all(test, windows))]
pub(crate) fn seed_test_key_and_envelope(plain_at: &str) -> Value {
    let (key, key_id) = derive_at_rest_key("wb-switch-unit-test-at-rest-secret");
    let suite = SUITE_AES_256_GCM;
    let cipher = Aes256Gcm::new_from_slice(&key).expect("测试 AES-256-GCM 初始化");
    let nonce = [9u8; NONCE_LEN];
    let aad = field_aad(suite, &key_id);
    let mut buffer = plain_at.as_bytes().to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut buffer)
        .expect("测试信封加密");
    let inner = json!({
        "suite": suite,
        "keyId": key_id,
        "nonce": STANDARD.encode(nonce),
        "authTag": STANDARD.encode(tag.as_slice()),
        "ciphertext": STANDARD.encode(&buffer),
    });
    KEY_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .store_success(CachedKey {
            key,
            key_id,
            at: Instant::now(),
        });
    json!({
        "$wbEncrypted": 1,
        "envelope": STANDARD.encode(inner.to_string().as_bytes()),
    })
}

/// 尝试把账号解析成「客户端当前会话的明文请求副本」。
///
/// - 无客户端信封 → 立刻 `None`（不 spawn 子进程）；
/// - 非 Windows / 已置 `WB_SWITCH_DISABLE_AT_REST` → `None`；
/// - 明文族代次比客户端信封更新（`prefer_client_envelope_with` 为 `false`）→ `None`，
///   让调用方回落既有明文 / 托管逻辑，绝不把请求钉到旧信封 AT 上；
/// - 否则按序尝试候选信封：live 认证文件（同 uid）→ `account.desktop_credentials.access_token`
///   → `account.access_token`，取第一个「解密成功且 JWT `exp` 未过期（或没有 `exp`）」的明文；
/// - 解密用本进程缓存的 at-rest key（按信封 keyId 命中；10 分钟 TTL，并发单飞；取密钥失败后
///   60s 冷却期内直接 `None`，不 spawn 子进程）；
/// - 成功返回 [`client_account_with_token`] 副本；任何失败/异常一律 `None`（不 panic）。
pub async fn client_backed_account(account: &Value) -> Option<Value> {
    if disabled_by_env() || !account_has_client_envelope(account) {
        return None;
    }
    // 纯信封账号门控无需 live 根即可放行，不必为它先读文件；其余账号读一次 live 根，
    // 门控与候选阶段共用同一份，避免重复读盘与两次读之间状态漂移。
    let pure_envelope = account.get("access_token").is_some_and(is_envelope_value);
    let live_root = if pure_envelope {
        None
    } else {
        live_auth_root_for(account)
    };
    if !prefer_client_envelope_with(account, live_root.as_ref()) {
        return None;
    }
    resolve_client_account(account, live_root.as_ref()).await
}

/// 构造请求用副本（纯函数）：
///
/// - `access_token = at`（明文）；
/// - 移除 [`STRIPPED_REQUEST_FIELDS`]（`refresh_token` / `desktop_credentials` /
///   `dual_credentials` / 重登与刷新失败标记等）；
/// - `expiresAt = exp_ms`（若有）否则移除 `expiresAt`；
/// - 其余字段原样保留（`id/uid/nickname/profile_raw/domain/variant/...`）。
///
/// 副本只用于发这一次请求，调用方不得把它写回账号库。
pub fn client_account_with_token(account: &Value, at: &str, exp_ms: Option<i64>) -> Value {
    let mut copy = account.clone();
    if let Some(obj) = copy.as_object_mut() {
        for key in STRIPPED_REQUEST_FIELDS {
            obj.remove(key);
        }
        obj.insert("access_token".to_string(), json!(at));
        match exp_ms {
            Some(exp_ms) => {
                obj.insert("expiresAt".to_string(), json!(exp_ms));
            }
            None => {
                obj.remove("expiresAt");
            }
        }
    }
    copy
}

/// 选出第一个可用的明文 AT，并包成请求副本。
///
/// 每个候选信封先解析 `keyId`：命中缓存直接用；未命中才按候选 exe 取密钥（只取一次，
/// 同一 `keyId` 在本轮不重复 spawn）。取到的 key 与信封 keyId 不匹配绝不拿去解密——
/// [`open_field`] 自身也会校验 keyId，双保险。
#[cfg(windows)]
async fn resolve_client_account(account: &Value, live_root: Option<&Value>) -> Option<Value> {
    let preferred = variant_of(account);
    let mut attempted_key_ids: Vec<String> = Vec::new();
    for envelope in envelope_candidates_with(account, live_root) {
        let Some(key_id) = envelope_key_id(&envelope) else {
            continue;
        };
        if attempted_key_ids.contains(&key_id) {
            continue;
        }
        let Some(cached) = at_rest_key_for(&key_id, preferred).await else {
            attempted_key_ids.push(key_id);
            continue;
        };
        if let Some((plain, exp_ms)) = accept_candidate(&envelope, &cached.key, &cached.key_id) {
            return Some(client_account_with_token(account, &plain, exp_ms));
        }
    }
    None
}

/// 单个候选的判定（解密 + JWT exp 过滤）：可接受则返回明文与过期时间（毫秒）。
///
/// JWT 的 `exp` 只是「客户端会话大概还活着」的廉价判据：解出过期的明文仍会被服务端
/// 401，不必拿它去换一次注定失败的请求；解不出 JWT / 没有 `exp` 时真伪交服务端判定。
#[cfg(any(windows, test))]
fn accept_candidate(
    envelope: &Value,
    key: &[u8; 32],
    key_id: &str,
) -> Option<(String, Option<i64>)> {
    let plain = open_field(envelope, key, key_id).ok()?;
    let exp_ms = parse_jwt_exp(&plain).and_then(|secs| secs.checked_mul(1000));
    if let Some(exp_ms) = exp_ms {
        if exp_ms <= now_ms() {
            return None;
        }
    }
    Some((plain, exp_ms))
}

/// 非 Windows 平台没有 WorkBuddy 自带 Electron，取不到 at-rest 密钥。
#[cfg(not(windows))]
async fn resolve_client_account(_account: &Value, _live_root: Option<&Value>) -> Option<Value> {
    None
}

/// 候选信封，按可信度/新鲜度排序：客户端 live 认证文件（同 uid）→ 账号里的客户端快照
/// → 顶层凭据（纯信封账号）。正式路径传入已读好的 `live_root`（`None` 时按需读一次）。
#[cfg(any(windows, test))]
fn envelope_candidates_with(account: &Value, live_root: Option<&Value>) -> Vec<Value> {
    let mut candidates = Vec::new();
    if let Some(live) = live_envelope_from_account(account, live_root) {
        candidates.push(live);
    }
    if let Some(envelope) = account
        .get("desktop_credentials")
        .and_then(|snapshot| snapshot.get("access_token"))
        .filter(|value| is_envelope_value(value))
    {
        candidates.push(envelope.clone());
    }
    if let Some(envelope) = account
        .get("access_token")
        .filter(|value| is_envelope_value(value))
    {
        candidates.push(envelope.clone());
    }
    candidates
}

/// 当前 live 认证文件里属于该账号的信封 AT（uid 不匹配 / 已退出 / 无信封 → `None`）。
/// `live_root` 为 `None` 时按需读一次认证文件。
#[cfg(any(windows, test))]
fn live_envelope_from_account(account: &Value, live_root: Option<&Value>) -> Option<Value> {
    let uid = get_str(account, "uid")?;
    let owned_root;
    let root = match live_root {
        Some(root) => root,
        None => {
            owned_root = live_auth_root_for(account)?;
            &owned_root
        }
    };
    live_envelope_from_root(root, &uid)
}

/// 读本机 live 认证文件根对象（按账号档位选文件，国内版 / 国际版各一份）；
/// 读不到 / 账号无 uid → `None`。
fn live_auth_root_for(account: &Value) -> Option<Value> {
    get_str(account, "uid")?;
    let path = crate::modules::auth_file::auth_file_path(variant_of(account));
    crate::modules::auth_file::read_auth_file_at(&path)
}

/// live 认证文件内容 → 信封 AT；只认 uid 相同的那一份（别把别的账号的会话发出去）。
/// 纯 serde_json 逻辑：所有 cfg 都编译（非 Windows 的 [`live_envelope_marker`] 也要用）。
fn live_envelope_from_root(root: &Value, uid: &str) -> Option<Value> {
    let live_uid = root
        .get("account")
        .and_then(|account| get_str(account, "uid"))
        .or_else(|| get_str(root, "uid"))?;
    if live_uid != uid {
        return None;
    }
    let token = root.get("auth")?.get("accessToken")?;
    is_envelope_value(token).then(|| token.clone())
}

// ---------------------------------------------------------------------------
// at-rest key：取密钥 + 派生 + 缓存
// ---------------------------------------------------------------------------

/// 本机 WorkBuddy 数据层里取 at-rest 密钥的 Node 片段（`ELECTRON_RUN_AS_NODE=1`）。
#[cfg(windows)]
const LOGGER_GET_SCRIPT: &str = "process.stdout.write(process._linkedBinding('electron_browser_workbuddy_storage').loggerGet())";

/// 密钥缓存有效期：at-rest 密钥跟随安装实例，10 分钟足够新鲜，也避免每次请求都起子进程。
#[cfg(any(windows, test))]
const KEY_CACHE_TTL: Duration = Duration::from_secs(600);
/// 取密钥子进程的硬超时。
#[cfg(windows)]
const KEY_FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// 失败后的冷却时间：避免每个请求都重新拉起子进程（与 `device_token` 同口径）。
#[cfg(any(windows, test))]
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);
/// 首次取密钥失败后的重试间隔（照官方辅助脚本冷启动抖动）。
#[cfg(windows)]
const SPAWN_RETRY_DELAY: Duration = Duration::from_millis(150);

/// 派生好的 at-rest 密钥。故意不实现 `Debug`：key 字节绝不进日志/错误串。
#[cfg(any(windows, test))]
#[derive(Clone)]
struct CachedKey {
    key: [u8; 32],
    key_id: String,
    at: Instant,
}

/// 密钥缓存 + 失败退避状态。时刻一律由调用方注入，便于单测不必真等 60s。
///
/// 可同时持有多个 keyId（国内版 / 国际版安装实例或客户端密钥轮换后 keyId 可能不同），
/// 按 keyId 命中；TTL 与失败冷却语义与单 key 版本一致。
#[cfg(any(windows, test))]
#[derive(Default)]
struct KeyCache {
    keys: Vec<CachedKey>,
    failed_at: Option<Instant>,
    /// 负缓存：取到了密钥但 keyId 与目标不匹配的 keyId → 最近一次未命中时刻。
    /// 只在 `FAILURE_BACKOFF` 内对**该 keyId** 短路，不误伤其它 keyId。
    missed_at: Vec<(String, Instant)>,
}

#[cfg(any(windows, test))]
impl KeyCache {
    /// TTL 内未过期且 keyId 匹配的缓存密钥。
    fn fresh_key_for(&self, key_id: &str, now: Instant) -> Option<CachedKey> {
        self.keys
            .iter()
            .find(|cached| {
                cached.key_id == key_id && now.saturating_duration_since(cached.at) < KEY_CACHE_TTL
            })
            .cloned()
    }

    /// 距上次取密钥失败是否仍在冷却期内（期内一律短路，不 spawn、不阻塞）。
    fn in_failure_backoff(&self, now: Instant) -> bool {
        self.failed_at
            .is_some_and(|at| now.saturating_duration_since(at) < FAILURE_BACKOFF)
    }

    /// 该 keyId 是否处于「取到了密钥但 keyId 不匹配」的负缓存期内。
    fn in_miss_backoff(&self, key_id: &str, now: Instant) -> bool {
        self.missed_at.iter().any(|(missed_id, at)| {
            missed_id == key_id && now.saturating_duration_since(*at) < FAILURE_BACKOFF
        })
    }

    /// 单次取密钥的闸门判定（按目标 keyId）：命中新鲜缓存 → `Fresh`；未命中且失败
    /// 冷却期内或该 keyId 处于不匹配负缓存期内 → `Backoff`（不 spawn）；否则才允许
    /// `Fetch`（spawn 候选 exe）。
    fn lookup(&self, key_id: &str, now: Instant) -> KeyLookup {
        if let Some(cached) = self.fresh_key_for(key_id, now) {
            return KeyLookup::Fresh(cached);
        }
        if self.in_failure_backoff(now) || self.in_miss_backoff(key_id, now) {
            return KeyLookup::Backoff;
        }
        KeyLookup::Fetch
    }

    /// 成功：按 keyId 写入/替换缓存、清该 keyId 的 miss，并清除失败标记（多个 keyId 并存）。
    fn store_success(&mut self, key: CachedKey) {
        self.clear_miss(&key.key_id);
        self.keys.retain(|cached| cached.key_id != key.key_id);
        self.keys.push(key);
        self.failed_at = None;
    }

    /// 失败：记录失败时刻，进入冷却期（已取得的其它 keyId 缓存继续可用；过期判定由 TTL 管）。
    fn store_failure(&mut self, now: Instant) {
        self.failed_at = Some(now);
    }

    /// 记录「取到密钥但 keyId 与目标不匹配」：只对目标 keyId 负缓存（同 keyId 重记刷新时刻，
    /// 顺带清掉已过期的其它 miss 条目）。
    fn store_miss(&mut self, key_id: &str, now: Instant) {
        self.missed_at.retain(|(missed_id, at)| {
            missed_id != key_id && now.saturating_duration_since(*at) < FAILURE_BACKOFF
        });
        self.missed_at.push((key_id.to_string(), now));
    }

    /// 清除单个 keyId 的 miss（成功拿到该 keyId 时调用；不动其它 keyId）。
    fn clear_miss(&mut self, key_id: &str) {
        self.missed_at.retain(|(missed_id, _)| missed_id != key_id);
    }
}

/// 取密钥闸门判定结果。
#[cfg(any(windows, test))]
enum KeyLookup {
    /// 命中未过期缓存。
    Fresh(CachedKey),
    /// 失败冷却期内：直接回落，不 spawn、不阻塞。
    Backoff,
    /// 需要（单飞）spawn 取一次。
    Fetch,
}

#[cfg(windows)]
static KEY_CACHE: Mutex<KeyCache> = Mutex::new(KeyCache {
    keys: Vec::new(),
    failed_at: None,
    missed_at: Vec::new(),
});

#[cfg(windows)]
static KEY_FETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 取指定 keyId 的可用密钥：先查缓存；冷却期内（取密钥失败或不匹配负缓存）直接 `None`；
/// 否则单飞 spawn 候选 exe 取。
///
/// 取到的每把密钥都按各自 keyId 写入缓存；有 exe 成功取到密钥但 keyId 全不匹配时，为
/// 目标 keyId 记 `FAILURE_BACKOFF` 负缓存并返回 `None`（同一不匹配 keyId 期内不再 spawn，
/// 其它 keyId 不受影响）；所有候选 exe 都失败才进入全局 `FAILURE_BACKOFF` 冷却期。
#[cfg(windows)]
async fn at_rest_key_for(key_id: &str, preferred: WbVariant) -> Option<CachedKey> {
    match lookup_cached_key(key_id) {
        KeyLookup::Fresh(cached) => return Some(cached),
        KeyLookup::Backoff => return None,
        KeyLookup::Fetch => {}
    }
    let _guard = KEY_FETCH_LOCK.lock().await;
    // 等锁期间别的请求可能已经取好了，或刚失败/记了 miss 进入冷却期。
    match lookup_cached_key(key_id) {
        KeyLookup::Fresh(cached) => return Some(cached),
        KeyLookup::Backoff => return None,
        KeyLookup::Fetch => {}
    }
    match fetch_at_rest_keys(preferred, key_id).await {
        Ok(fetched) => {
            let mut cache = KEY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            apply_fetch_outcome(&mut cache, fetched, key_id, Instant::now())
        }
        Err(error) => {
            KEY_CACHE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .store_failure(Instant::now());
            // 诊断句不含密钥、key 字节或 token。
            eprintln!(
                "[信封凭据] 取 at-rest 密钥失败（{}s 内不再重试），本请求回落原逻辑：{error}",
                FAILURE_BACKOFF.as_secs()
            );
            None
        }
    }
}

/// 把一次取回的密钥集合落到缓存并判定目标 keyId 是否命中（纯函数，时刻注入便于单测）。
///
/// - 取到的每把密钥按各自 keyId 写入缓存（清各自 keyId 的 miss）；
/// - 命中目标 keyId → 返回匹配密钥；
/// - 未命中 → 为目标 keyId 记负缓存（`FAILURE_BACKOFF` 内同一 keyId 不再 spawn），
///   不影响其它 keyId。
#[cfg(any(windows, test))]
fn apply_fetch_outcome(
    cache: &mut KeyCache,
    fetched: Vec<CachedKey>,
    wanted_key_id: &str,
    now: Instant,
) -> Option<CachedKey> {
    let mut matched = pick_matching_key(&fetched, wanted_key_id);
    for mut key in fetched {
        key.at = now;
        cache.store_success(key);
    }
    match matched.as_mut() {
        Some(key) => key.at = now,
        None => cache.store_miss(wanted_key_id, now),
    }
    matched
}

#[cfg(windows)]
fn lookup_cached_key(key_id: &str) -> KeyLookup {
    // 前一个持锁者 panic 时恢复缓存而非让整条链路永久中毒（同 account.rs 口径）。
    KEY_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .lookup(key_id, Instant::now())
}

/// 从一次取回的密钥集合里挑出与目标 keyId 匹配的那把（纯函数；不匹配一律 `None`）。
#[cfg(any(windows, test))]
fn pick_matching_key(keys: &[CachedKey], key_id: &str) -> Option<CachedKey> {
    keys.iter().find(|cached| cached.key_id == key_id).cloned()
}

/// 取 at-rest 密钥的候选 exe 档位顺序：先账号本档位，再回退另一档位。
///
/// 两档客户端共用同一 at-rest 密钥派生；本机未安装国际版客户端时，国内版 exe 的
/// `loggerGet()` 也能取到解国际版信封的 keyId（跨机实测一致）。
#[cfg(any(windows, test))]
fn candidate_variants(preferred: WbVariant) -> [WbVariant; 2] {
    match preferred {
        WbVariant::Cn => [WbVariant::Cn, WbVariant::Ai],
        WbVariant::Ai => [WbVariant::Ai, WbVariant::Cn],
    }
}

/// 把一次成功取回的 secret 派生成密钥并记录，返回「是否命中目标 keyId」。
///
/// 调用方命中即刻停止后续候选 exe 探测：本机常见情况是账号本档位 exe 就取到了目标
/// keyId，不该再为另一档位白拉起一次 Electron（每次 2 个 PowerShell + 4 次 Electron）。
#[cfg(any(windows, test))]
fn record_fetched_secret(
    keys: &mut Vec<CachedKey>,
    secret: &str,
    wanted_key_id: &str,
    now: Instant,
) -> bool {
    let (key, key_id) = derive_at_rest_key(secret);
    let matched = key_id == wanted_key_id;
    keys.push(CachedKey { key, key_id, at: now });
    matched
}

/// 依次用候选档位 exe 取 at-rest 密钥并派生；某候选派生出的 keyId 命中 `wanted_key_id`
/// 立即停止探测后续 exe。至少一把 exe 成功即 `Ok`（可含多把不同 keyId 的密钥），所有候选
/// exe 均不可用/失败才 `Err`。错误文案不含 stdout/stderr/密钥。
#[cfg(windows)]
async fn fetch_at_rest_keys(
    preferred: WbVariant,
    wanted_key_id: &str,
) -> Result<Vec<CachedKey>, String> {
    let mut keys = Vec::new();
    let mut last_error = None;
    for variant in candidate_variants(preferred) {
        let Some(exe) = crate::modules::device_token::workbuddy_node_exe_for(variant) else {
            continue;
        };
        match fetch_key_from_exe(&exe).await {
            Ok(secret) => {
                if record_fetched_secret(&mut keys, &secret, wanted_key_id, Instant::now()) {
                    break;
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    if keys.is_empty() {
        return Err(last_error
            .unwrap_or_else(|| "未找到已安装的 WorkBuddy（无法取 at-rest 密钥）".to_string()));
    }
    Ok(keys)
}

/// 拉起单个 exe 读 at-rest 密钥；失败等 `SPAWN_RETRY_DELAY` 再试一次。
#[cfg(windows)]
async fn fetch_key_from_exe(exe: &Path) -> Result<String, String> {
    let mut last_error = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(SPAWN_RETRY_DELAY).await;
        }
        match logger_get_once(exe).await {
            Ok(secret) => return Ok(secret),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "at-rest 密钥辅助进程未成功".to_string()))
}

/// 单次 `loggerGet()`：阻塞子进程调用放到 `spawn_blocking`，不占 tokio worker；
/// 错误文案绝不带 stdout / stderr 原文、密钥或 key 字节。
#[cfg(windows)]
async fn logger_get_once(exe: &Path) -> Result<String, String> {
    let exe = exe.to_path_buf();
    tokio::task::spawn_blocking(move || logger_get_once_blocking(&exe))
        .await
        .map_err(|error| format!("at-rest 密钥辅助进程任务失败: {error}"))?
}

/// [`logger_get_once`] 的同步实现：`KEY_FETCH_TIMEOUT` 硬超时，到点 kill + wait 回收子进程。
/// stderr 置 null：既保证错误文案不含子进程输出，也避免 stderr 管道写满阻塞子进程。
#[cfg(windows)]
fn logger_get_once_blocking(exe: &Path) -> Result<String, String> {
    use std::io::Read as _;
    use std::os::windows::process::CommandExt as _;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("-e")
        .arg(LOGGER_GET_SCRIPT)
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env("ELECTRON_NO_ATTACH_CONSOLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // CREATE_NO_WINDOW：绝不弹控制台窗口。
    cmd.creation_flags(0x0800_0000);

    let mut child = cmd
        .spawn()
        .map_err(|error| format!("拉起 at-rest 密钥辅助进程失败: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "at-rest 密钥辅助进程缺少 stdout 管道".to_string())?;

    let deadline = Instant::now() + KEY_FETCH_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "at-rest 密钥辅助进程超时（{}s）",
                        KEY_FETCH_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待 at-rest 密钥辅助进程失败: {error}"));
            }
        }
    };
    if !status.success() {
        return Err(format!(
            "at-rest 密钥辅助进程退出码异常（exit={:?}）",
            status.code()
        ));
    }
    let mut output = Vec::new();
    stdout
        .read_to_end(&mut output)
        .map_err(|error| format!("读取 at-rest 密钥输出失败: {error}"))?;
    parse_at_rest_secret(&String::from_utf8_lossy(&output))
}

/// stdout → `atRestSecretKey`。客户端可能把 JSON 再编码一层字符串，所以允许解析两层。
#[cfg(any(windows, test))]
fn parse_at_rest_secret(stdout: &str) -> Result<String, String> {
    let mut value: Value = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("at-rest 密钥输出不是合法 JSON: {error}"))?;
    if let Value::String(inner) = &value {
        value = serde_json::from_str(inner.trim())
            .map_err(|error| format!("at-rest 密钥输出内层不是合法 JSON: {error}"))?;
    }
    value
        .get("atRestSecretKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|secret| !secret.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "at-rest 密钥输出缺少 atRestSecretKey".to_string())
}

/// `key = SHA-256(secret)`；`keyId = hex_lower(SHA-256(key))[..16]`。
#[cfg(any(windows, test))]
fn derive_at_rest_key(secret: &str) -> ([u8; 32], String) {
    let digest = Sha256::digest(secret.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    let key_id = hex_lower(Sha256::digest(key).as_slice());
    (key, key_id[..KEY_ID_LEN].to_string())
}

#[cfg(any(windows, test))]
fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // 写 String 不会失败。
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// 字段信封：AAD 构造与 AES-256-GCM 解密
// ---------------------------------------------------------------------------

/// 字段级 AAD（32 位大端长度前缀，`framing="field"`）：
///
/// ```text
/// "WB-AAD\0" (7B) | 0x01 | u32(5) "WBEV1" | u32(6) "sym-v1" | u32(suite)
/// | u32(len(keyId)) keyId | 0x02 | 0x00 | 0x00
/// ```
///
/// 逐字节与官方客户端一致，改任何一个字段都会解不开——本机实测 keyId
/// `9127dea1b44020a7` 的 live 信封可解。
#[cfg(any(windows, test))]
fn field_aad(suite: u32, key_id: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_MAGIC.len() + 1 + 13 + 13 + 4 + 4 + KEY_ID_LEN + 3);
    aad.extend_from_slice(AAD_MAGIC);
    aad.push(AAD_VERSION);
    push_length_prefixed(&mut aad, AAD_ENVELOPE_SCHEME);
    push_length_prefixed(&mut aad, AAD_ALGORITHM);
    aad.extend_from_slice(&suite.to_be_bytes());
    push_length_prefixed(&mut aad, key_id.as_bytes());
    aad.extend_from_slice(&[AAD_FRAMING_FIELD, 0x00, 0x00]);
    aad
}

#[cfg(any(windows, test))]
fn push_length_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// 解开一个字段信封，返回明文。
///
/// 校验顺序刻意把「便宜且能定位问题」的检查放前面：外层形态 → base64/JSON → suite →
/// `keyId` 与本地 key 比对 → nonce/tag/ciphertext 长度 → AES-256-GCM 解密（带 AAD）。
/// 错误文案只描述失败位置，**不含**任何密钥或明文片段。
#[cfg(any(windows, test))]
fn open_field(envelope: &Value, key: &[u8; 32], key_id: &str) -> Result<String, String> {
    let inner = envelope_inner(envelope)?;

    let suite = inner
        .get("suite")
        .and_then(Value::as_u64)
        .and_then(|suite| u32::try_from(suite).ok())
        .ok_or_else(|| "信封缺少 suite".to_string())?;
    if suite != SUITE_AES_256_GCM {
        return Err(format!("不支持的信封 suite（{suite}）"));
    }
    let envelope_key_id = inner
        .get("keyId")
        .and_then(Value::as_str)
        .filter(|value| is_hex_key_id(value))
        .ok_or_else(|| "信封 keyId 形态异常".to_string())?;
    // 先比 keyId：密钥轮换后本地 key 与信封不配套，没必要继续解。
    if envelope_key_id != key_id {
        return Err("信封 keyId 与本地 at-rest key 不匹配".to_string());
    }

    let nonce = decode_fixed(&inner, "nonce", NONCE_LEN)?;
    let tag = decode_fixed(&inner, "authTag", TAG_LEN)?;
    let ciphertext = inner
        .get("ciphertext")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "信封缺少 ciphertext".to_string())?;
    let mut buffer = STANDARD
        .decode(ciphertext)
        .map_err(|_| "信封 ciphertext 不是合法 base64".to_string())?;
    if buffer.is_empty() {
        return Err("信封 ciphertext 为空".to_string());
    }

    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| "AES-256-GCM 初始化失败（key 长度异常）".to_string())?;
    let aad = field_aad(suite, envelope_key_id);
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&nonce),
            &aad,
            &mut buffer,
            Tag::from_slice(&tag),
        )
        .map_err(|_| "信封解密失败（key、AAD 或认证标签不匹配）".to_string())?;
    let plain = String::from_utf8(buffer).map_err(|_| "信封明文不是合法 UTF-8".to_string())?;
    if plain.trim().is_empty() {
        return Err("信封明文为空".to_string());
    }
    Ok(plain)
}

/// 解析信封内层 JSON（外层形态 → base64 → JSON）。错误文案不含任何密文/明文内容。
#[cfg(any(windows, test))]
fn envelope_inner(envelope: &Value) -> Result<Value, String> {
    let outer = envelope.as_object().ok_or("信封不是 JSON 对象")?;
    if outer.get(ENCRYPTED_FIELD).and_then(Value::as_i64) != Some(1) {
        return Err(format!("信封缺少 {ENCRYPTED_FIELD}=1"));
    }
    let payload = outer
        .get(ENVELOPE_PAYLOAD_FIELD)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("信封缺少 {ENVELOPE_PAYLOAD_FIELD} 字段"))?;
    let inner_bytes = STANDARD
        .decode(payload)
        .map_err(|_| "信封 envelope 不是合法 base64".to_string())?;
    serde_json::from_slice(&inner_bytes).map_err(|_| "信封内层不是合法 JSON".to_string())
}

/// 从信封内层取合法形态的 `keyId`（16 位小写十六进制）；形态异常/缺字段 → `None`。
///
/// 取密钥阶段用它决定要哪把 at-rest key；绝不用 keyId 不匹配的 key 去解信封。
#[cfg(any(windows, test))]
fn envelope_key_id(envelope: &Value) -> Option<String> {
    let inner = envelope_inner(envelope).ok()?;
    inner
        .get("keyId")
        .and_then(Value::as_str)
        .filter(|value| is_hex_key_id(value))
        .map(str::to_string)
}

#[cfg(any(windows, test))]
fn decode_fixed(inner: &Value, field: &str, expect_len: usize) -> Result<Vec<u8>, String> {
    let text = inner
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("信封缺少 {field}"))?;
    let bytes = STANDARD
        .decode(text)
        .map_err(|_| format!("信封 {field} 不是合法 base64"))?;
    if bytes.len() != expect_len {
        return Err(format!("信封 {field} 长度应为 {expect_len} 字节"));
    }
    Ok(bytes)
}

#[cfg(any(windows, test))]
fn is_hex_key_id(value: &str) -> bool {
    value.len() == KEY_ID_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// ---------------------------------------------------------------------------
// JWT exp
// ---------------------------------------------------------------------------

/// 从 JWT 读 `exp`（秒）。不是 JWT / 无 `exp` / 解析不出 → `None`（真伪交服务端判定）。
#[cfg(any(windows, test))]
fn parse_jwt_exp(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let exp = claims.get("exp")?;
    exp.as_i64()
        .or_else(|| exp.as_f64().map(|value| value as i64))
}

#[cfg(any(windows, test))]
fn now_ms() -> i64 {
    crate::modules::config::now_ms()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试用固定假 secret（不是真密钥）。keyId 由 SHA-256 两层派生独立算出。
    const TEST_SECRET: &str = "wb-switch-at-rest-test-secret";
    const TEST_KEY_ID: &str = "2f573e143bc32d08";

    fn test_key() -> [u8; 32] {
        derive_at_rest_key(TEST_SECRET).0
    }

    /// 用同一套算法把明文封成信封（测试专用；生产代码只有解没有封）。
    fn seal_field(plain: &str, key: &[u8; 32], key_id: &str, suite: u32) -> Value {
        let cipher = Aes256Gcm::new_from_slice(key).expect("AES-256-GCM 初始化");
        let nonce = [7u8; NONCE_LEN];
        let aad = field_aad(suite, key_id);
        let mut buffer = plain.as_bytes().to_vec();
        let tag = cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut buffer)
            .expect("测试信封加密");
        let inner = json!({
            "suite": suite,
            "keyId": key_id,
            "nonce": STANDARD.encode(nonce),
            "authTag": STANDARD.encode(tag.as_slice()),
            "ciphertext": STANDARD.encode(&buffer),
        });
        json!({
            "$wbEncrypted": 1,
            "envelope": STANDARD.encode(inner.to_string().as_bytes()),
        })
    }

    /// AAD 逐字节对照：手工拼期望字节，防止任何「看起来等价」的重构改坏绑定。
    #[test]
    fn aad_layout_matches_expected_bytes() {
        let key_id = "9127dea1b44020a7";
        let expected: Vec<u8> = [
            b"WB-AAD\0".as_slice(),
            &[0x01],
            &5u32.to_be_bytes(),
            b"WBEV1".as_slice(),
            &6u32.to_be_bytes(),
            b"sym-v1".as_slice(),
            &1u32.to_be_bytes(),
            &16u32.to_be_bytes(),
            key_id.as_bytes(),
            &[0x02, 0x00, 0x00],
        ]
        .concat();
        let actual = field_aad(1, key_id);

        assert_eq!(actual, expected, "AAD 必须与官方客户端逐字节一致");
        assert_eq!(
            actual.len(),
            54,
            "实测 live 信封 AAD 长度为 54 字节：{}",
            actual.len()
        );
        assert!(actual.starts_with(b"WB-AAD\0"));
        // suite 与 keyId 必须真的参与绑定，否则 AAD 等于没绑。
        assert_ne!(field_aad(2, key_id), actual);
        assert_ne!(field_aad(1, "0123456789abcdef"), actual);
        assert_eq!(
            &actual[actual.len() - 19..actual.len() - 3],
            key_id.as_bytes(),
            "keyId 必须原样跟在长度前缀之后"
        );
    }

    #[test]
    fn open_field_round_trip() {
        let key = test_key();
        let plain = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3MDAwMDAwMDB9.sig";
        let envelope = seal_field(plain, &key, TEST_KEY_ID, 1);

        let opened = open_field(&envelope, &key, TEST_KEY_ID).expect("自封信封必须可解");
        assert_eq!(opened, plain);
        // 明文里的空白/非 ASCII 也按字节原样还原。
        let unicode = seal_field(" hello-世界 ", &key, TEST_KEY_ID, 1);
        assert_eq!(
            open_field(&unicode, &key, TEST_KEY_ID).unwrap(),
            " hello-世界 "
        );
    }

    #[test]
    fn open_field_rejects_wrong_key_id_and_tampered_tag_and_bad_suite() {
        let key = test_key();
        let envelope = seal_field("eyJhbGciOiJSUzI1NiJ9.payload.sig", &key, TEST_KEY_ID, 1);

        // 1) keyId 不匹配（密钥轮换后本地 key 与信封不配套）
        let error = open_field(&envelope, &key, "0123456789abcdef").unwrap_err();
        assert!(error.contains("keyId"), "{error}");

        // 2) 认证标签被篡改：GCM 完整性校验必须失败
        let mut tampered = envelope.clone();
        let mut inner: Value = serde_json::from_slice(
            &STANDARD
                .decode(envelope["envelope"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        let mut tag = STANDARD.decode(inner["authTag"].as_str().unwrap()).unwrap();
        tag[0] ^= 0xFF;
        inner["authTag"] = json!(STANDARD.encode(tag));
        tampered["envelope"] = json!(STANDARD.encode(inner.to_string().as_bytes()));
        let error = open_field(&tampered, &key, TEST_KEY_ID).unwrap_err();
        assert!(error.contains("解密失败"), "{error}");

        // 3) suite 不认识
        let bad_suite = seal_field("payload", &key, TEST_KEY_ID, 2);
        let error = open_field(&bad_suite, &key, TEST_KEY_ID).unwrap_err();
        assert!(error.contains("suite"), "{error}");

        // 4) AAD 绑定：换 suite 号重封后按 suite=1 解，密文本身对不上
        let mut suite_swapped = bad_suite.clone();
        let mut inner: Value = serde_json::from_slice(
            &STANDARD
                .decode(bad_suite["envelope"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        inner["suite"] = json!(1);
        suite_swapped["envelope"] = json!(STANDARD.encode(inner.to_string().as_bytes()));
        assert!(
            open_field(&suite_swapped, &key, TEST_KEY_ID).is_err(),
            "suite 参与 AAD，改回 1 也必须解不开"
        );

        // 5) 外层形态异常：非对象 / $wbEncrypted 非 1 / 缺 envelope 字段
        assert!(open_field(&json!("not-an-object"), &key, TEST_KEY_ID).is_err());
        assert!(open_field(
            &json!({"$wbEncrypted": 2, "envelope": "e"}),
            &key,
            TEST_KEY_ID
        )
        .is_err());
        assert!(open_field(&json!({"$wbEncrypted": 1}), &key, TEST_KEY_ID).is_err());
        assert!(open_field(
            &json!({"$wbEncrypted": 1, "envelope": ""}),
            &key,
            TEST_KEY_ID
        )
        .is_err());

        // 6) 另一把 key 解不开同一信封
        let other = derive_at_rest_key("another-fake-secret").0;
        assert!(open_field(&envelope, &other, TEST_KEY_ID).is_err());
    }

    #[test]
    fn open_field_rejects_malformed_nonce_tag_and_ciphertext() {
        let key = test_key();
        let envelope = seal_field("payload", &key, TEST_KEY_ID, 1);
        let inner: Value = serde_json::from_slice(
            &STANDARD
                .decode(envelope["envelope"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();

        for (field, value) in [
            ("nonce", json!(STANDARD.encode([0u8; 8]))),
            ("authTag", json!(STANDARD.encode([0u8; 8]))),
            ("ciphertext", json!("")),
            ("ciphertext", json!("!!!not-base64!!!")),
            ("nonce", Value::Null),
        ] {
            let mut broken = inner.clone();
            broken[field] = value;
            let sealed = json!({
                "$wbEncrypted": 1,
                "envelope": STANDARD.encode(broken.to_string().as_bytes()),
            });
            assert!(
                open_field(&sealed, &key, TEST_KEY_ID).is_err(),
                "{field} 异常时必须报错而不是 panic"
            );
        }
    }

    #[test]
    fn derive_key_id_from_secret() {
        let (key, key_id) = derive_at_rest_key(TEST_SECRET);
        assert_eq!(key_id, TEST_KEY_ID);
        assert_eq!(key_id.len(), 16);
        assert!(is_hex_key_id(&key_id), "{key_id}");
        // key 文件字节由 SHA-256(secret) 固定（本机 live 实测同一派生）。
        assert_eq!(
            hex_lower(&key),
            "bc03935f2c7e981894c6397f751e0e76398d22e5c1755708626c7604f749a343"
        );
        assert_ne!(derive_at_rest_key("another-fake-secret").1, key_id);
        assert!(is_hex_key_id("0123456789abcdef"));
        assert!(!is_hex_key_id("0123456789ABCDEF"));
        assert!(!is_hex_key_id("0123456789abcde"));
        assert!(!is_hex_key_id("0123456789abcdeg"));
    }

    #[test]
    fn parse_at_rest_secret_reads_plain_and_double_encoded_stdout() {
        let payload = json!({
            "version": 1,
            "atRestSecretKey": "  fake-secret-value  ",
            "atRestDeveloperPublicKey": "fake-public",
        });
        assert_eq!(
            parse_at_rest_secret(&payload.to_string()).unwrap(),
            "fake-secret-value"
        );
        // 客户端可能把 JSON 再编码一层字符串。
        let double_encoded = json!(payload.to_string()).to_string();
        assert_eq!(
            parse_at_rest_secret(&double_encoded).unwrap(),
            "fake-secret-value"
        );

        assert!(parse_at_rest_secret("not json").is_err());
        assert!(parse_at_rest_secret("").is_err());
        assert!(parse_at_rest_secret("{}").is_err());
        assert!(parse_at_rest_secret(r#"{"atRestSecretKey":"   "}"#).is_err());
        // 错误文案不得回显 stdout 里的任何内容（可能是密钥）。
        let error =
            parse_at_rest_secret(r#"{"secret":"fake-secret-value","version":1}"#).unwrap_err();
        assert!(!error.contains("fake-secret-value"), "{error}");
    }

    /// 请求副本的形态是本次改动与上游（credits / checkin）之间的契约。
    #[test]
    fn client_account_with_token_strips_envelope_and_refresh_fields() {
        let envelope_at = json!({"$wbEncrypted": 1, "envelope": "ENV-AT"});
        let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "ENV-RT"});
        let account = json!({
            "id": "a-1",
            "uid": "uid-1",
            "nickname": "双凭据账号",
            "profile_raw": {"nickname": "双凭据账号", "uid": "uid-1"},
            "domain": "www.codebuddy.cn",
            "variant": "cn",
            "access_token": "TOOL-PLAIN-AT",
            "refresh_token": "TOOL-PLAIN-RT",
            "expiresAt": 1_700_000_000_000_i64,
            "refreshExpiresAt": 1_700_086_400_000_i64,
            "dual_credentials": true,
            "needs_relogin": true,
            "needs_relogin_reason": "refresh_failed",
            "session_revoked": true,
            "refresh_failed_at": 1_700_000_000_000_i64,
            "refresh_failed_reason": "invalid_grant",
            "desktop_credentials": {
                "access_token": envelope_at,
                "refresh_token": envelope_rt,
                "expiresAt": 1_700_000_000_000_i64,
            },
        });

        let exp_ms = 1_800_000_000_000_i64;
        let copy = client_account_with_token(&account, "CLIENT-AT", Some(exp_ms));

        assert_eq!(copy["access_token"], "CLIENT-AT");
        assert_eq!(copy["expiresAt"], exp_ms);
        for removed in STRIPPED_REQUEST_FIELDS {
            assert!(
                copy.get(removed).is_none(),
                "{removed} 必须从请求副本里移除"
            );
        }
        // 副本必须看起来就是「明文单凭据账号」：上游两个拦截点都不再命中。
        assert!(
            crate::modules::account::envelope_token_error(&copy).is_none(),
            "副本不得再被判成信封/托管态"
        );
        assert!(!crate::modules::account::is_envelope(&copy, "access_token"));
        assert!(!crate::modules::account::is_envelope(
            &copy,
            "refresh_token"
        ));
        assert!(!crate::modules::account::has_dual_credentials(&copy));
        assert!(!crate::modules::account::desktop_snapshot_is_newer(&copy));
        assert!(
            copy.get("refresh_token").is_none(),
            "refresh_token 不得留在副本里"
        );

        // 非凭据字段原样保留：日志 / 路由 / 展示都靠它们。
        assert_eq!(copy["id"], "a-1");
        assert_eq!(copy["uid"], "uid-1");
        assert_eq!(copy["nickname"], "双凭据账号");
        assert_eq!(copy["profile_raw"]["uid"], "uid-1");
        assert_eq!(copy["domain"], "www.codebuddy.cn");
        assert_eq!(copy["variant"], "cn");
        assert_eq!(
            variant_of(&copy),
            WbVariant::Cn,
            "档位必须随副本保留，签到按档位分派"
        );
        // 副本是纯函数结果，原账号一个字节都不能被改动。
        assert_eq!(account["access_token"], "TOOL-PLAIN-AT");
        assert_eq!(account["refresh_token"], "TOOL-PLAIN-RT");
        assert_eq!(account["dual_credentials"], true);
        assert!(account.get("desktop_credentials").is_some());

        // 没有 exp 时 expiresAt 必须被移除，避免旧明文过期时间误导上游。
        let no_exp = client_account_with_token(&account, "CLIENT-AT", None);
        assert!(no_exp.get("expiresAt").is_none());
        assert_eq!(no_exp["access_token"], "CLIENT-AT");
    }

    #[test]
    fn account_has_client_envelope_classifies_accounts() {
        let envelope = json!({"$wbEncrypted": 1, "envelope": "ENV"});

        // 双凭据 + 客户端快照信封
        let dual = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "dual_credentials": true,
            "desktop_credentials": {"access_token": envelope.clone()},
        });
        assert!(account_has_client_envelope(&dual));

        // 单持有者但快照信封（明文代次落后场景）
        let single_with_snapshot = json!({
            "uid": "u-2",
            "access_token": "PLAIN-AT",
            "desktop_credentials": {"access_token": envelope.clone()},
        });
        assert!(account_has_client_envelope(&single_with_snapshot));

        // 纯信封账号：顶层 access_token 即信封
        let pure_envelope = json!({"uid": "u-3", "access_token": envelope.clone()});
        assert!(account_has_client_envelope(&pure_envelope));

        // 单凭据明文（无快照）：没有客户端信封
        let plain = json!({"uid": "u-4", "access_token": "PLAIN-AT", "refresh_token": "PLAIN-RT"});
        assert!(!account_has_client_envelope(&plain));

        // 快照是明文 / 空快照 / 历史账号：都不算客户端信封
        for account in [
            json!({"uid": "u-5", "access_token": "PLAIN-AT",
                "desktop_credentials": {"access_token": "CLIENT-PLAIN-AT"}}),
            json!({"uid": "u-6", "access_token": "PLAIN-AT", "desktop_credentials": {}}),
            json!({"uid": "u-7"}),
            json!({}),
        ] {
            assert!(
                !account_has_client_envelope(&account),
                "不应误报客户端信封: {account}"
            );
        }
    }

    #[test]
    fn parse_jwt_exp_reads_exp_and_tolerates_non_jwt() {
        // 由 base64url(no-pad) 独立构造：payload = {"sub":"u-1","exp":1700000000}
        let jwt = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.\
                   eyJzdWIiOiJ1LTEiLCJleHAiOjE3MDAwMDAwMDB9.signature";
        assert_eq!(parse_jwt_exp(jwt), Some(1_700_000_000));

        // 带 padding 的 base64url 同样接受。
        assert_eq!(
            parse_jwt_exp("eyJhbGciOiJub25lIn0.eyJleHAiOjE3MDAwMDAwMDB9.sig"),
            Some(1_700_000_000)
        );

        // 没有 exp / 不是 JWT / payload 不是 JSON：一律 None（视为可接受候选）。
        let no_exp = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1LTEifQ.sig";
        assert_eq!(parse_jwt_exp(no_exp), None);
        for not_jwt in ["", "plain-token", "only-one-part", "a.!!!.c", "a.b.c"] {
            assert_eq!(parse_jwt_exp(not_jwt), None, "{not_jwt}");
        }
    }

    /// 候选顺序：live 认证文件（同 uid）→ 客户端快照 → 顶层凭据。
    #[test]
    fn envelope_candidates_prefer_live_then_snapshot_then_top_level() {
        let envelope = |tag: &str| json!({"$wbEncrypted": 1, "envelope": tag});
        let account = json!({
            "uid": "u-1",
            "access_token": envelope("TOP-AT"),
            "desktop_credentials": {"access_token": envelope("SNAPSHOT-AT")},
        });

        // live 根：不同 uid → 不采用（绝不把别的账号的会话发出去）
        let other_uid_root = json!({
            "account": {"uid": "u-other"},
            "auth": {"accessToken": envelope("LIVE-AT")},
        });
        assert!(live_envelope_from_root(&other_uid_root, "u-1").is_none());

        // live 根：同 uid → 采用
        let live_root = json!({
            "account": {"uid": "u-1"},
            "auth": {"accessToken": envelope("LIVE-AT")},
        });
        assert_eq!(
            live_envelope_from_root(&live_root, "u-1"),
            Some(envelope("LIVE-AT"))
        );
        // 顶层 uid 兜底
        let root_uid_only = json!({
            "uid": "u-1",
            "auth": {"accessToken": envelope("LIVE-AT")},
        });
        assert_eq!(
            live_envelope_from_root(&root_uid_only, "u-1"),
            Some(envelope("LIVE-AT"))
        );
        // live 明文 AT 不是信封 → 不采用；缺 auth/缺 accessToken → 不采用
        for root in [
            json!({"account": {"uid": "u-1"}, "auth": {"accessToken": "PLAIN-AT"}}),
            json!({"account": {"uid": "u-1"}, "auth": {}}),
            json!({"account": {"uid": "u-1"}}),
            json!({"auth": {"accessToken": envelope("LIVE-AT")}}),
            json!({}),
        ] {
            assert!(live_envelope_from_root(&root, "u-1").is_none());
        }

        // 候选集合本身：live → 快照 → 顶层（这里不注入 live_root，仅断言相对顺序）
        let candidates = envelope_candidates_with(&account, None);
        let snapshot_index = candidates
            .iter()
            .position(|value| value == &envelope("SNAPSHOT-AT"))
            .expect("客户端快照信封必须在候选里");
        let top_index = candidates
            .iter()
            .position(|value| value == &envelope("TOP-AT"))
            .expect("顶层信封必须在候选里");
        assert!(snapshot_index < top_index, "快照信封必须优先于顶层凭据");
        assert_eq!(
            candidates.len(),
            snapshot_index + 2,
            "候选不得重复或夹带非信封值: {candidates:?}"
        );
        // 没有 uid 的账号取不到 live 候选，也不会 panic。
        assert_eq!(
            envelope_candidates_with(&json!({"access_token": envelope("TOP-AT")}), None),
            vec![envelope("TOP-AT")]
        );
    }

    /// 解密成功但 JWT 已过期的候选必须被跳过（过期明文只会换回 401）。
    #[test]
    fn expired_client_token_is_not_used() {
        let key = test_key();
        // exp = 1（秒）→ 1970 年，必定过期
        let expired = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjF9.sig";
        let envelope = seal_field(expired, &key, TEST_KEY_ID, 1);
        assert!(
            parse_jwt_exp(expired).is_some_and(|secs| secs * 1000 <= now_ms()),
            "夹具必须真的是过期 JWT"
        );
        assert!(
            accept_candidate(&envelope, &key, TEST_KEY_ID).is_none(),
            "过期候选不得被接受"
        );

        // 未过期的同一形态必须被接受（对照组），并带出 exp 毫秒。
        let fresh = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjQxMDI0NDQ4MDB9.sig";
        let fresh_envelope = seal_field(fresh, &key, TEST_KEY_ID, 1);
        assert_eq!(
            accept_candidate(&fresh_envelope, &key, TEST_KEY_ID),
            Some((fresh.to_string(), Some(4_102_444_800_000_i64)))
        );
        // 无 exp 的明文同样接受，但 exp 为 None（副本会移除 expiresAt）。
        let no_exp = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1LTEifQ.sig";
        let no_exp_envelope = seal_field(no_exp, &key, TEST_KEY_ID, 1);
        assert_eq!(
            accept_candidate(&no_exp_envelope, &key, TEST_KEY_ID),
            Some((no_exp.to_string(), None))
        );
        // 解不开的候选直接不接受。
        assert!(accept_candidate(&envelope, &key, "0123456789abcdef").is_none());
    }

    /// 没有客户端信封的账号：立刻 `None`，绝不 spawn 子进程（明文账号零开销）。
    #[tokio::test]
    async fn client_backed_account_returns_none_without_client_envelope() {
        let plain = json!({"uid": "u-1", "access_token": "PLAIN-AT", "refresh_token": "PLAIN-RT"});
        assert!(client_backed_account(&plain).await.is_none());
        assert!(client_backed_account(&json!({"uid": "u-2"}))
            .await
            .is_none());
    }

    struct EnvGuard(&'static str);

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    /// 排障开关：置任意值即完全关闭信封解密（不 spawn、不改行为）。
    #[tokio::test]
    async fn client_backed_account_respects_disable_switch() {
        let _serial = AT_REST_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("WB_SWITCH_DISABLE_AT_REST", "1");
        let _guard = EnvGuard("WB_SWITCH_DISABLE_AT_REST");
        assert!(disabled_by_env());
        let envelope_account = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
        });
        assert!(
            client_backed_account(&envelope_account).await.is_none(),
            "禁用开关存在时必须直接返回 None，不拉起子进程"
        );
    }

    /// 国际版账号同样支持信封解密：种入测试 key 后，AI 纯信封账号与 AI 快照信封账号
    /// 都应解出明文请求副本（含档位保留、信封字段剥离）。
    #[cfg(windows)]
    #[tokio::test]
    async fn client_backed_account_resolves_ai_variant_envelope() {
        let _serial = AT_REST_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let envelope = seed_test_key_and_envelope("AI-ENVELOPE-AT");

        // 纯信封国际版账号（无 uid：不读本机 live 文件）。
        let pure = json!({
            "id": "ai-pure",
            "variant": "ai",
            "access_token": envelope.clone(),
        });
        let resolved = client_backed_account(&pure)
            .await
            .expect("AI 纯信封账号应能用缓存的测试 key 解出明文副本");
        assert_eq!(resolved["access_token"], "AI-ENVELOPE-AT");
        assert_eq!(variant_of(&resolved), WbVariant::Ai, "档位必须随副本保留");
        assert!(!crate::modules::account::is_envelope(
            &resolved,
            "access_token"
        ));
        assert!(
            crate::modules::account::envelope_token_error(&resolved).is_none(),
            "解密后的请求副本不得再被信封 / 托管拦截"
        );

        // 快照信封比明文族更新（旧明文 + 新快照信封）。
        let snapshot_newer = json!({
            "id": "ai-snapshot",
            "variant": "ai",
            "access_token": "PLAIN-OLD-AT",
            "refresh_token": "PLAIN-RT",
            "refreshedAt": OLDER_TS,
            "desktop_credentials": {
                "access_token": envelope,
                "refreshedAt": NEWER_TS,
            },
        });
        let resolved = client_backed_account(&snapshot_newer)
            .await
            .expect("AI 快照信封更新时也应解出明文副本");
        assert_eq!(resolved["access_token"], "AI-ENVELOPE-AT");
        assert!(resolved.get("desktop_credentials").is_none());
        assert!(resolved.get("refresh_token").is_none());
        assert_eq!(resolved["variant"], "ai");
    }

    /// 形态异常的信封（非合法 base64 / 缺 keyId）：任何档位都直接 `None`，不 spawn。
    #[tokio::test]
    async fn client_backed_account_rejects_malformed_ai_envelope() {
        let ai = json!({
            "uid": "u-malformed",
            "variant": "ai",
            "access_token": {"$wbEncrypted": 1, "envelope": "ENV-AT"},
        });
        assert!(client_backed_account(&ai).await.is_none());
    }

    fn envelope(tag: &str) -> Value {
        json!({"$wbEncrypted": 1, "envelope": tag})
    }

    fn live_root(uid: &str, token: Value, last_refresh: Value) -> Value {
        json!({
            "account": {"uid": uid},
            "auth": {"accessToken": token, "lastRefreshTime": last_refresh},
        })
    }

    const OLDER_TS: i64 = 1_700_000_000_000;
    const API_TS: i64 = 1_800_000_000_000;
    const NEWER_TS: i64 = 1_900_000_000_000;

    /// 纯信封账号（顶层 access_token 即信封）：没有明文族可回落，门控必须无条件放行。
    #[test]
    fn prefer_client_envelope_accepts_pure_envelope_account_unconditionally() {
        let account = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": envelope("TOP-AT"),
            // 明文族标记再新也不改变结论：纯信封账号本就没有可用的明文 AT。
            "refreshedAt": NEWER_TS,
        });
        assert!(
            prefer_client_envelope_with(&account, None),
            "纯信封账号不需要 live 根即应放行"
        );
        let other_uid = live_root("u-other", envelope("LIVE-AT"), json!(NEWER_TS));
        assert!(prefer_client_envelope_with(&account, Some(&other_uid)));
    }

    /// 非 dual（单持有者）：api 明文代次更新于快照 → 不得钉到旧快照信封上。
    #[test]
    fn prefer_client_envelope_compares_api_and_snapshot_markers_without_dual() {
        let account = |snapshot_ts: i64, api_ts: i64| {
            json!({
                "uid": "u-1",
                "access_token": "PLAIN-AT",
                "refreshedAt": api_ts,
                "desktop_credentials": {
                    "access_token": envelope("SNAP-AT"),
                    "refreshedAt": snapshot_ts,
                },
            })
        };
        assert!(
            !prefer_client_envelope_with(&account(OLDER_TS, API_TS), None),
            "api marker 更新 → 回落明文，不得钉到旧快照信封"
        );
        assert!(
            prefer_client_envelope_with(&account(NEWER_TS, API_TS), None),
            "快照 marker 更新 → 客户端信封作权威"
        );
        assert!(
            !prefer_client_envelope_with(&account(API_TS, API_TS), None),
            "两族代次相等 → 明文族优先"
        );
    }

    /// dual：工具明文刷新后 api marker 快于快照 marker 的真实可达状态 → false（关键回归）。
    #[test]
    fn prefer_client_envelope_compares_markers_for_dual_credentials() {
        let account = |snapshot_ts: i64, api_ts: i64| {
            json!({
                "uid": "u-1",
                "access_token": "PLAIN-AT",
                "dual_credentials": true,
                "auth_raw": {"auth": {"lastRefreshTime": api_ts}},
                "desktop_credentials": {
                    "access_token": envelope("SNAP-AT"),
                    "refreshedAt": snapshot_ts,
                },
            })
        };
        assert!(
            !prefer_client_envelope_with(&account(OLDER_TS, API_TS), None),
            "dual：工具刷新后 api marker 更快 → 必须回落明文"
        );
        assert!(
            prefer_client_envelope_with(&account(NEWER_TS, API_TS), None),
            "dual：客户端快照更快 → 客户端信封作权威"
        );
        assert!(
            !prefer_client_envelope_with(&account(API_TS, API_TS), None),
            "dual：代次相等 → 明文族优先"
        );
    }

    /// live 认证文件里的信封 `lastRefreshTime` 参与客户端代次；只认同 uid 的信封 AT。
    #[test]
    fn prefer_client_envelope_counts_only_same_uid_live_envelope_marker() {
        // 快照无有效 marker：客户端代次只看 live。
        let account = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {"access_token": envelope("SNAP-AT")},
        });
        let newer_live = live_root("u-1", envelope("LIVE-AT"), json!(NEWER_TS));
        assert!(
            prefer_client_envelope_with(&account, Some(&newer_live)),
            "同 uid live 信封更新 → 客户端信封作权威"
        );
        let older_live = live_root("u-1", envelope("LIVE-AT"), json!(OLDER_TS));
        assert!(
            !prefer_client_envelope_with(&account, Some(&older_live)),
            "live 信封更旧 → 明文族优先"
        );
        let other_uid = live_root("u-other", envelope("LIVE-AT"), json!(NEWER_TS));
        assert!(
            !prefer_client_envelope_with(&account, Some(&other_uid)),
            "别的 uid 的 live 会话不得计入"
        );
        let plain_live = live_root("u-1", json!("PLAIN-AT"), json!(NEWER_TS));
        assert!(
            !prefer_client_envelope_with(&account, Some(&plain_live)),
            "live AT 不是信封时不计入"
        );
        // 秒级时间戳走 norm_ts 同口径：2_000_000_000s → 2_000_000_000_000ms > API_TS。
        let seconds_live = live_root("u-1", envelope("LIVE-AT"), json!(2_000_000_000_i64));
        assert!(
            prefer_client_envelope_with(&account, Some(&seconds_live)),
            "秒级 lastRefreshTime 也按同一口径比较"
        );

        // 客户端代次取 max(快照 marker, live marker)。
        let with_snapshot_marker = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": OLDER_TS,
            },
        });
        assert!(
            !prefer_client_envelope_with(&with_snapshot_marker, Some(&older_live)),
            "max(旧快照, 旧 live) 仍慢于 api → 明文族"
        );
        assert!(
            prefer_client_envelope_with(&with_snapshot_marker, Some(&newer_live)),
            "max(快照, live) 取到更新者 → 客户端信封"
        );
    }

    /// marker 缺失边界：api 缺失 → true；客户端侧完全无有效 marker → false；
    /// `auth_raw.auth.lastRefreshTime` 同样算 api marker。
    #[test]
    fn prefer_client_envelope_marker_edge_cases() {
        let no_api_marker = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": OLDER_TS,
            },
        });
        assert!(
            prefer_client_envelope_with(&no_api_marker, None),
            "api marker 缺失 → 沿既有行为放行客户端信封"
        );

        let no_markers = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "desktop_credentials": {"access_token": envelope("SNAP-AT")},
        });
        assert!(
            prefer_client_envelope_with(&no_markers, None),
            "两侧都无 marker → 仍放行客户端信封"
        );

        let client_no_marker = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {"access_token": envelope("SNAP-AT")},
        });
        let live_without_ts = json!({
            "account": {"uid": "u-1"},
            "auth": {"accessToken": envelope("LIVE-AT")},
        });
        assert!(
            !prefer_client_envelope_with(&client_no_marker, None),
            "api marker 有、客户端侧无有效 marker → 明文族接管"
        );
        assert!(
            !prefer_client_envelope_with(&client_no_marker, Some(&live_without_ts)),
            "live 信封无 lastRefreshTime 不算有效客户端 marker"
        );

        let api_via_auth_raw = json!({
            "uid": "u-1",
            "access_token": "PLAIN-AT",
            "auth_raw": {"auth": {"lastRefreshTime": NEWER_TS}},
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": API_TS,
            },
        });
        assert!(
            !prefer_client_envelope_with(&api_via_auth_raw, None),
            "api marker 经 auth_raw.lastRefreshTime 也必须参与比较"
        );
    }

    /// 同步谓词的完整判定矩阵（纯函数形态，平台/开关无关）：不 spawn、不读盘。
    #[test]
    fn can_resolve_with_live_root_matrix() {
        // 纯信封（cn）：没有明文族可回落 → 无条件可解。
        let pure_envelope = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": envelope("TOP-AT"),
        });
        assert!(can_resolve_with_live_root(&pure_envelope, None));

        // 双凭据 + 快照信封，快照 marker 更新 → 可解。
        let dual_snapshot_newer = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "dual_credentials": true,
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": NEWER_TS,
            },
        });
        assert!(can_resolve_with_live_root(&dual_snapshot_newer, None));

        // 单持有者 + 快照信封，快照 marker 更新 → 可解。
        let single_snapshot_newer = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": NEWER_TS,
            },
        });
        assert!(can_resolve_with_live_root(&single_snapshot_newer, None));

        // 明文族 marker 更新（api > snapshot）→ 不可解：绝不把请求钉到旧信封上。
        let api_newer = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": OLDER_TS,
            },
        });
        assert!(!can_resolve_with_live_root(&api_newer, None));

        // 两族 marker 相等 → 明文族优先 → 不可解。
        let equal_markers = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": API_TS,
            },
        });
        assert!(!can_resolve_with_live_root(&equal_markers, None));

        // 快照信封但国际版：两档同样支持（live 根按档位读）→ 可解。
        let ai_snapshot = json!({
            "uid": "u-1",
            "variant": "ai",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": NEWER_TS,
            },
        });
        assert!(can_resolve_with_live_root(&ai_snapshot, None));

        // 国际版纯信封账号：同样无条件可解。
        let ai_pure_envelope = json!({
            "uid": "u-1",
            "variant": "ai",
            "access_token": envelope("TOP-AT"),
        });
        assert!(can_resolve_with_live_root(&ai_pure_envelope, None));

        // 纯明文、完全没有信封 → 不可解（零开销快路径）。
        let plain = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
            "refreshedAt": API_TS,
        });
        assert!(!can_resolve_with_live_root(&plain, None));

        // api marker 缺失 + 快照信封 → 可解（沿 `prefer_client_envelope_with` 既有语义）。
        let no_api_marker = json!({
            "uid": "u-1",
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "desktop_credentials": {
                "access_token": envelope("SNAP-AT"),
                "refreshedAt": OLDER_TS,
            },
        });
        assert!(can_resolve_with_live_root(&no_api_marker, None));

        // live 根属于别的 uid：上述每一条结论都必须原样不变。
        let other_uid_live = live_root("u-other", envelope("LIVE-AT"), json!(NEWER_TS));
        for (label, account, expected) in [
            ("纯信封", &pure_envelope, true),
            ("双凭据快照更新", &dual_snapshot_newer, true),
            ("单持有者快照更新", &single_snapshot_newer, true),
            ("明文族更新", &api_newer, false),
            ("marker 相等", &equal_markers, false),
            ("国际版", &ai_snapshot, true),
            ("纯明文", &plain, false),
            ("无 api marker", &no_api_marker, true),
        ] {
            assert_eq!(
                can_resolve_with_live_root(account, Some(&other_uid_live)),
                expected,
                "{label}：别的 uid 的 live 信封不得计入"
            );
        }
    }

    /// 平台 / 开关门：同步谓词的放行面必须与 `client_backed_account` 一致。
    #[test]
    fn can_resolve_client_account_gates_platform_and_switch() {
        // 期望值随 `disabled_by_env()` 现算：并发测试里置了禁用开关也不会 flake。
        let resoluble = cfg!(windows) && !disabled_by_env();
        let fake_envelope = json!({"$wbEncrypted": 1, "envelope": "…"});

        let pure_envelope = json!({"variant": "cn", "access_token": fake_envelope.clone()});
        assert_eq!(can_resolve_client_account(&pure_envelope), resoluble);

        let snapshot_newer = json!({
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refreshedAt": API_TS,
            "desktop_credentials": {
                "access_token": fake_envelope.clone(),
                "refreshedAt": NEWER_TS,
            },
        });
        assert_eq!(can_resolve_client_account(&snapshot_newer), resoluble);

        // 国际版同样放行（两档都支持信封解密）。
        assert_eq!(
            can_resolve_client_account(&json!({
                "variant": "ai",
                "access_token": fake_envelope.clone(),
            })),
            resoluble
        );
        assert_eq!(
            can_resolve_client_account(&json!({
                "variant": "ai",
                "access_token": "PLAIN-AT",
                "refreshedAt": API_TS,
                "desktop_credentials": {
                    "access_token": fake_envelope.clone(),
                    "refreshedAt": NEWER_TS,
                },
            })),
            resoluble
        );
        // 以下一律 false，与平台/开关无关。
        assert!(!can_resolve_client_account(&json!({
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "refresh_token": "PLAIN-RT",
        })));
        assert!(!can_resolve_client_account(&json!({
            "variant": "cn",
            "access_token": "PLAIN-AT",
            "dual_credentials": true,
            "auth_raw": {"auth": {"lastRefreshTime": API_TS}},
            "desktop_credentials": {
                "access_token": fake_envelope,
                "refreshedAt": OLDER_TS,
            },
        })));
    }

    fn test_cached_key(at: Instant) -> CachedKey {
        CachedKey {
            key: test_key(),
            key_id: TEST_KEY_ID.to_string(),
            at,
        }
    }

    fn cached_key_with_id(secret: &str, at: Instant) -> CachedKey {
        let (key, key_id) = derive_at_rest_key(secret);
        CachedKey { key, key_id, at }
    }

    /// (a) 取密钥失败后 60s 冷却期内再次调用直接短路（`Backoff`，不 spawn、不阻塞）。
    #[test]
    fn key_cache_backoff_blocks_refetch_within_cooldown() {
        let t0 = Instant::now();
        let mut cache = KeyCache::default();
        assert!(
            matches!(cache.lookup(TEST_KEY_ID, t0), KeyLookup::Fetch),
            "初始无缓存、无失败标记，应允许取一次"
        );

        cache.store_failure(t0);
        assert!(
            cache.fresh_key_for(TEST_KEY_ID, t0).is_none(),
            "失败不得留下可用密钥"
        );
        for elapsed in [0u64, 1, 30, 59] {
            let now = t0 + Duration::from_secs(elapsed);
            assert!(
                matches!(cache.lookup(TEST_KEY_ID, now), KeyLookup::Backoff),
                "失败后 {elapsed}s 仍在冷却期内，必须短路不 spawn"
            );
        }
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, t0 + FAILURE_BACKOFF - Duration::from_millis(1)),
            KeyLookup::Backoff
        ));

        // 缓存过期但仍在冷却期内：同样直接短路。
        let mut expired_with_backoff = cache;
        expired_with_backoff.keys = vec![test_cached_key(t0)];
        let expired_failure = t0 + KEY_CACHE_TTL;
        expired_with_backoff.failed_at = Some(expired_failure);
        let now = expired_failure + Duration::from_secs(1);
        assert!(
            expired_with_backoff
                .fresh_key_for(TEST_KEY_ID, now)
                .is_none(),
            "夹具里的缓存在此刻必须已过期"
        );
        assert!(matches!(
            expired_with_backoff.lookup(TEST_KEY_ID, now),
            KeyLookup::Backoff
        ));
    }

    /// (b) 冷却期满（>= 60s）后允许重试。
    #[test]
    fn key_cache_backoff_allows_retry_after_cooldown() {
        let t0 = Instant::now();
        let mut cache = KeyCache::default();
        cache.store_failure(t0);

        assert!(
            matches!(
                cache.lookup(TEST_KEY_ID, t0 + FAILURE_BACKOFF),
                KeyLookup::Fetch
            ),
            "满 60s 冷却期即允许重试"
        );
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, t0 + FAILURE_BACKOFF + Duration::from_secs(5)),
            KeyLookup::Fetch
        ));
        // 重试再度失败：从新的失败时刻重新计冷却期。
        let t1 = t0 + FAILURE_BACKOFF;
        cache.store_failure(t1);
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, t1 + Duration::from_secs(30)),
            KeyLookup::Backoff
        ));
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, t1 + FAILURE_BACKOFF),
            KeyLookup::Fetch
        ));
    }

    /// (c) 成功后清除失败标记并写缓存：缓存期内直接命中，不再等待冷却。
    #[test]
    fn key_cache_success_clears_failure_mark_and_writes_cache() {
        let t0 = Instant::now();
        let mut cache = KeyCache::default();
        cache.store_failure(t0);
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, t0 + Duration::from_secs(1)),
            KeyLookup::Backoff
        ));

        // 冷却期满后重试成功（与真实流程一致：此时才允许 Fetch）。
        let fetched_at = t0 + FAILURE_BACKOFF;
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, fetched_at),
            KeyLookup::Fetch
        ));
        cache.store_success(test_cached_key(fetched_at));

        assert!(
            !cache.in_failure_backoff(fetched_at),
            "成功必须清除失败标记"
        );
        match cache.lookup(TEST_KEY_ID, fetched_at + Duration::from_secs(1)) {
            KeyLookup::Fresh(cached) => {
                assert_eq!(cached.key_id, TEST_KEY_ID);
                assert_eq!(cached.key, test_key());
            }
            _ => panic!("成功后应命中缓存"),
        }
        // 缓存 TTL 内不再进入冷却、也不重取；TTL 过后（无新失败）允许重取。
        assert!(matches!(
            cache.lookup(
                TEST_KEY_ID,
                fetched_at + KEY_CACHE_TTL - Duration::from_secs(1)
            ),
            KeyLookup::Fresh(_)
        ));
        assert!(matches!(
            cache.lookup(TEST_KEY_ID, fetched_at + KEY_CACHE_TTL),
            KeyLookup::Fetch
        ));
    }

    /// (d) 多 keyId 缓存：不同 keyId 并存、各自 TTL、按 keyId 精确命中；
    /// 冷却期内未命中 keyId 短路 `Backoff`，已缓存的新鲜 keyId 照常命中 `Fresh`。
    #[test]
    fn key_cache_holds_multiple_key_ids_with_per_key_ttl() {
        let t0 = Instant::now();
        let key_a = cached_key_with_id("multi-key-a", t0);
        let key_b = cached_key_with_id("multi-key-b", t0 + Duration::from_secs(300));
        assert_ne!(key_a.key_id, key_b.key_id);

        let mut cache = KeyCache::default();
        cache.store_success(key_a.clone());
        cache.store_success(key_b.clone());
        assert_eq!(cache.keys.len(), 2, "不同 keyId 必须并存");

        // 同一 keyId 再次写入是替换而不是追加。
        cache.store_success(key_a.clone());
        assert_eq!(cache.keys.len(), 2, "同 keyId 写入不得重复堆叠");

        // 按 keyId 精确命中，不会拿别的 key 顶替。
        let hit_a = cache
            .fresh_key_for(&key_a.key_id, t0 + Duration::from_secs(1))
            .expect("key A 应命中");
        assert_eq!(hit_a.key, key_a.key);
        let hit_b = cache
            .fresh_key_for(&key_b.key_id, t0 + Duration::from_secs(301))
            .expect("key B 应命中");
        assert_eq!(hit_b.key, key_b.key);
        assert!(cache
            .fresh_key_for("0123456789abcdef", t0 + Duration::from_secs(1))
            .is_none());
        assert!(matches!(
            cache.lookup("0123456789abcdef", t0 + Duration::from_secs(1)),
            KeyLookup::Fetch
        ));

        // 各自 TTL：t0+601 时 A 过期、B 仍新鲜。
        let t_later = t0 + Duration::from_secs(601);
        assert!(cache.fresh_key_for(&key_a.key_id, t_later).is_none());
        assert!(cache.fresh_key_for(&key_b.key_id, t_later).is_some());
        assert!(matches!(
            cache.lookup(&key_a.key_id, t_later),
            KeyLookup::Fetch
        ));
        assert!(matches!(
            cache.lookup(&key_b.key_id, t_later),
            KeyLookup::Fresh(_)
        ));

        // 取密钥失败进入冷却：已缓存的新鲜 keyId 仍可用，未命中 keyId 短路 Backoff。
        cache.store_failure(t_later);
        assert!(matches!(
            cache.lookup(&key_b.key_id, t_later + Duration::from_secs(1)),
            KeyLookup::Fresh(_)
        ));
        assert!(matches!(
            cache.lookup("0123456789abcdef", t_later + Duration::from_secs(1)),
            KeyLookup::Backoff
        ));
    }

    /// (e) 负缓存：取到密钥但目标 keyId 不匹配 → 同一 keyId 在 `FAILURE_BACKOFF` 内
    /// `Backoff`（不 spawn），不误伤其它 keyId；满冷却期允许重试。
    #[test]
    fn key_cache_miss_backoff_is_scoped_to_target_key_id() {
        let t0 = Instant::now();
        let key_a = cached_key_with_id("miss-scope-a", t0);
        let key_b = cached_key_with_id("miss-scope-b", t0);
        let other = "0123456789abcdef";
        assert_ne!(key_a.key_id, other);
        assert_ne!(key_b.key_id, other);

        let mut cache = KeyCache::default();
        cache.store_miss(&key_a.key_id, t0);

        for elapsed in [0u64, 1, 30, 59] {
            assert!(
                matches!(
                    cache.lookup(&key_a.key_id, t0 + Duration::from_secs(elapsed)),
                    KeyLookup::Backoff
                ),
                "负缓存期 {elapsed}s 内同一 keyId 必须短路不 spawn"
            );
        }
        assert!(matches!(
            cache.lookup(
                &key_a.key_id,
                t0 + FAILURE_BACKOFF - Duration::from_millis(1)
            ),
            KeyLookup::Backoff
        ));
        assert!(
            matches!(
                cache.lookup(&key_a.key_id, t0 + FAILURE_BACKOFF),
                KeyLookup::Fetch
            ),
            "满 60s 负缓存过期后允许重试"
        );
        // 不误伤其它 keyId：未 miss 的照常 Fetch，已缓存的照常 Fresh。
        assert!(matches!(
            cache.lookup(other, t0 + Duration::from_secs(1)),
            KeyLookup::Fetch
        ));
        cache.store_success(key_b.clone());
        assert!(matches!(
            cache.lookup(&key_b.key_id, t0 + Duration::from_secs(1)),
            KeyLookup::Fresh(_)
        ));
        assert!(matches!(
            cache.lookup(&key_a.key_id, t0 + Duration::from_secs(1)),
            KeyLookup::Backoff
        ));
    }

    /// (f) 一次取回密钥的落缓存判定：不匹配 → 目标 keyId 记负缓存（第二次被判 `Backoff`，
    /// 即不再 Fetch/spawn），取到的其它 keyId 照常入缓存；命中目标 keyId 时清该 keyId 的
    /// miss 并返回密钥；别的 keyId 成功不得清掉目标 keyId 的 miss。
    #[test]
    fn apply_fetch_outcome_negative_caches_unmatched_target_key_id() {
        let t0 = Instant::now();
        let key_a = cached_key_with_id("outcome-target-a", t0);
        let key_b = cached_key_with_id("outcome-other-b", t0);
        let key_c = cached_key_with_id("outcome-other-c", t0);
        let wanted = key_a.key_id.clone();

        let mut cache = KeyCache::default();
        // 第一次：闸门放行 Fetch（会 spawn），取回的密钥是别的 keyId。
        assert!(matches!(cache.lookup(&wanted, t0), KeyLookup::Fetch));
        assert!(
            apply_fetch_outcome(&mut cache, vec![key_b.clone()], &wanted, t0).is_none(),
            "取到的 keyId 不匹配时不得返回密钥"
        );
        assert!(
            cache.fresh_key_for(&key_b.key_id, t0).is_some(),
            "取回的其它 keyId 仍要入缓存"
        );

        // 同一不匹配 keyId 连续调用：第二次起直接 Backoff，不再 Fetch（也就不会 spawn）。
        for elapsed in [0u64, 1, 30, 59] {
            assert!(
                matches!(
                    cache.lookup(&wanted, t0 + Duration::from_secs(elapsed)),
                    KeyLookup::Backoff
                ),
                "负缓存期 {elapsed}s 内同一不匹配 keyId 必须短路"
            );
        }
        // 不误伤其它 keyId。
        assert!(matches!(
            cache.lookup(&key_c.key_id, t0 + Duration::from_secs(1)),
            KeyLookup::Fetch
        ));
        assert!(matches!(
            cache.lookup(&key_b.key_id, t0 + Duration::from_secs(1)),
            KeyLookup::Fresh(_)
        ));

        // 满 60s 允许重试；这次取得目标 keyId → 返回密钥并清该 keyId 的 miss。
        let t1 = t0 + FAILURE_BACKOFF;
        assert!(matches!(cache.lookup(&wanted, t1), KeyLookup::Fetch));
        let matched = apply_fetch_outcome(&mut cache, vec![key_a.clone()], &wanted, t1)
            .expect("命中目标 keyId 必须返回密钥");
        assert_eq!(matched.key_id, wanted);
        assert_eq!(matched.key, key_a.key);
        assert!(matches!(
            cache.lookup(&wanted, t1 + Duration::from_secs(1)),
            KeyLookup::Fresh(_)
        ));

        // 别的 keyId 成功不得清掉目标 keyId 的 miss（用无缓存 key 的独立缓存验证）。
        let mut isolated = KeyCache::default();
        isolated.store_miss(&wanted, t0);
        isolated.store_success(cached_key_with_id("outcome-other-d", t0));
        assert!(
            matches!(
                isolated.lookup(&wanted, t0 + Duration::from_secs(1)),
                KeyLookup::Backoff
            ),
            "store_success 只清自己 keyId 的 miss，不误伤其它 keyId"
        );
        assert!(matches!(
            isolated.lookup(&key_c.key_id, t0 + Duration::from_secs(1)),
            KeyLookup::Fetch
        ));
    }

    /// (g) 候选 exe 探测的停止条件：只有派生出的 keyId 命中目标才返回 true（调用方 break），
    /// 不匹配必须继续探测下一候选档位。
    #[test]
    fn fetched_secret_stops_probing_only_when_key_id_matches() {
        let t0 = Instant::now();
        let (_, wanted) = derive_at_rest_key("probe-stop-wanted-secret");
        let (_, other) = derive_at_rest_key("probe-stop-other-secret");
        assert_ne!(wanted, other);

        let mut keys = Vec::new();
        assert!(
            !record_fetched_secret(&mut keys, "probe-stop-other-secret", &wanted, t0),
            "第一档 keyId 不匹配 → 继续探测下一档"
        );
        assert!(
            record_fetched_secret(&mut keys, "probe-stop-wanted-secret", &wanted, t0),
            "命中目标 keyId → 调用方即刻 break，不再探测后续档位"
        );
        assert_eq!(keys.len(), 2);
        assert_eq!(
            pick_matching_key(&keys, &wanted).map(|key| key.key_id),
            Some(wanted)
        );
        assert!(!keys.is_empty());
    }

    /// 取密钥候选 exe 顺序：先本档位，再回退另一档位。
    #[test]
    fn candidate_variants_prefers_account_variant_then_other() {
        assert_eq!(
            candidate_variants(WbVariant::Cn),
            [WbVariant::Cn, WbVariant::Ai]
        );
        assert_eq!(
            candidate_variants(WbVariant::Ai),
            [WbVariant::Ai, WbVariant::Cn]
        );
    }

    /// 信封 -> keyId 解析：合法信封取出内层 keyId；形态异常一律 None（不 panic）。
    #[test]
    fn envelope_key_id_extracts_valid_key_id_and_rejects_malformed() {
        let key = test_key();
        let sealed = seal_field("payload", &key, TEST_KEY_ID, 1);
        assert_eq!(envelope_key_id(&sealed).as_deref(), Some(TEST_KEY_ID));

        // 非对象 / 缺 $wbEncrypted / 非 base64 / 非法 keyId 形态。
        assert_eq!(envelope_key_id(&json!("not-an-object")), None);
        assert_eq!(envelope_key_id(&json!({"$wbEncrypted": 2, "envelope": "x"})), None);
        assert_eq!(envelope_key_id(&json!({"$wbEncrypted": 1, "envelope": "!!!"})), None);
        for bad_key_id in [json!("0123456789ABCDEF"), json!("short"), json!(123), Value::Null] {
            let inner = json!({"suite": 1, "keyId": bad_key_id});
            let outer = json!({
                "$wbEncrypted": 1,
                "envelope": STANDARD.encode(inner.to_string().as_bytes()),
            });
            assert_eq!(envelope_key_id(&outer), None, "非法 keyId: {bad_key_id}");
        }
    }

    /// 取回的密钥集合按 keyId 匹配：不匹配一律 None（绝不拿错 key 去解）。
    #[test]
    fn pick_matching_key_selects_only_exact_key_id() {
        let t0 = Instant::now();
        let key_a = cached_key_with_id("pick-key-a", t0);
        let key_b = cached_key_with_id("pick-key-b", t0);
        let fetched = vec![key_a.clone(), key_b.clone()];

        let picked = pick_matching_key(&fetched, &key_b.key_id).expect("应匹配 key B");
        assert_eq!(picked.key, key_b.key);
        assert_eq!(picked.key_id, key_b.key_id);
        assert!(pick_matching_key(&fetched, "0123456789abcdef").is_none());
        assert!(pick_matching_key(&[], TEST_KEY_ID).is_none());
    }

    /// 真机冒烟（二）：用本机账号库里第一个「客户端信封」账号走完整
    /// [`client_backed_account`]，断言拿到请求副本且副本不再命中信封 / 托管拦截。
    /// 默认忽略，验收时手动跑：
    /// `cargo test -p wb-switch-core --lib at_rest::tests::resolve_real_account_request_copy -- --ignored --nocapture`
    /// 只输出长度与布尔，**绝不打印 token**。
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn resolve_real_account_request_copy() {
        let accounts = crate::modules::account::load_accounts();
        let Some(account) = accounts.iter().find(|a| account_has_client_envelope(a)) else {
            eprintln!("[信封凭据] resolve smoke skipped: 账号库里没有客户端信封账号");
            return;
        };

        let resolved = client_backed_account(account)
            .await
            .expect("本机应能把客户端信封账号解析成请求副本");

        assert!(!crate::modules::account::is_envelope(
            &resolved,
            "access_token"
        ));
        assert!(resolved.get("refresh_token").is_none());
        assert!(resolved.get("desktop_credentials").is_none());
        assert!(
            crate::modules::account::envelope_token_error(&resolved).is_none(),
            "请求副本不得再被信封 / 托管拦截"
        );
        let at = resolved["access_token"].as_str().unwrap_or("");
        assert!(
            at.starts_with("eyJ"),
            "副本 access_token 应为明文 JWT（长度 {}）",
            at.len()
        );
        eprintln!("[信封凭据] resolve smoke ok, at_len={}", at.len());
    }

    /// 真机冒烟（一）：需要本机安装 WorkBuddy 5.13.x 且客户端 live 认证文件里有信封 AT。
    /// 默认忽略，验收时手动跑：
    /// `cargo test -p wb-switch-core --lib at_rest::tests::decrypt_live_client_envelope -- --ignored --nocapture`
    /// 断言只输出长度/前缀形态，**绝不打印明文 token**。
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn decrypt_live_client_envelope() {
        let path = crate::modules::auth_file::auth_file_path(WbVariant::Cn);
        let root =
            crate::modules::auth_file::read_auth_file_at(&path).expect("本机应有客户端登录态");
        let envelope = root["auth"]["accessToken"].clone();
        assert!(
            is_envelope_value(&envelope),
            "live accessToken 应为信封对象"
        );

        let key_id = envelope_key_id(&envelope).expect("live 信封应带合法 keyId");
        let cached = at_rest_key_for(&key_id, WbVariant::Cn)
            .await
            .expect("本机应能取到 at-rest 密钥");
        let plain = open_field(&envelope, &cached.key, &cached.key_id).expect("live 信封应可解");
        assert!(
            plain.starts_with("eyJ"),
            "解出的 live 明文应为 JWT（长度 {}）",
            plain.len()
        );
        assert!(
            parse_jwt_exp(&plain).is_some(),
            "live JWT 应带 exp（长度 {}）",
            plain.len()
        );
        eprintln!(
            "[信封凭据] smoke ok, keyId={}, plain_len={}",
            cached.key_id,
            plain.len()
        );
    }

    /// 真机冒烟（三）：国际版（variant=ai）客户端信封账号走完整 [`client_backed_account`]。
    /// 默认忽略，验收时手动跑：
    /// `cargo test -p wb-switch-core --lib at_rest::tests::live_ai_client_envelope_smoke -- --ignored --nocapture`
    /// 只断言结果形态与长度，**绝不打印 token**。若账号库没有国际版信封账号则跳过。
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn live_ai_client_envelope_smoke() {
        let accounts = crate::modules::account::load_accounts();
        let Some(account) = accounts
            .iter()
            .find(|a| variant_of(a) == WbVariant::Ai && account_has_client_envelope(a))
        else {
            eprintln!("[信封凭据] live AI smoke skipped: 账号库里没有国际版客户端信封账号");
            return;
        };

        let resolved = client_backed_account(account)
            .await
            .expect("本机应能把国际版客户端信封账号解析成请求副本");
        assert!(
            !crate::modules::account::is_envelope(&resolved, "access_token"),
            "副本 access_token 必须是明文而非信封"
        );
        assert!(
            crate::modules::account::envelope_token_error(&resolved).is_none(),
            "请求副本不得再被信封 / 托管拦截"
        );
        let at = resolved["access_token"].as_str().unwrap_or("");
        assert!(!at.is_empty(), "副本 access_token 不得为空");
        assert!(
            parse_jwt_exp(at).is_some_and(|secs| secs.saturating_mul(1000) > now_ms()),
            "解出的国际版明文 AT 应为未过期 JWT（长度 {}）",
            at.len()
        );
        eprintln!("[信封凭据] live AI smoke ok, at_len={}", at.len());
    }
}
