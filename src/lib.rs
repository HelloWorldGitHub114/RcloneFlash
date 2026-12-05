pub mod backup;
pub mod config;
pub mod dpapi;
pub mod rcd;
pub mod rclone;
pub mod single_instance;
pub mod sync_engine;
pub mod tray;
pub mod watcher;

use crate::backup::{
    build_import_preview, export_config_to_file, generate_session_id,
    generate_transfer_passphrase as gen_passphrase, probe_directory, read_and_open_backup_file,
    ApplyImportRequest, BackupPayload, DirProbeResult, ExportRequest, ExportSummary,
    ImportApplySummary, ImportPreview,
};
use crate::config::{
    build_recovery_guide_text, generate_random_secret, get_autostart_enabled, resolve_data_dir,
    set_autostart_enabled, AppConfig, CloudTarget, SyncRecord,
};
use crate::rclone::{
    authorize_rclone_provider_with_path, browse_cloud_dir, import_rclone_conf_file_with_path,
    load_rclone_providers_with_path, probe_rclone_info, test_target_connection, ActiveJobControl,
    CloudArea, CloudItemRef, RcloneBinaryInfo, RcloneProviderInfo, RemoteFileItem,
    SyncProgressEvent, TestConnectionResult,
};
use crate::single_instance::{acquire_or_signal, AcquireResult};
use crate::sync_engine::{EngineEvent, SyncCoordinator};
use crate::tray::{
    apply_sharp_win32_window_icons, load_tauri_window_icon, open_folder_in_explorer,
    set_tray_visible, setup_tray,
};
use crate::watcher::WatcherStateEvent;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

pub const MAIN_WINDOW_LABEL: &str = "main";

#[derive(Debug, Clone, Serialize)]
pub struct InitialStatePayload {
    pub config: AppConfig,
    pub history: Vec<SyncRecord>,
    pub data_dir: String,
    pub is_ready: bool,
    pub is_syncing: bool,
    pub autostart: bool,
    pub rclone_info: RcloneBinaryInfo,
    pub watcher_state: WatcherStateEvent,
    pub progress: Option<SyncProgressEvent>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SaveSettingsPayload {
    pub config: AppConfig,
    pub history: Vec<SyncRecord>,
    pub is_ready: bool,
    pub rclone_info: RcloneBinaryInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncFinishedPayload {
    pub record: SyncRecord,
    pub history: Vec<SyncRecord>,
    pub all_done: bool,
    pub last_sync_epoch_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyImportPayload {
    pub config: AppConfig,
    pub history: Vec<SyncRecord>,
    pub is_ready: bool,
    pub rclone_info: RcloneBinaryInfo,
    pub summary: ImportApplySummary,
}

const IMPORT_SESSION_TTL_SECS: u64 = 900;

struct ImportSession {
    id: String,
    created_at: std::time::Instant,
    payload: BackupPayload,
}

struct AppState {
    coord: Arc<SyncCoordinator>,
    oauth_job_ctrl: Arc<ActiveJobControl>,
    quitting: AtomicBool,
    rebuilding: AtomicBool,
    keep_in_tray: AtomicBool,
    low_memory: AtomicBool,
    is_syncing: AtomicBool,
    last_watcher: AsyncMutex<WatcherStateEvent>,
    last_progress: AsyncMutex<Option<SyncProgressEvent>>,
    import_session: AsyncMutex<Option<ImportSession>>,
}

pub fn build_webview_browser_args(low_memory: bool) -> String {
    let mut args = String::from(
        "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,Translate,OptimizationHints,MediaRouter,CalculateNativeWinOcclusion \
         --renderer-process-limit=1 --js-flags=--max-old-space-size=32",
    );
    if low_memory {
        args.push_str(" --disable-gpu --disable-gpu-compositing");
    }
    args
}

fn ensure_main_window(app: &AppHandle, focus: bool) {
    let state = app.state::<AppState>();
    if let Some(win) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        state.rebuilding.store(false, Ordering::SeqCst);
        let _ = win.unminimize();
        let _ = win.show();
        if focus {
            let _ = win.set_focus();
        }
        return;
    }

    let low_memory = state.low_memory.load(Ordering::SeqCst);
    let wv_dir = state.coord.data_dir.join(if low_memory {
        "webview2-low"
    } else {
        "webview2"
    });
    let _ = std::fs::create_dir_all(&wv_dir);

    let mut builder = WebviewWindowBuilder::new(app, MAIN_WINDOW_LABEL, WebviewUrl::App("index.html".into()))
        .title("RcloneFlash")
        .inner_size(940.0, 690.0)
        .min_inner_size(760.0, 560.0)
        .center()
        .visible(true)
        .additional_browser_args(&build_webview_browser_args(low_memory))
        .data_directory(wv_dir);

    if let Some(icon) = load_tauri_window_icon() {
        if let Ok(b) = builder.icon(icon) {
            builder = b;
        } else {
            state.rebuilding.store(false, Ordering::SeqCst);
            return;
        }
    }

    if let Ok(win) = builder.build() {
        apply_sharp_win32_window_icons(&win);
        if focus {
            let _ = win.set_focus();
        }
        #[cfg(windows)]
        {
            let _ = win.with_webview(move |wv| {
                if low_memory {
                    use webview2_com::Microsoft::Web::WebView2::Win32::{
                        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL,
                    };
                    use windows_core::Interface;
                    unsafe {
                        if let Ok(core) = wv.controller().CoreWebView2() {
                            if let Ok(wv19) = core.cast::<ICoreWebView2_19>() {
                                let _ = wv19.SetMemoryUsageTargetLevel(
                                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL(1),
                                );
                            }
                        }
                    }
                }
            });
        }
    }
    state.rebuilding.store(false, Ordering::SeqCst);
}

fn trigger_quit(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.quitting.store(true, Ordering::SeqCst);
    state.oauth_job_ctrl.cancel_blocking();
    state.coord.shutdown();
    app.exit(0);
}

#[tauri::command]
async fn get_initial_state(state: State<'_, AppState>) -> Result<InitialStatePayload, String> {
    let cfg = state.coord.config.lock().await.clone();
    let history = crate::config::load_history(&state.coord.data_dir);
    let rclone_info = tokio::task::spawn_blocking({
        let rp = cfg.rclone_path.clone();
        move || probe_rclone_info(&rp)
    })
    .await
    .map_err(|e| format!("探测 rclone 失败: {e}"))?;
    let watcher_state = state.last_watcher.lock().await.clone();
    let progress = state.last_progress.lock().await.clone();

    Ok(InitialStatePayload {
        is_ready: cfg.is_ready(),
        is_syncing: state.is_syncing.load(Ordering::SeqCst),
        autostart: get_autostart_enabled(),
        data_dir: state.coord.data_dir.to_string_lossy().to_string(),
        config: cfg,
        history,
        rclone_info,
        watcher_state,
        progress,
    })
}

#[tauri::command]
async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    config: AppConfig,
) -> Result<SaveSettingsPayload, String> {
    let (saved_cfg, history) = state.coord.persist_settings(config).await?;
    state
        .keep_in_tray
        .store(saved_cfg.minimize_to_tray, Ordering::SeqCst);
    state
        .low_memory
        .store(saved_cfg.webview_low_memory, Ordering::SeqCst);
    set_tray_visible(&app, saved_cfg.minimize_to_tray);

    let rp = saved_cfg.rclone_path.clone();
    let rclone_info = tokio::task::spawn_blocking(move || probe_rclone_info(&rp))
        .await
        .map_err(|e| format!("探测 rclone 失败: {e}"))?;

    Ok(SaveSettingsPayload {
        is_ready: saved_cfg.is_ready(),
        config: saved_cfg,
        history,
        rclone_info,
    })
}

#[tauri::command]
async fn set_autostart(enabled: bool) -> Result<bool, String> {
    set_autostart_enabled(enabled)?;
    Ok(get_autostart_enabled())
}

#[tauri::command]
async fn probe_rclone(custom_path: String) -> Result<RcloneBinaryInfo, String> {
    tokio::task::spawn_blocking(move || probe_rclone_info(&custom_path))
        .await
        .map_err(|e| format!("检测 rclone 失败: {e}"))
}

#[tauri::command]
async fn rebuild_webview_window(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.rebuilding.store(true, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = win.destroy();
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(380)).await;
        let app_for_main = app.clone();
        let app_fallback = app.clone();
        if app
            .run_on_main_thread(move || {
                ensure_main_window(&app_for_main, true);
            })
            .is_err()
        {
            app_fallback
                .state::<AppState>()
                .rebuilding
                .store(false, Ordering::SeqCst);
        }
    });
    Ok(())
}

#[tauri::command]
fn open_local_folder(path: String) -> Result<(), String> {
    open_folder_in_explorer(&path)
}

#[tauri::command]
async fn list_providers(state: State<'_, AppState>) -> Result<Vec<RcloneProviderInfo>, String> {
    let custom_path = state.coord.config.lock().await.rclone_path.clone();
    tokio::task::spawn_blocking(move || load_rclone_providers_with_path(&custom_path))
        .await
        .map_err(|e| format!("加载协议列表失败: {e}"))?
}

#[tauri::command]
async fn test_connection(
    config: AppConfig,
    target: CloudTarget,
) -> Result<TestConnectionResult, String> {
    Ok(test_target_connection(&config, &target).await)
}

#[tauri::command]
async fn authorize_provider(
    state: State<'_, AppState>,
    protocol: String,
) -> Result<String, String> {
    let custom_path = state.coord.config.lock().await.rclone_path.clone();
    authorize_rclone_provider_with_path(&protocol, &custom_path, state.oauth_job_ctrl.clone()).await
}

#[tauri::command]
async fn cancel_authorize(state: State<'_, AppState>) -> Result<(), String> {
    state.oauth_job_ctrl.cancel().await;
    Ok(())
}

#[tauri::command]
async fn import_rclone_conf(
    state: State<'_, AppState>,
    path: String,
) -> Result<Vec<CloudTarget>, String> {
    let custom_path = state.coord.config.lock().await.rclone_path.clone();
    tokio::task::spawn_blocking(move || {
        import_rclone_conf_file_with_path(std::path::Path::new(&path), &custom_path)
    })
    .await
    .map_err(|e| format!("读取配置失败: {e}"))?
}

#[tauri::command]
fn start_sync_all(state: State<'_, AppState>) {
    state
        .coord
        .spawn_batch_sync("手动一键同步".to_string(), None, None, false);
}

#[tauri::command]
fn sync_single_target(state: State<'_, AppState>, target_id: String) {
    state
        .coord
        .spawn_batch_sync("单目标手动同步".to_string(), None, Some(target_id), false);
}

#[tauri::command]
fn sync_single_folder(state: State<'_, AppState>, folder_id: String) {
    state.coord.spawn_batch_sync("单文件夹手动同步".to_string(), Some(vec![folder_id]), None, false);
}

#[tauri::command]
fn run_bisync_now(state: State<'_, AppState>) {
    state
        .coord
        .spawn_batch_sync("手动双向同步".to_string(), None, None, true);
}

#[tauri::command]
async fn cancel_active_job(state: State<'_, AppState>) -> Result<(), String> {
    state.coord.job_ctrl.cancel().await;
    Ok(())
}

#[tauri::command]
fn skip_debounce(state: State<'_, AppState>) {
    state.coord.watcher.skip_pending();
}

#[tauri::command]
fn clear_sync_history(state: State<'_, AppState>) -> Result<Vec<SyncRecord>, String> {
    state.coord.clear_sync_history()
}

#[tauri::command]
async fn browse_cloud_files(
    state: State<'_, AppState>,
    target_id: String,
    area: CloudArea,
    rel_path: Option<String>,
) -> Result<Vec<RemoteFileItem>, String> {
    let cfg = state.coord.config.lock().await.clone();
    let target = cfg
        .targets
        .iter()
        .find(|t| t.id == target_id)
        .cloned()
        .ok_or_else(|| "未找到指定的存储目标".to_string())?;
    browse_cloud_dir(&cfg, &target, area, rel_path.as_deref().unwrap_or_default()).await
}

#[tauri::command]
fn download_cloud_files(
    state: State<'_, AppState>,
    target_id: String,
    area: CloudArea,
    base_rel_path: Option<String>,
    selected_items: Vec<CloudItemRef>,
    target_dir: String,
) {
    state.coord.spawn_cloud_download(
        target_id,
        area,
        base_rel_path.unwrap_or_default(),
        selected_items,
        target_dir,
    );
}

#[tauri::command]
fn upload_storage_files(
    state: State<'_, AppState>,
    target_id: String,
    dest_rel_path: Option<String>,
    local_paths: Vec<String>,
) {
    state
        .coord
        .spawn_storage_upload(target_id, dest_rel_path.unwrap_or_default(), local_paths);
}

#[tauri::command]
async fn create_storage_folder(
    state: State<'_, AppState>,
    target_id: String,
    parent_rel_path: Option<String>,
    folder_name: String,
) -> Result<(), String> {
    state
        .coord
        .create_storage_folder(&target_id, parent_rel_path.as_deref().unwrap_or_default(), &folder_name)
        .await
}

#[tauri::command]
async fn delete_storage_entries(
    state: State<'_, AppState>,
    target_id: String,
    base_rel_path: Option<String>,
    items: Vec<CloudItemRef>,
) -> Result<usize, String> {
    state
        .coord
        .delete_storage_entries(&target_id, base_rel_path.as_deref().unwrap_or_default(), &items)
        .await
}

#[tauri::command]
async fn restore_history_entries(
    state: State<'_, AppState>,
    target_id: String,
    base_rel_path: Option<String>,
    items: Vec<CloudItemRef>,
) -> Result<usize, String> {
    state
        .coord
        .restore_history_entries(&target_id, base_rel_path.as_deref().unwrap_or_default(), &items)
        .await
}

#[tauri::command]
async fn delete_history_entries(
    state: State<'_, AppState>,
    target_id: String,
    base_rel_path: Option<String>,
    items: Vec<CloudItemRef>,
) -> Result<usize, String> {
    state
        .coord
        .delete_history_entries(&target_id, base_rel_path.as_deref().unwrap_or_default(), &items)
        .await
}

#[tauri::command]
fn generate_secret(len: usize) -> String {
    generate_random_secret(len.clamp(8, 64))
}

#[tauri::command]
async fn get_recovery_guide(state: State<'_, AppState>) -> Result<String, String> {
    let cfg = state.coord.config.lock().await.clone();
    Ok(build_recovery_guide_text(&cfg))
}

#[tauri::command]
fn generate_transfer_passphrase(len: usize) -> Result<String, String> {
    gen_passphrase(len)
}

#[tauri::command]
async fn export_config_package(
    state: State<'_, AppState>,
    req: ExportRequest,
) -> Result<ExportSummary, String> {
    // 仅短锁拷贝当前已保存配置，随后在锁外执行 KDF 加密和磁盘写入。
    let cfg = state.coord.config.lock().await.clone();
    tokio::task::spawn_blocking(move || export_config_to_file(&cfg, &req))
        .await
        .map_err(|e| format!("导出配置包任务异常: {e}"))?
}

#[tauri::command]
async fn inspect_config_package(
    state: State<'_, AppState>,
    path: String,
    passphrase: String,
) -> Result<ImportPreview, String> {
    let file_path = std::path::PathBuf::from(path.trim());
    let payload = tokio::task::spawn_blocking(move || {
        let mut pass = zeroize::Zeroizing::new(passphrase);
        let res = read_and_open_backup_file(&file_path, pass.as_str());
        pass.clear();
        res
    })
    .await
    .map_err(|e| format!("解密配置包任务异常: {e}"))??;

    let session_id = generate_session_id()?;
    let current = state.coord.config.lock().await.clone();
    let preview = build_import_preview(session_id.clone(), &payload, &current);

    *state.import_session.lock().await = Some(ImportSession {
        id: session_id,
        created_at: std::time::Instant::now(),
        payload,
    });

    Ok(preview)
}

#[tauri::command]
async fn cancel_import_session(
    state: State<'_, AppState>,
    session_id: Option<String>,
) -> Result<(), String> {
    let mut guard = state.import_session.lock().await;
    if let Some(ref target_id) = session_id {
        if guard.as_ref().is_some_and(|s| &s.id == target_id) {
            *guard = None;
        }
    } else {
        *guard = None;
    }
    Ok(())
}

#[tauri::command]
fn probe_local_dir(path: String) -> DirProbeResult {
    probe_directory(&path, true)
}

/// 列出指定本地目录下的一级子文件夹名称，供「仅同步指定子目录」勾选界面使用。
#[tauri::command]
fn list_local_subdirs(path: String) -> Result<Vec<String>, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let dir = std::path::Path::new(trimmed);
    if !dir.is_absolute() {
        return Err("请先填写本地文件夹的绝对路径".to_string());
    }
    if !dir.is_dir() {
        return Err("当前本地目录不存在或无法访问".to_string());
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("读取本地子目录失败: {e}"))?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let is_dir = entry
            .file_type()
            .map(|ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()))
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            if crate::config::SyncFolder::is_valid_include_subdir(name) {
                names.push(name.to_string());
            }
        }
    }
    names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
    Ok(names)
}

#[tauri::command]
async fn apply_config_import(
    app: AppHandle,
    state: State<'_, AppState>,
    req: ApplyImportRequest,
) -> Result<ApplyImportPayload, String> {
    let payload = {
        let mut guard = state.import_session.lock().await;
        let Some(session) = guard.as_ref() else {
            return Err("导入会话已失效，请重新选择配置包并输入口令".to_string());
        };
        if session.id != req.session_id {
            return Err("导入会话编号不匹配，请重新解析配置包".to_string());
        }
        if session.created_at.elapsed().as_secs() > IMPORT_SESSION_TTL_SECS {
            *guard = None;
            return Err("导入会话已超时，请重新输入口令解析配置包".to_string());
        }
        session.payload.clone()
    };

    let (saved_cfg, summary, history) = state.coord.apply_imported_config(&payload, &req).await?;

    // 配置落盘成功后清理内存中的解密会话。
    {
        let mut guard = state.import_session.lock().await;
        if guard.as_ref().is_some_and(|s| s.id == req.session_id) {
            *guard = None;
        }
    }

    state
        .keep_in_tray
        .store(saved_cfg.minimize_to_tray, Ordering::SeqCst);
    state
        .low_memory
        .store(saved_cfg.webview_low_memory, Ordering::SeqCst);
    set_tray_visible(&app, saved_cfg.minimize_to_tray);

    let rp = saved_cfg.rclone_path.clone();
    let rclone_info = tokio::task::spawn_blocking(move || probe_rclone_info(&rp))
        .await
        .unwrap_or(RcloneBinaryInfo {
            found: false,
            resolved_path: String::new(),
            version: None,
            meets_recommended: false,
            warning: Some("配置已导入，但检测 rclone 失败，请稍后在设置页检查".to_string()),
        });

    Ok(ApplyImportPayload {
        is_ready: saved_cfg.is_ready(),
        config: saved_cfg,
        history,
        rclone_info,
        summary,
    })
}

pub fn run() {
    let start_in_tray = std::env::args().any(|a| a == "--tray" || a == "--silent");
    let data_dir = resolve_data_dir();

    let (engine_tx, mut engine_rx) = mpsc::unbounded_channel::<EngineEvent>();
    let wake_tx = engine_tx.clone();

    let _instance_guard = match acquire_or_signal(&data_dir, move || {
        let _ = wake_tx.send(EngineEvent::WakeWindow);
    }) {
        AcquireResult::Primary(guard) => guard,
        AcquireResult::SecondaryNotified => return,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start tokio runtime");
    let _rt_guard = rt.enter();

    let initial_cfg = crate::config::load_config(&data_dir).unwrap_or_default();
    let coord = SyncCoordinator::new(data_dir, initial_cfg.clone(), engine_tx);
    let tray_visible = initial_cfg.minimize_to_tray || start_in_tray;

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState {
            coord: coord.clone(),
            oauth_job_ctrl: Arc::new(ActiveJobControl::default()),
            quitting: AtomicBool::new(false),
            rebuilding: AtomicBool::new(false),
            keep_in_tray: AtomicBool::new(initial_cfg.minimize_to_tray),
            low_memory: AtomicBool::new(initial_cfg.webview_low_memory),
            is_syncing: AtomicBool::new(false),
            last_watcher: AsyncMutex::new(WatcherStateEvent::default()),
            last_progress: AsyncMutex::new(None),
            import_session: AsyncMutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            get_initial_state,
            save_settings,
            set_autostart,
            probe_rclone,
            rebuild_webview_window,
            open_local_folder,
            list_providers,
            test_connection,
            authorize_provider,
            cancel_authorize,
            import_rclone_conf,
            start_sync_all,
            sync_single_target,
            sync_single_folder,
            run_bisync_now,
            cancel_active_job,
            skip_debounce,
            clear_sync_history,
            browse_cloud_files,
            download_cloud_files,
            upload_storage_files,
            create_storage_folder,
            delete_storage_entries,
            restore_history_entries,
            delete_history_entries,
            generate_secret,
            get_recovery_guide,
            generate_transfer_passphrase,
            export_config_package,
            inspect_config_package,
            cancel_import_session,
            probe_local_dir,
            list_local_subdirs,
            apply_config_import,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();

            setup_tray(
                &handle,
                tray_visible,
                |app_h| {
                    let app_clone = app_h.clone();
                    let _ = app_h.run_on_main_thread(move || {
                        ensure_main_window(&app_clone, true);
                    });
                },
                |app_h| {
                    app_h
                        .state::<AppState>()
                        .coord
                        .spawn_batch_sync("托盘手动同步".to_string(), None, None, false);
                },
                |app_h| {
                    trigger_quit(app_h);
                },
            )?;

            let bridge_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = engine_rx.recv().await {
                    match ev {
                        EngineEvent::SyncStarted => {
                            bridge_handle
                                .state::<AppState>()
                                .is_syncing
                                .store(true, Ordering::SeqCst);
                            let _ = bridge_handle.emit("sync-started", ());
                        }
                        EngineEvent::Progress(prog) => {
                            *bridge_handle.state::<AppState>().last_progress.lock().await =
                                Some(prog.clone());
                            let _ = bridge_handle.emit("sync-progress", prog);
                        }
                        EngineEvent::SyncFinished {
                            record,
                            history,
                            all_done,
                        } => {
                            let state = bridge_handle.state::<AppState>();
                            if all_done {
                                state.is_syncing.store(false, Ordering::SeqCst);
                                *state.last_progress.lock().await = None;
                            }
                            let last_sync_epoch_secs =
                                state.coord.config.lock().await.last_sync_epoch_secs;
                            let _ = bridge_handle.emit(
                                "sync-finished",
                                SyncFinishedPayload {
                                    record,
                                    history,
                                    all_done,
                                    last_sync_epoch_secs,
                                },
                            );
                        }
                        EngineEvent::SyncIdle => {
                            let state = bridge_handle.state::<AppState>();
                            state.is_syncing.store(false, Ordering::SeqCst);
                            *state.last_progress.lock().await = None;
                            let _ = bridge_handle.emit("sync-idle", ());
                        }
                        EngineEvent::WatcherState(ws) => {
                            *bridge_handle.state::<AppState>().last_watcher.lock().await =
                                ws.clone();
                            let _ = bridge_handle.emit("watcher-state", ws);
                        }
                        EngineEvent::WakeWindow => {
                            let app_clone = bridge_handle.clone();
                            let _ = bridge_handle.run_on_main_thread(move || {
                                ensure_main_window(&app_clone, true);
                            });
                        }
                        EngineEvent::TraySync => {
                            bridge_handle
                                .state::<AppState>()
                                .coord
                                .spawn_batch_sync("托盘手动同步".to_string(), None, None, false);
                        }
                        EngineEvent::TrayQuit => {
                            trigger_quit(&bridge_handle);
                        }
                        EngineEvent::ToastError(msg) => {
                            let _ = bridge_handle.emit("app-toast", msg);
                        }
                    }
                }
            });

            coord.trigger_launch_sync_if_needed();

            if !start_in_tray {
                ensure_main_window(&handle, true);
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building RcloneFlash application");

    app.run(|app_handle, event| match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { .. },
            ..
        } if label == MAIN_WINDOW_LABEL => {
            let state = app_handle.state::<AppState>();
            if let Ok(mut guard) = state.import_session.try_lock() {
                *guard = None;
            }
            let keep_in_tray = state.keep_in_tray.load(Ordering::SeqCst);
            if keep_in_tray {
                set_tray_visible(app_handle, true);
                // 先销毁窗口，确保 WebView2 子进程退出。
            } else {
                trigger_quit(app_handle);
            }
        }
        RunEvent::ExitRequested { api, code, .. } => {
            let state = app_handle.state::<AppState>();
            let quitting = state.quitting.load(Ordering::SeqCst);
            let keep_in_tray = state.keep_in_tray.load(Ordering::SeqCst);
            let rebuilding = state.rebuilding.load(Ordering::SeqCst);
            if code.is_none() && !quitting && (keep_in_tray || rebuilding) {
                api.prevent_exit();
            } else if !quitting {
                state.quitting.store(true, Ordering::SeqCst);
                state.oauth_job_ctrl.cancel_blocking();
                state.coord.shutdown();
            }
        }
        _ => {}
    });
}
