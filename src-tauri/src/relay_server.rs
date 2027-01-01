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
            return Err("本地接口尚未运行，请先启动再测试连通".into());
        }
        inner.bound_port.unwrap()
    };
    let svc = { state.inner.lock().await.service.clone() };
    let token = svc.config_snapshot().await.token;
    model_relay::probe_loopback(port, &token).await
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
