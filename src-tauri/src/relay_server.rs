use std::sync::Arc;

use serde_json::Value;
use tauri::Manager;
use wb_switch_core::modules::{config as core_config, model_relay};

struct RelayInner {
    service: Arc<model_relay::RelayService>,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    bound_port: Option<u16>,
    last_error: Option<String>,
}

pub struct RelayServerState {
    inner: tokio::sync::Mutex<RelayInner>,
}

impl RelayServerState {
    pub fn load() -> Self {
        let cfg = model_relay::RelayConfig::load_from(&core_config::store_dir());
        let service = model_relay::RelayService::new(cfg);
        Self {
            inner: tokio::sync::Mutex::new(RelayInner {
                service,
                task: None,
                shutdown_tx: None,
                bound_port: None,
                last_error: None,
            }),
        }
    }
}

fn is_running(inner: &RelayInner) -> bool {
    inner
        .task
        .as_ref()
        .map(|t| !t.inner().is_finished())
        .unwrap_or(false)
        && inner.bound_port.is_some()
}

async fn status_locked(inner: &RelayInner) -> Value {
    inner
        .service
        .status_json(is_running(inner), inner.bound_port, inner.last_error.clone())
        .await
}

async fn stop_locked(inner: &mut RelayInner) {
    if let Some(tx) = inner.shutdown_tx.take() {
        let _ = tx.send(());
    }
    if let Some(mut task) = inner.task.take() {
        if tokio::time::timeout(std::time::Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
    inner.bound_port = None;
}

async fn start_locked(inner: &mut RelayInner) -> Result<(), String> {
    stop_locked(inner).await;
    let cfg = inner.service.config_snapshot().await;
    if !(1024..=65535).contains(&cfg.port) {
        let msg = "端口需在 1024..=65535 之间".to_string();
        inner.last_error = Some(msg.clone());
        return Err(msg);
    }
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", cfg.port)).await {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("绑定本地端口 {} 失败: {}", cfg.port, e);
            inner.last_error = Some(msg.clone());
            return Err(msg);
        }
    };
    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let svc = inner.service.clone();
    let handle = tauri::async_runtime::spawn(async move {
        if let Err(e) =
            model_relay::serve_with_listener(listener, svc, async move { let _ = rx.await; }).await
        {
            eprintln!("[本地接口] 服务退出异常: {}", e);
        }
    });
    inner.shutdown_tx = Some(tx);
    inner.task = Some(handle);
    inner.bound_port = Some(bound_port);
    inner.last_error = None;
    inner.service.refresh_official_catalog_bg();
    Ok(())
}

#[tauri::command]
pub async fn model_relay_get_status(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    Ok(status_locked(&inner).await)
}

#[tauri::command]
pub async fn model_relay_start(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let mut inner = state.inner.lock().await;
    if is_running(&inner) {
        return Ok(status_locked(&inner).await);
    }
    start_locked(&mut inner).await?;
    Ok(status_locked(&inner).await)
}

#[tauri::command]
pub async fn model_relay_stop(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let mut inner = state.inner.lock().await;
    stop_locked(&mut inner).await;
    Ok(status_locked(&inner).await)
}

#[tauri::command]
pub async fn model_relay_rotate_token(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    let mut cfg = inner.service.config_snapshot().await;
    cfg.token = model_relay::generate_relay_token();
    cfg.save_to(&core_config::store_dir())?;
    inner.service.update_config(cfg).await;
    Ok(status_locked(&inner).await)
}

#[tauri::command]
pub async fn model_relay_update_config(
    state: tauri::State<'_, RelayServerState>,
    patch: model_relay::config::RelayConfigPatch,
) -> Result<Value, String> {
    let mut inner = state.inner.lock().await;
    let current = inner.service.config_snapshot().await;
    let merged = current.apply_patch(patch)?;
    let port_changed = inner.bound_port.map(|p| p != merged.port).unwrap_or(false);
    let running = is_running(&inner);
    merged.save_to(&core_config::store_dir())?;
    inner.service.update_config(merged).await;
    if running && port_changed {
        start_locked(&mut inner).await?;
    }
    Ok(status_locked(&inner).await)
}

#[tauri::command]
pub async fn model_relay_test_connection(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let port = {
        let inner = state.inner.lock().await;
        if !is_running(&inner) {
            return Err("接口转换尚未运行，请先启动再测试连通".into());
        }
        inner.bound_port.unwrap()
    };
    let svc = { state.inner.lock().await.service.clone() };
    let token = svc.config_snapshot().await.token;
    model_relay::probe_loopback(port, &token).await
}

async fn overview_json_locked(inner: &RelayInner) -> Result<Value, String> {
    let cfg = inner.service.config_snapshot().await;
    let relay_port = inner.bound_port.unwrap_or(cfg.port);
    let overview =
        model_relay::inspect_models_file(&model_relay::models_json_path(), relay_port)?;
    serde_json::to_value(&overview)
        .map_err(|e| format!("序列化 models.json 总览失败：{e}"))
}

#[tauri::command]
pub async fn model_relay_official_models(
    state: tauri::State<'_, RelayServerState>,
    refresh: Option<bool>,
) -> Result<Value, String> {
    let service = { state.inner.lock().await.service.clone() };
    Ok(service.official_catalog(refresh.unwrap_or(false)).await)
}

#[tauri::command]
pub async fn model_relay_models_file_overview(
    state: tauri::State<'_, RelayServerState>,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    overview_json_locked(&inner).await
}

#[tauri::command]
pub async fn model_relay_models_file_add(
    state: tauri::State<'_, RelayServerState>,
    model_id: String,
    name: Option<String>,
    include_api_key: Option<bool>,
    max_input_tokens: Option<u64>,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    let cfg = inner.service.config_snapshot().await;
    let relay_port = inner.bound_port.unwrap_or(cfg.port);
    let relay_token = cfg.token.clone();
    let trimmed_id = model_id.trim().to_string();
    let meta = inner.service.official_model_meta(&trimmed_id);
    let draft = model_relay::RelayModelDraft {
        id: trimmed_id,
        name,
        include_api_key: include_api_key.unwrap_or(true),
        max_input_tokens,
        max_output_tokens: None,
    };
    let path = model_relay::models_json_path();
    let outcome = model_relay::add_relay_model(
        &path,
        &core_config::backup_dir(),
        &draft,
        relay_port,
        &relay_token,
        meta.as_ref(),
    )?;
    let overview = model_relay::inspect_models_file(&path, relay_port)?;
    let overview_json = serde_json::to_value(&overview)
        .map_err(|e| format!("序列化 models.json 总览失败：{e}"))?;
    Ok(serde_json::json!({
        "backupPath": outcome.backup_path.map(|p| p.to_string_lossy().to_string()),
        "written": {
            "id": outcome.id,
            "url": outcome.url,
            "apiKeyFormat": outcome.api_key_format,
            "action": outcome.action,
            "maxInputTokens": outcome.max_input_tokens,
            "maxOutputTokens": outcome.max_output_tokens,
            "supportsReasoning": outcome.supports_reasoning,
            "onlyReasoning": outcome.only_reasoning,
            "supportsImages": outcome.supports_images,
            "supportsToolCall": outcome.supports_tool_call,
            "reasoningEfforts": outcome.reasoning_efforts,
            "defaultEffort": outcome.default_effort,
        },
        "nextStep": "请新开任务或刷新客户端模型选择器；未生效再重启 WorkBuddy",
        "overview": overview_json,
    }))
}

#[tauri::command]
pub async fn model_relay_models_file_remove(
    state: tauri::State<'_, RelayServerState>,
    model_id: String,
    expected_url: String,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    let cfg = inner.service.config_snapshot().await;
    let relay_port = inner.bound_port.unwrap_or(cfg.port);
    let path = model_relay::models_json_path();
    let outcome = model_relay::remove_relay_model(
        &path,
        &core_config::backup_dir(),
        &model_id,
        &expected_url,
    )?;
    let overview = model_relay::inspect_models_file(&path, relay_port)?;
    let overview_json = serde_json::to_value(&overview)
        .map_err(|e| format!("序列化 models.json 总览失败：{e}"))?;
    Ok(serde_json::json!({
        "backupPath": outcome.backup_path.map(|p| p.to_string_lossy().to_string()),
        "removed": {"id": outcome.id, "url": outcome.url},
        "overview": overview_json,
    }))
}

#[tauri::command]
pub async fn model_relay_models_file_update(
    state: tauri::State<'_, RelayServerState>,
    patch: model_relay::EntrySettingsPatch,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    let cfg = inner.service.config_snapshot().await;
    let relay_port = inner.bound_port.unwrap_or(cfg.port);
    let path = model_relay::models_json_path();
    let outcome =
        model_relay::update_models_file_entry(&path, &core_config::backup_dir(), &patch)?;
    let overview = model_relay::inspect_models_file(&path, relay_port)?;
    let overview_json = serde_json::to_value(&overview)
        .map_err(|e| format!("序列化 models.json 总览失败：{e}"))?;
    Ok(serde_json::json!({
        "backupPath": outcome.backup_path.map(|p| p.to_string_lossy().to_string()),
        "updated": {"id": outcome.id, "url": outcome.url},
        "overview": overview_json,
    }))
}

#[tauri::command]
pub async fn model_relay_models_file_delete(
    state: tauri::State<'_, RelayServerState>,
    model_id: String,
    expected_url: String,
    allow_external: Option<bool>,
) -> Result<Value, String> {
    let inner = state.inner.lock().await;
    let cfg = inner.service.config_snapshot().await;
    let relay_port = inner.bound_port.unwrap_or(cfg.port);
    let path = model_relay::models_json_path();
    let outcome = model_relay::remove_models_file_entry(
        &path,
        &core_config::backup_dir(),
        &model_id,
        &expected_url,
        allow_external.unwrap_or(false),
    )?;
    let overview = model_relay::inspect_models_file(&path, relay_port)?;
    let overview_json = serde_json::to_value(&overview)
        .map_err(|e| format!("序列化 models.json 总览失败：{e}"))?;
    Ok(serde_json::json!({
        "backupPath": outcome.backup_path.map(|p| p.to_string_lossy().to_string()),
        "removed": {"id": outcome.id, "url": outcome.url},
        "overview": overview_json,
    }))
}

pub fn auto_start_if_enabled(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<RelayServerState>();
        let mut inner = state.inner.lock().await;
        let auto = inner.service.config_snapshot().await.auto_start;
        if auto && !is_running(&inner) {
            let _ = start_locked(&mut inner).await;
        }
    });
}

pub fn shutdown_now(app: &tauri::AppHandle) {
    tauri::async_runtime::block_on(async {
        let state = app.state::<RelayServerState>();
        let mut inner = state.inner.lock().await;
        stop_locked(&mut inner).await;
    });
}
