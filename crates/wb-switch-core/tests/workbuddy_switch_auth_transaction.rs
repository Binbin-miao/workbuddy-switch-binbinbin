//! Fake-only, child-process regression checks for WorkBuddy auth export.
//! restart=false keeps every test away from real client process management.
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use wb_switch_core::modules::{
    account, auth_file, auth_transaction as state_lock, config, memory, refresh, switch,
    variant::WbVariant,
};

fn fixture(generation: &str) -> Value {
    json!({"id":"fixture", "uid":"fixture-user", "variant":"cn",
        "nickname":"fake account", "access_token":format!("FAKE-AT-{generation}"),
        "refresh_token":format!("FAKE-RT-{generation}"), "expiresAt":4102444800000_i64,
        "refreshExpiresAt":4102531200000_i64})
}

fn account_fixture(id: &str, uid: &str, generation: &str) -> Value {
    json!({"id": id, "uid": uid, "variant":"cn",
        "nickname": format!("fake {id}"),
        "access_token": format!("FAKE-AT-{generation}"),
        "refresh_token": format!("FAKE-RT-{generation}"),
        "expiresAt": 4102444800000_i64,
        "refreshExpiresAt": 4102531200000_i64})
}

fn child(root: &Path, mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "worker", "--nocapture"])
        .env("WB_SWITCH_AUTH_WORKER", mode)
        .env("WB_SWITCH_HOME", root)
        .env("USERPROFILE", root.join("profile"))
        .env("APPDATA", root.join("profile/AppData/Roaming"))
        .env("LOCALAPPDATA", root.join("profile/AppData/Local"))
        .env_remove("CODEBUDDY_AUTH_TOKEN")
        .env_remove("WORKBUDDY_ACCESS_TOKEN")
        .env_remove("WORKBUDDY_REFRESH_TOKEN");
    command
}

#[test]
fn worker() {
    let Ok(mode) = std::env::var("WB_SWITCH_AUTH_WORKER") else {
        return;
    };
    let root = config::home_dir();
    assert!(root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("wb-switch-auth-test-"));
    let auth_path = auth_file::auth_file_path(WbVariant::Cn);
    assert!(auth_path.starts_with(&root));
    assert!(config::accounts_file().starts_with(&root));
    if mode == "contending-writer" {
        match state_lock::try_auth() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::fs::write(root.join("writer-blocked"), b"blocked").unwrap();
            }
            Ok(_guard) => {
                account::upsert_account(&fixture("new")).unwrap();
                std::fs::write(root.join("writer-committed"), b"committed").unwrap();
            }
            Err(error) => panic!("Unexpected writer error: {error}"),
        }
        return;
    }
    account::save_accounts(&[fixture("old")]).unwrap();
    match mode.as_str() {
        "busy" => {
            auth_file::write_account_to_auth_file(&fixture("old"), WbVariant::Cn).unwrap();
            let before = std::fs::read(&auth_path).unwrap();
            let guard = state_lock::try_auth().unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let callback: switch::ProgressFn = Box::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            });
            let result = switch::switch_account(
                Some(&callback),
                "fixture",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
            None,
            );
            assert!(
                matches!(result, Err(ref e) if e.starts_with(state_lock::BUSY_PREFIX)),
                "{result:?}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "Busy must fail before side effects/progress"
            );
            assert_eq!(std::fs::read(&auth_path).unwrap(), before);
            assert!(!config::backup_dir().exists());
            drop(guard);
        }
        "interleave" => {
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let child_root = root.clone();
            let callback: switch::ProgressFn = Box::new(move |message| {
                if message == "正在写入认证文件…" {
                    count.fetch_add(1, Ordering::SeqCst);
                    assert!(child(&child_root, "contending-writer")
                        .status()
                        .unwrap()
                        .success());
                }
                if message == "切换完成" {
                    let guard =
                        state_lock::try_auth().expect("Export retained lock into completion");
                    drop(guard);
                    std::fs::write(child_root.join("lock-released-after-export"), b"released")
                        .unwrap();
                }
            });
            let result = switch::switch_account(
                Some(&callback),
                "fixture",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
            None,
            )
            .unwrap();
            assert_eq!(result["ok"], true);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(
                root.join("writer-blocked").exists(),
                "Writer committed between snapshot and export"
            );
            assert!(!root.join("writer-committed").exists());
            assert!(root.join("lock-released-after-export").exists());
            let exported = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(
                exported["auth"]["refreshToken"],
                account::load_accounts()[0]["refresh_token"]
            );
            // A completed update before the next switch must be read afresh.
            account::upsert_account(&fixture("new")).unwrap();
            switch::switch_account(
                None,
                "fixture",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
            None,
            )
            .unwrap();
            let exported = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(
                exported["auth"]["accessToken"],
                fixture("new")["access_token"]
            );
            assert_eq!(
                exported["auth"]["refreshToken"],
                fixture("new")["refresh_token"]
            );
        }
        "write-failure" => {
            std::fs::create_dir_all(auth_path.parent().unwrap().parent().unwrap()).unwrap();
            std::fs::write(auth_path.parent().unwrap(), b"not a directory").unwrap();
            assert!(switch::switch_account(
                None,
                "fixture",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
                None,
            )
            .is_err());
            let guard = state_lock::try_auth().expect("Failed switch leaked auth lock");
            drop(guard);
        }
        "refresh-waits" => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                // Both versions have no RT: even a regression cannot send a request.
                let mut old = fixture("old");
                old["refresh_token"] = json!("");
                account::save_accounts(&[old.clone()]).unwrap();
                let guard = state_lock::try_auth().unwrap();
                let pending = refresh::refresh_account_token(old.clone());
                tokio::pin!(pending);
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(120), &mut pending)
                        .await
                        .is_err(),
                    "Refresh did not wait for the export transaction"
                );
                assert_eq!(account::load_accounts()[0], old);
                let mut latest = fixture("new");
                latest["refresh_token"] = json!("");
                account::save_accounts(&[latest]).unwrap();
                drop(guard);
                let result = pending.await;
                assert_eq!(result["access_token"], fixture("new")["access_token"]);
                assert_eq!(result["needs_relogin"], true); // missing RT, not a lock error
                assert!(
                    state_lock::try_auth().is_ok(),
                    "Early return leaked the lock"
                );
            });
        }
        "overwrite-busy" => {
            // 并发切号：auth 事务锁被占用时，覆盖模式也必须在任何记忆写入之前被拒。
            // 钉死新参数链没有绕过 T2 事务、没有开辟记忆写入的旁路。
            let mut other = fixture("other");
            other["id"] = json!("other");
            other["uid"] = json!("other-user");
            account::save_accounts(&[fixture("old"), other]).unwrap();
            let wb = config::wb_data_root();
            let mother_dir = memory::personal_dir_at(&wb, "fixture-user");
            let target_dir = memory::personal_dir_at(&wb, "other-user");
            std::fs::create_dir_all(&mother_dir).unwrap();
            std::fs::create_dir_all(&target_dir).unwrap();
            std::fs::write(mother_dir.join("MEMORY.md"), "## 母本\n\n- 权威内容\n").unwrap();
            std::fs::write(target_dir.join("MEMORY.md"), "## 旧内容\n").unwrap();
            let before = std::fs::read(target_dir.join("MEMORY.md")).unwrap();

            let guard = state_lock::try_auth().unwrap();
            let result = switch::switch_account(
                None,
                "fixture",
                false,
                false,
                &[],
                &[],
                Some(memory::MemorySyncMode::Overwrite),
                Some("fixture-user"),
                false,
                false,
                memory::PersonaMode::Safe,
                None,
            None,
            );
            assert!(
                matches!(result, Err(ref e) if e.starts_with(state_lock::BUSY_PREFIX)),
                "并发切号必须被 auth 事务锁挡下：{result:?}"
            );
            assert_eq!(
                std::fs::read(target_dir.join("MEMORY.md")).unwrap(),
                before,
                "切号被拒时不得写任何记忆，也不得留下备份"
            );
            drop(guard);
        }
        "lock-unavailable" => {
            let before = account::load_accounts();
            std::fs::create_dir(config::store_dir().join("auth-state.lock")).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = runtime.block_on(refresh::refresh_account_token(fixture("old")));
            assert!(result["refresh_error"].is_string());
            assert_ne!(result["needs_relogin"], true);
            assert_eq!(account::load_accounts(), before);
            assert!(!auth_path.exists());
        }
        "adopt-live-before-switch" => {
            let live_refreshed_at = config::now_ms() - 1_000;
            let mut acc_a = account_fixture("acc-a", "uid-a", "a-old");
            acc_a["refreshedAt"] = json!(live_refreshed_at - 3_600_000);
            let acc_b = account_fixture("acc-b", "uid-b", "b-old");
            account::save_accounts(&[acc_a, acc_b]).unwrap();

            // 模拟官方客户端给 A 轮换了新一代 token 并写回 live 认证文件。
            let mut live_a = account_fixture("acc-a", "uid-a", "a-live-new");
            live_a["refreshedAt"] = json!(live_refreshed_at);
            auth_file::write_account_to_auth_file(&live_a, WbVariant::Cn).unwrap();
            let written_live = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(written_live["auth"]["accessToken"], "FAKE-AT-a-live-new");

            // 切到 B：写 live 前必须先把 A 的 live 新凭据回填账号库。
            let result = switch::switch_account(
                None,
                "acc-b",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
                None,
            )
            .unwrap();
            assert_eq!(result["ok"], true);
            assert_eq!(result["adoptedLiveUid"], "uid-a");
            let exported = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(exported["account"]["uid"], "uid-b");
            assert_eq!(exported["auth"]["accessToken"], "FAKE-AT-b-old");
            assert_eq!(exported["auth"]["refreshToken"], "FAKE-RT-b-old");

            let stored_a = account::find_account("acc-a").unwrap();
            assert_eq!(stored_a["access_token"], "FAKE-AT-a-live-new");
            assert_eq!(stored_a["refresh_token"], "FAKE-RT-a-live-new");
            assert_eq!(stored_a["refreshedAt"], live_refreshed_at);
            assert_eq!(
                stored_a["auth_raw"]["auth"]["accessToken"],
                "FAKE-AT-a-live-new"
            );

            // 切回 A：写入 live 的必须是回填后的新 token（不是账号库里的旧代）。
            switch::switch_account(
                None,
                "acc-a",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
                None,
            )
            .unwrap();
            let exported = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(exported["account"]["uid"], "uid-a");
            assert_eq!(exported["auth"]["accessToken"], "FAKE-AT-a-live-new");
            assert_eq!(exported["auth"]["refreshToken"], "FAKE-RT-a-live-new");
        }
        "keepalive-adopts-live" => {
            let live_refreshed_at = config::now_ms() - 1_000;
            let mut acc_a = account_fixture("acc-a", "uid-a", "a-old");
            acc_a["refreshedAt"] = json!(live_refreshed_at - 3_600_000);
            account::save_accounts(&[acc_a]).unwrap();
            let mut live_a = account_fixture("acc-a", "uid-a", "a-live-new");
            live_a["refreshedAt"] = json!(live_refreshed_at);
            auth_file::write_account_to_auth_file(&live_a, WbVariant::Cn).unwrap();

            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let first = runtime.block_on(refresh::run_keepalive_cycle());
            assert_eq!(first["checked"], 1);
            assert_eq!(
                first["refreshed"].as_array().unwrap().len(),
                0,
                "远期过期账号不应触发刷新请求"
            );
            let stored_a = account::find_account("acc-a").unwrap();
            assert_eq!(stored_a["access_token"], "FAKE-AT-a-live-new");
            assert_eq!(stored_a["refresh_token"], "FAKE-RT-a-live-new");
            assert_eq!(stored_a["refreshedAt"], live_refreshed_at);

            // 第二轮落在 10 分钟跨进程冷却内：直接 skipped，不再跑账号。
            let second = runtime.block_on(refresh::run_keepalive_cycle());
            assert_eq!(second["skipped"], "recent_cycle");
        }
        "envelope-mislabel" => {
            let envelope = json!({"$wbEncrypted": 1, "envelope": "FAKE-ENC"});
            let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "FAKE-ENC-RT"});
            let acc = json!({
                "id": "env-1",
                "uid": "uid-env",
                "variant": "cn",
                "nickname": "信封账号",
                "access_token": envelope,
                "refresh_token": envelope_rt,
                "needs_relogin": true,
                "needs_relogin_reason": "缺少 refresh token，无法刷新，需重新登录",
            });
            account::save_accounts(&[acc]).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result =
                runtime.block_on(refresh::refresh_account_token(account::load_accounts()[0].clone()));
            assert_eq!(result["refresh_outcome"], "skipped_envelope");
            assert!(
                result.get("needs_relogin").is_none(),
                "历史误标应被清除: {result}"
            );
            assert!(result.get("needs_relogin_reason").is_none());
            assert!(
                result.get("refresh_error").is_none(),
                "信封账号不发请求，不应有刷新错误"
            );
            let stored = account::load_accounts();
            assert_eq!(stored.len(), 1);
            assert!(stored[0].get("needs_relogin").is_none(), "误标清除必须落盘");
            assert!(stored[0].get("needs_relogin_reason").is_none());
            assert!(
                stored[0].get("refresh_outcome").is_none(),
                "瞬态字段不得落盘"
            );
            assert_eq!(
                stored[0]["access_token"],
                json!({"$wbEncrypted": 1, "envelope": "FAKE-ENC"})
            );
        }
        "legacy-relogin-migration" => {
            let far = config::now_ms() + 30 * 86_400_000_i64;
            let legacy_transient = json!({
                "id": "acc-a",
                "uid": "uid-a",
                "variant": "cn",
                "nickname": "legacy transient",
                "access_token": "FAKE-AT-a",
                "refresh_token": "FAKE-RT-a",
                "expiresAt": far,
                "needs_relogin": true,
                "needs_relogin_reason": "刷新失败(code=-1): connection reset",
            });
            let revoked = json!({
                "id": "acc-b",
                "uid": "uid-b",
                "variant": "cn",
                "nickname": "legacy revoked",
                "access_token": "FAKE-AT-b",
                "refresh_token": "FAKE-RT-b",
                "expiresAt": far,
                "needs_relogin": true,
                "needs_relogin_reason": "刷新失败(code=12153): 12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)",
            });
            account::save_accounts(&[legacy_transient, revoked]).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let report = runtime.block_on(refresh::run_keepalive_cycle());
            assert_eq!(report["checked"], 2);
            let entries = report["refreshed"].as_array().unwrap();
            assert_eq!(
                entries.len(),
                1,
                "远处过期且未 due 的账号不应进报告: {report}"
            );
            assert_eq!(entries[0]["status"], "skipped_needs_relogin");
            assert!(
                entries.iter().all(|entry| entry["status"] != "failed"),
                "不得出现失败条目（且未联网刷新）: {report}"
            );

            let stored_a = account::find_account("acc-a").unwrap();
            assert!(
                stored_a.get("needs_relogin").is_none(),
                "旧版临时误标必须清除: {stored_a}"
            );
            assert!(stored_a.get("needs_relogin_reason").is_none());
            assert!(
                stored_a.get("refresh_outcome").is_none(),
                "瞬态字段不得落盘"
            );

            let stored_b = account::find_account("acc-b").unwrap();
            assert_eq!(
                stored_b["needs_relogin"], true,
                "12153 吊销标记必须保留: {stored_b}"
            );
            assert!(stored_b["needs_relogin_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("12153")));
        }
        "desktop-snapshot-separation" => {
            let base = config::now_ms() - 10 * 60_000;
            let mut acc_a = account_fixture("acc-a", "fixture-user", "plain");
            acc_a["access_token"] = json!("FAKE-AT-PLAIN");
            acc_a["refresh_token"] = json!("FAKE-RT-PLAIN");
            acc_a["refreshedAt"] = json!(base - 3_600_000);
            account::save_accounts(&[acc_a]).unwrap();

            // 模拟官方客户端轮换出的加密信封 live（同 uid、lastRefreshTime = base）：
            // 用生产写入路径落 live，保证 auth 文件形状与真实客户端一致。
            let envelope_at = json!({"$wbEncrypted": 1, "envelope": "FAKE-ENV-AT"});
            let envelope_rt = json!({"$wbEncrypted": 1, "envelope": "FAKE-ENV-RT"});
            let live_fixture = json!({
                "id": "acc-a",
                "uid": "fixture-user",
                "variant": "cn",
                "nickname": "fake account",
                "access_token": envelope_at,
                "refresh_token": envelope_rt,
                "expiresAt": 4102444800000_i64,
                "refreshExpiresAt": 4102531200000_i64,
                "refreshedAt": base,
            });
            auth_file::write_account_to_auth_file(&live_fixture, WbVariant::Cn).unwrap();

            // 回填：信封只进 desktop_credentials 快照，账号库 API 明文原样保留。
            let adopted = refresh::adopt_live_credentials_to_store(WbVariant::Cn);
            assert_eq!(adopted.as_deref(), Some("fixture-user"));
            let stored = account::find_account("acc-a").unwrap();
            assert_eq!(stored["access_token"], "FAKE-AT-PLAIN");
            assert_eq!(stored["refresh_token"], "FAKE-RT-PLAIN");
            assert_eq!(stored["refreshedAt"], base - 3_600_000);
            assert_eq!(stored["desktop_credentials"]["access_token"], envelope_at);
            assert_eq!(stored["desktop_credentials"]["refresh_token"], envelope_rt);
            assert_eq!(stored["desktop_credentials"]["refreshedAt"], base);
            // 同一代快照已覆盖：重复调用不得再次 adopt。
            assert_eq!(refresh::adopt_live_credentials_to_store(WbVariant::Cn), None);

            let auth = auth_file::build_auth_obj(&stored);
            assert_eq!(auth["accessToken"], envelope_at);
            assert_eq!(auth["refreshToken"], envelope_rt);
            assert_eq!(auth["lastRefreshTime"], base);

            // 切到该账号（restart=false）：写入 live 的 accessToken 取快照信封，
            // 与账号库里的 API 明文保持分离；adopt 已被快照覆盖，不重复回填。
            let switched = switch::switch_account(
                None,
                "acc-a",
                false,
                false,
                &[],
                &[],
                None,
                None,
                false,
                false,
                memory::PersonaMode::Safe,
                None,
                None,
            )
            .unwrap();
            assert_eq!(switched["ok"], true);
            assert!(
                switched.get("adoptedLiveUid").is_none(),
                "快照已覆盖同代 live 时不应再 adopt: {switched}"
            );
            let exported = auth_file::read_auth_file(WbVariant::Cn).unwrap();
            assert_eq!(exported["auth"]["accessToken"], envelope_at);
            assert_eq!(exported["auth"]["refreshToken"], envelope_rt);
            assert_eq!(exported["auth"]["lastRefreshTime"], base);
            let after_switch = account::find_account("acc-a").unwrap();
            assert_eq!(after_switch["access_token"], "FAKE-AT-PLAIN");
            assert_eq!(after_switch["refresh_token"], "FAKE-RT-PLAIN");
            assert_eq!(
                after_switch["desktop_credentials"]["access_token"], envelope_at,
                "写 live 不得改动桌面快照"
            );

            // live 文件缺失（切到别号 / 客户端登出）：桌面快照比 API 明文更新时，
            // 旧明文 RT 已被客户端轮换，刷新必须直接跳过，不得真发请求换 12153 误标 needs_relogin。
            std::fs::remove_file(&auth_path).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let skipped = runtime.block_on(refresh::refresh_account_token(after_switch.clone()));
            assert_eq!(skipped["refresh_outcome"], "skipped_desktop_snapshot");
            assert!(
                skipped.get("refresh_error").is_none(),
                "跳过不得带 refresh_error: {skipped}"
            );
            assert!(skipped.get("needs_relogin").is_none());
            let preserved = account::find_account("acc-a").unwrap();
            assert!(
                preserved.get("needs_relogin").is_none(),
                "桌面快照更新时不得误标 needs_relogin: {preserved}"
            );
            assert_eq!(preserved["access_token"], "FAKE-AT-PLAIN");
            assert_eq!(preserved["refresh_token"], "FAKE-RT-PLAIN");
            assert_eq!(preserved["refreshedAt"], base - 3_600_000);

            // 工具刷新出更新明文（refreshedAt = base + 60000）：明文代次更新，
            // build_auth_obj 必须优先明文，不再把旧信封写回 live。
            let newer_marker = base + 60_000;
            let mut refreshed = after_switch.clone();
            refreshed["access_token"] = json!("FAKE-AT-NEWER");
            refreshed["refresh_token"] = json!("FAKE-RT-NEWER");
            refreshed["expiresAt"] = json!(4102531200000_i64);
            refreshed["refreshedAt"] = json!(newer_marker);
            account::upsert_account(&refreshed).unwrap();
            let newer_stored = account::find_account("acc-a").unwrap();
            assert_eq!(newer_stored["access_token"], "FAKE-AT-NEWER");
            let newer_auth = auth_file::build_auth_obj(&newer_stored);
            assert_eq!(newer_auth["accessToken"], "FAKE-AT-NEWER");
            assert_eq!(newer_auth["refreshToken"], "FAKE-RT-NEWER");
            assert_eq!(newer_auth["lastRefreshTime"], newer_marker);
        }
        _ => panic!("Unknown mode"),
    }
}

fn run(mode: &str) {
    let root = std::env::temp_dir().join(format!("wb-switch-auth-test-{}", uuid::Uuid::new_v4()));
    for suffix in ["", "profile/AppData/Roaming", "profile/AppData/Local"] {
        std::fs::create_dir_all(root.join(suffix)).unwrap();
    }
    let result = child(&root, mode).status().unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(result.success(), "Worker mode {mode} failed");
}

#[test]
fn busy_switch_leaves_auth_and_backups_untouched() {
    run("busy");
}

#[test]
fn refresh_commit_cannot_land_between_snapshot_and_export() {
    run("interleave");
}

#[test]
fn export_failure_releases_auth_transaction() {
    run("write-failure");
}

#[test]
fn refresh_waits_and_reloads_credentials_after_export() {
    run("refresh-waits");
}

#[test]
fn concurrent_overwrite_switch_is_blocked_before_any_memory_write() {
    run("overwrite-busy");
}

#[test]
fn local_lock_failure_does_not_mark_a_healthy_account_for_relogin() {
    run("lock-unavailable");
}

#[test]
fn switch_backfills_live_credentials_before_writing_auth() {
    run("adopt-live-before-switch");
}

#[test]
fn keepalive_cycle_adopts_live_and_honors_cross_process_cooldown() {
    run("keepalive-adopts-live");
}

#[test]
fn envelope_credentials_skip_refresh_and_clear_legacy_mislabel() {
    run("envelope-mislabel");
}

#[test]
fn keepalive_migrates_legacy_transient_relogin_and_keeps_revoked() {
    run("legacy-relogin-migration");
}

#[test]
fn desktop_snapshot_separates_from_plaintext_credentials() {
    run("desktop-snapshot-separation");
}
