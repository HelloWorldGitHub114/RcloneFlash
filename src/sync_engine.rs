use crate::backup::{build_imported_config, ApplyImportRequest, BackupPayload, ImportApplySummary};
use crate::config::{
    append_history, clear_history, load_history, normalize_config, save_config, trim_history,
    AppConfig, CloudTarget, SyncFolder, SyncRecord,
};
use crate::rclone::{
    create_storage_dir, delete_history_items_with_progress, delete_storage_items_with_progress,
    download_cloud_items_with_progress, prune_storage_history_for_target,
    restore_history_items_with_progress, run_bisync_with_progress,
    run_sync_with_progress_filtered, upload_to_storage_with_progress, ActiveJobControl, CloudArea,
    CloudItemRef, SyncProgressEvent,
};
use crate::watcher::{FolderChangeBatch, WatchedFolder, WatcherController, WatcherStateEvent};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex};

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_periodic_sync_due(now_secs: u64, last_secs: u64, interval_minutes: u64) -> bool {
    if interval_minutes == 0 {
        return false;
    }
    let interval_secs = interval_minutes.saturating_mul(60);
    now_secs.saturating_sub(last_secs) >= interval_secs
}

/// 定时同步失败后的退避时长（秒），防止 429/503 限流或断网时每 15 秒死循环狂刷接口。
pub fn compute_periodic_backoff_secs(fail_streak: u32, rate_limited: bool) -> u64 {
    if rate_limited {
        match fail_streak {
            0 | 1 => 600, // 10 分钟
            2 => 1200,    // 20 分钟
            _ => 1800,    // 30 分钟
        }
    } else {
        match fail_streak {
            0 | 1 => 120, // 2 分钟
            2 => 300,     // 5 分钟
            3 => 600,     // 10 分钟
            _ => 1800,    // 30 分钟
        }
    }
}

fn is_rate_limit_record(record: &SyncRecord) -> bool {
    if record.status == "success" || record.status == "cancelled" {
        return false;
    }
    let hay = format!(
        "{} {}",
        record.summary,
        record.error_detail.as_deref().unwrap_or("")
    )
    .to_lowercase();
    hay.contains("429")
        || hay.contains("503")
        || hay.contains("too many requests")
        || hay.contains("频率受限")
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    SyncStarted,
    Progress(SyncProgressEvent),
    SyncFinished {
        record: SyncRecord,
        history: Vec<SyncRecord>,
        all_done: bool,
    },
    SyncIdle,
    WatcherState(WatcherStateEvent),
    ToastError(String),
    WakeWindow,
    TraySync,
    TrayQuit,
}

pub struct SyncCoordinator {
    pub data_dir: PathBuf,
    pub config: Mutex<AppConfig>,
    pub persist_lock: Mutex<()>,
    pub sync_lock: Arc<Mutex<()>>,
    pub job_ctrl: Arc<ActiveJobControl>,
    pub watcher: WatcherController,
    pub launch_sync_ran: AtomicBool,
    pub config_generation: AtomicU64,
    pub periodic_baseline_epoch: AtomicU64,
    pub periodic_next_allowed_epoch: AtomicU64,
    pub periodic_fail_streak: AtomicU32,
    pub tx: mpsc::UnboundedSender<EngineEvent>,
}

fn watched_folders(cfg: &AppConfig) -> Vec<WatchedFolder> {
    cfg.folders
        .iter()
        .filter(|folder| folder.enabled && folder.is_valid() && !folder.is_download_only())
        .map(|folder| {
            let (filter_mode, filter_rules) = folder.effective_filter();
            WatchedFolder {
                id: folder.id.clone(),
                name: folder.name.clone(),
                local_dir: folder.local_dir.clone(),
                filter_mode,
                filter_rules,
            }
        })
        .collect()
}

pub fn build_sync_queue<'a>(
    cfg: &'a AppConfig,
    folder_ids: Option<&[String]>,
    single_target_id: Option<&str>,
    force_bisync_only: bool,
) -> Vec<(&'a SyncFolder, &'a CloudTarget, bool)> {
    let mut queue = Vec::new();
    for folder in cfg.folders.iter().filter(|folder| {
        folder.enabled && folder.is_valid() && folder_ids.is_none_or(|ids| ids.contains(&folder.id))
    }) {
        match folder.sync_direction {
            crate::config::FolderSyncDirection::Download => {
                if force_bisync_only {
                    continue;
                }
                if let Some(target) = cfg.targets.iter().find(|t| {
                    t.enabled
                        && t.is_valid()
                        && folder.matches_target(&t.id)
                        && single_target_id.is_none_or(|id| t.id == id)
                }) {
                    queue.push((folder, target, false));
                }
            }
            crate::config::FolderSyncDirection::Bisync => {
                // 1. 先与唯一双向主盘执行双向对账同步
                if let Some(primary) = folder
                    .bisync_target_id
                    .as_deref()
                    .and_then(|bid| cfg.targets.iter().find(|t| t.id == bid && t.enabled && t.is_valid()))
                {
                    if single_target_id.is_none_or(|id| primary.id == id) {
                        queue.push((folder, primary, true));
                    }
                }
                if force_bisync_only {
                    continue;
                }
                // 2. 再按需把最新本地状态单向冷备到额外勾选的辅助目标
                for target in cfg.targets.iter().filter(|t| {
                    t.enabled
                        && t.is_valid()
                        && folder.bisync_target_id.as_deref() != Some(t.id.as_str())
                        && folder.target_ids.iter().any(|id| id == &t.id)
                        && single_target_id.is_none_or(|id| t.id == id)
                }) {
                    queue.push((folder, target, false));
                }
            }
            crate::config::FolderSyncDirection::Upload => {
                if force_bisync_only {
                    continue;
                }
                for target in cfg.targets.iter().filter(|t| {
                    t.enabled
                        && t.is_valid()
                        && folder.matches_target(&t.id)
                        && single_target_id.is_none_or(|id| t.id == id)
                }) {
                    queue.push((folder, target, false));
                }
            }
        }
    }
    queue
}

impl SyncCoordinator {
    pub fn new(
        data_dir: PathBuf,
        initial_cfg: AppConfig,
        tx: mpsc::UnboundedSender<EngineEvent>,
    ) -> Arc<Self> {
        let initial_cfg = normalize_config(initial_cfg);
        let state_tx = tx.clone();
        let watcher_ref: Arc<std::sync::OnceLock<Arc<SyncCoordinator>>> =
            Arc::new(std::sync::OnceLock::new());
        let trigger_ref = watcher_ref.clone();

        let watcher = WatcherController::start_detailed(
            move |ev| {
                let _ = state_tx.send(EngineEvent::WatcherState(ev));
            },
            move |batches: Vec<FolderChangeBatch>, generation| {
                if let Some(coord) = trigger_ref.get() {
                    let changed_ids: Vec<String> = batches.iter().map(|b| b.folder_id.clone()).collect();
                    let change_map: HashMap<String, Option<Vec<String>>> = batches
                        .into_iter()
                        .map(|b| (b.folder_id, b.only_rel_paths))
                        .collect();
                    coord.spawn_batch_sync_with_changes(
                        "文件变更自动同步".to_string(),
                        Some(changed_ids),
                        Some(change_map),
                        None,
                        false,
                        Some(generation),
                    );
                }
            },
        );

        watcher.update_config_versioned(
            watched_folders(&initial_cfg),
            initial_cfg.watch_enabled,
            initial_cfg.clamped_debounce_seconds(),
            1,
            false,
        );

        let coord = Arc::new(Self {
            data_dir,
            config: Mutex::new(initial_cfg),
            persist_lock: Mutex::new(()),
            sync_lock: Arc::new(Mutex::new(())),
            job_ctrl: Arc::new(ActiveJobControl::default()),
            watcher,
            launch_sync_ran: AtomicBool::new(false),
            config_generation: AtomicU64::new(1),
            periodic_baseline_epoch: AtomicU64::new(0),
            periodic_next_allowed_epoch: AtomicU64::new(0),
            periodic_fail_streak: AtomicU32::new(0),
            tx,
        });
        let _ = watcher_ref.set(coord.clone());

        let sched_coord = coord.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if sched_coord.sync_lock.try_lock().is_err() {
                    continue;
                }
                let now = now_epoch_secs();
                if now < sched_coord.periodic_next_allowed_epoch.load(Ordering::SeqCst) {
                    continue;
                }
                let cfg = sched_coord.config.lock().await.clone();
                if !cfg.is_ready() {
                    continue;
                }
                let interval = cfg.clamped_sync_interval_minutes();
                let baseline = sched_coord.periodic_baseline_epoch.load(Ordering::SeqCst);
                let effective_last = cfg.last_sync_epoch_secs.max(baseline);
                if is_periodic_sync_due(now, effective_last, interval) {
                    let generation = sched_coord.config_generation.load(Ordering::SeqCst);
                    sched_coord.spawn_batch_sync_with_gen(
                        "定时周期同步".to_string(),
                        None,
                        None,
                        false,
                        Some(generation),
                    );
                }
            }
        });

        coord
    }

    pub fn load_initial_sync(&self) -> (AppConfig, Vec<SyncRecord>) {
        let cfg = crate::config::load_config(&self.data_dir).unwrap_or_default();
        let history = load_history(&self.data_dir);
        (cfg, history)
    }

    pub fn clear_sync_history(&self) -> Result<Vec<SyncRecord>, String> {
        clear_history(&self.data_dir)?;
        Ok(Vec::new())
    }

    async fn mark_last_sync_now(&self) {
        let _persist_guard = self.persist_lock.lock().await;
        let now = now_epoch_secs();
        let mut guard = self.config.lock().await;
        guard.last_sync_epoch_secs = now;
        let _ = save_config(&self.data_dir, &guard);
    }

    pub async fn persist_settings(
        &self,
        new_config: AppConfig,
    ) -> Result<(AppConfig, Vec<SyncRecord>), String> {
        let _persist_guard = self.persist_lock.lock().await;
        let mut normalized = normalize_config(new_config);
        {
            let guard = self.config.lock().await;
            if guard.last_sync_epoch_secs > normalized.last_sync_epoch_secs {
                normalized.last_sync_epoch_secs = guard.last_sync_epoch_secs;
            }
        }
        if normalized.sync_interval_minutes > 0 && normalized.last_sync_epoch_secs == 0 {
            normalized.last_sync_epoch_secs = now_epoch_secs();
        }
        save_config(&self.data_dir, &normalized)?;
        *self.config.lock().await = normalized.clone();
        let next_gen = self.config_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.periodic_fail_streak.store(0, Ordering::SeqCst);
        self.periodic_next_allowed_epoch.store(0, Ordering::SeqCst);

        self.watcher.update_config_versioned(
            watched_folders(&normalized),
            normalized.watch_enabled,
            normalized.clamped_debounce_seconds(),
            next_gen,
            false,
        );

        let history = trim_history(&self.data_dir, normalized.clamped_max_history());
        Ok((normalized, history))
    }

    /// 在无同步任务运行时原子应用导入配置：重置监听排队与定时基线，不截断本机已有历史记录。
    pub async fn apply_imported_config(
        &self,
        payload: &BackupPayload,
        req: &ApplyImportRequest,
    ) -> Result<(AppConfig, ImportApplySummary, Vec<SyncRecord>), String> {
        let Ok(_sync_guard) = self.sync_lock.try_lock() else {
            return Err("当前正在执行同步或还原任务，请等待完成后再导入配置".to_string());
        };
        let _persist_guard = self.persist_lock.lock().await;
        let current = self.config.lock().await.clone();
        let built = build_imported_config(&current, payload, req)?;
        save_config(&self.data_dir, &built.config)?;
        *self.config.lock().await = built.config.clone();

        let next_gen = self.config_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // 刷新定时调度基准时间，避免导入较大/较小的同步间隔后在 15 秒轮询时立即拉起同步。
        self.periodic_baseline_epoch
            .store(now_epoch_secs(), Ordering::SeqCst);
        self.periodic_fail_streak.store(0, Ordering::SeqCst);
        self.periodic_next_allowed_epoch.store(0, Ordering::SeqCst);

        self.watcher.update_config_versioned(
            watched_folders(&built.config),
            built.config.watch_enabled,
            built.config.clamped_debounce_seconds(),
            next_gen,
            true,
        );

        let history = load_history(&self.data_dir);
        Ok((built.config, built.summary, history))
    }

    pub fn trigger_launch_sync_if_needed(self: &Arc<Self>) {
        if self.launch_sync_ran.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let cfg = me.config.lock().await.clone();
            if !cfg.is_ready() {
                return;
            }
            if cfg.auto_sync_on_launch {
                me.spawn_batch_sync("软件启动自动同步".to_string(), None, None, false);
            } else {
                let interval = cfg.clamped_sync_interval_minutes();
                if is_periodic_sync_due(now_epoch_secs(), cfg.last_sync_epoch_secs, interval) {
                    me.spawn_batch_sync("定时到期补漏同步".to_string(), None, None, false);
                }
            }
        });
    }

    /// 同步执行一轮批量同步并等待全部完成，返回本轮所有 SyncRecord（供 CLI 与 IPC 调用复用同一把锁与广播通道）。
    pub async fn run_batch_sync_and_wait(
        self: &Arc<Self>,
        trigger: String,
        folder_ids: Option<Vec<String>>,
        single_target_id: Option<String>,
        force_bisync_only: bool,
    ) -> Result<Vec<SyncRecord>, String> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Err("当前已有同步或云盘传输任务正在执行，请稍后再试".to_string());
        };
        let cfg = self.config.lock().await.clone();
        if cfg.crypt_enabled && cfg.crypt_password.is_empty() {
            return Err("已开启端到端加密但尚未设置加密主密码，请先在软件设置中配置主密码".to_string());
        }
        let queue = build_sync_queue(
            &cfg,
            folder_ids.as_deref(),
            single_target_id.as_deref(),
            force_bisync_only,
        );
        if queue.is_empty() {
            return Err("没有匹配且已启用的文件夹与存储目标可执行同步".to_string());
        }

        let _ = self.tx.send(EngineEvent::SyncStarted);
        self.watcher.notify_sync_started();
        let max_hist = cfg.clamped_max_history();
        let mut records = Vec::with_capacity(queue.len());
        let mut any_success = false;
        let mut rate_limited_targets: HashSet<String> = HashSet::new();
        let tx = &self.tx;
        let on_progress = |event| {
            let _ = tx.send(EngineEvent::Progress(event));
        };

        for idx in 0..queue.len() {
            let (folder, target, is_bisync) = queue[idx];
            if rate_limited_targets.contains(&target.id) {
                continue;
            }
            let record = if is_bisync {
                let reason = if force_bisync_only {
                    trigger.clone()
                } else {
                    format!("{trigger} · 双向主盘")
                };
                run_bisync_with_progress(
                    &cfg,
                    folder,
                    target,
                    &self.data_dir,
                    &reason,
                    self.job_ctrl.clone(),
                    on_progress,
                )
                .await
            } else {
                run_sync_with_progress_filtered(
                    &cfg,
                    folder,
                    target,
                    &trigger,
                    None,
                    self.job_ctrl.clone(),
                    on_progress,
                )
                .await
            };
            any_success |= record.status == "success";
            let was_cancelled = record.status == "cancelled";
            if is_rate_limit_record(&record) {
                rate_limited_targets.insert(target.id.clone());
            }
            let history = append_history(&self.data_dir, record.clone(), max_hist)
                .unwrap_or_else(|_| load_history(&self.data_dir));
            let has_more_runnable = !was_cancelled
                && queue[idx + 1..]
                    .iter()
                    .any(|(_, next_t, _)| !rate_limited_targets.contains(&next_t.id));
            let all_done = !has_more_runnable;
            if all_done && any_success && !was_cancelled {
                self.periodic_fail_streak.store(0, Ordering::SeqCst);
                self.periodic_next_allowed_epoch.store(0, Ordering::SeqCst);
                self.mark_last_sync_now().await;
            }
            let _ = self.tx.send(EngineEvent::SyncFinished {
                record: record.clone(),
                history,
                all_done,
            });
            records.push(record);
            if all_done {
                break;
            }
        }

        self.watcher.notify_sync_finished();
        Ok(records)
    }

    pub fn spawn_batch_sync(
        self: &Arc<Self>,
        trigger: String,
        folder_ids: Option<Vec<String>>,
        single_target_id: Option<String>,
        force_bisync_only: bool,
    ) {
        self.spawn_batch_sync_with_gen(trigger, folder_ids, single_target_id, force_bisync_only, None);
    }

    pub fn spawn_batch_sync_with_gen(
        self: &Arc<Self>,
        trigger: String,
        folder_ids: Option<Vec<String>>,
        single_target_id: Option<String>,
        force_bisync_only: bool,
        expected_generation: Option<u64>,
    ) {
        self.spawn_batch_sync_with_changes(
            trigger,
            folder_ids,
            None,
            single_target_id,
            force_bisync_only,
            expected_generation,
        );
    }

    pub fn spawn_batch_sync_with_changes(
        self: &Arc<Self>,
        trigger: String,
        folder_ids: Option<Vec<String>>,
        folder_changes: Option<HashMap<String, Option<Vec<String>>>>,
        single_target_id: Option<String>,
        force_bisync_only: bool,
        expected_generation: Option<u64>,
    ) {
        let me = self.clone();
        tokio::spawn(async move {
            // 文件事件已从防抖队列取出，遇到同时启动的任务时等它完成。
            let guard = if folder_ids.is_some() {
                me.sync_lock.lock().await
            } else if let Ok(guard) = me.sync_lock.try_lock() {
                guard
            } else {
                return;
            };

            // 若等待锁期间发生了配置变更（例如导入配置包），丢弃过期的自动触发任务。
            if let Some(expected) = expected_generation {
                if me.config_generation.load(Ordering::SeqCst) != expected {
                    let _ = me.tx.send(EngineEvent::SyncIdle);
                    me.watcher.notify_sync_finished();
                    return;
                }
            }

            let cfg = me.config.lock().await.clone();
            let queue = build_sync_queue(&cfg, folder_ids.as_deref(), single_target_id.as_deref(), force_bisync_only);
            if queue.is_empty() || (cfg.crypt_enabled && cfg.crypt_password.is_empty()) {
                let _ = me.tx.send(EngineEvent::SyncIdle);
                me.watcher.notify_sync_finished();
                return;
            }

            let _ = me.tx.send(EngineEvent::SyncStarted);
            me.watcher.notify_sync_started();
            let max_hist = cfg.clamped_max_history();
            let mut any_success = false;
            let mut any_error = false;
            let mut any_rate_limited = false;
            let mut batch_cancelled = false;
            let mut rate_limited_targets: HashSet<String> = HashSet::new();
            let on_progress = |event| {
                let _ = me.tx.send(EngineEvent::Progress(event));
            };
            for idx in 0..queue.len() {
                let (folder, target, is_bisync) = queue[idx];
                // 同一目标已触发 429/503 限流时，本批次跳过该目标其余文件夹，避免继续顶爆配额。
                if rate_limited_targets.contains(&target.id) {
                    continue;
                }
                // 双向同步刚合并完远端改动，辅助冷备目标走完整差量核对以确保远端拉回的新文件也被备份。
                let only_paths = if folder.is_bisync() {
                    None
                } else {
                    folder_changes
                        .as_ref()
                        .and_then(|m| m.get(&folder.id))
                        .and_then(|opt| opt.as_deref())
                };
                let record = if is_bisync {
                    let reason = if force_bisync_only { trigger.clone() } else { format!("{trigger} · 双向主盘") };
                    run_bisync_with_progress(&cfg, folder, target, &me.data_dir, &reason, me.job_ctrl.clone(), on_progress).await
                } else {
                    run_sync_with_progress_filtered(&cfg, folder, target, &trigger, only_paths, me.job_ctrl.clone(), on_progress).await
                };
                any_success |= record.status == "success";
                let was_cancelled = record.status == "cancelled";
                batch_cancelled |= was_cancelled;
                if record.status != "success" && !was_cancelled {
                    any_error = true;
                }
                if is_rate_limit_record(&record) {
                    any_rate_limited = true;
                    rate_limited_targets.insert(target.id.clone());
                }
                let history = append_history(&me.data_dir, record.clone(), max_hist)
                    .unwrap_or_else(|_| load_history(&me.data_dir));
                let has_more_runnable = !was_cancelled
                    && queue[idx + 1..]
                        .iter()
                        .any(|(_, next_t, _)| !rate_limited_targets.contains(&next_t.id));
                let all_done = !has_more_runnable;
                if all_done && !batch_cancelled {
                    if any_success && !any_rate_limited {
                        me.periodic_fail_streak.store(0, Ordering::SeqCst);
                        me.periodic_next_allowed_epoch.store(0, Ordering::SeqCst);
                        me.mark_last_sync_now().await;
                    } else if any_rate_limited || any_error {
                        if any_success {
                            me.mark_last_sync_now().await;
                        }
                        let streak = me.periodic_fail_streak.fetch_add(1, Ordering::SeqCst) + 1;
                        let wait_secs = compute_periodic_backoff_secs(streak, any_rate_limited);
                        me.periodic_next_allowed_epoch
                            .store(now_epoch_secs().saturating_add(wait_secs), Ordering::SeqCst);
                        if any_rate_limited {
                            let mins = wait_secs / 60;
                            let _ = me.tx.send(EngineEvent::ToastError(format!(
                                "云端触发请求频率限制（429/503），自动定时同步已退避暂停 {mins} 分钟；若使用坚果云等限流网盘，建议将定时周期设为 0（关闭）或 30 分钟以上，日常靠文件变更监听同步。"
                            )));
                        }
                    }
                }
                let _ = me.tx.send(EngineEvent::SyncFinished {
                    record,
                    history,
                    all_done,
                });
                if all_done {
                    break;
                }
            }

            me.watcher.notify_sync_finished();
            drop(guard);
        });
    }

    pub fn spawn_cloud_download(
        self: &Arc<Self>,
        target_id: String,
        area: CloudArea,
        base_rel_path: String,
        selected_items: Vec<CloudItemRef>,
        target_dir: String,
    ) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = me.sync_lock.try_lock() else {
                let _ = me.tx.send(EngineEvent::ToastError(
                    "当前已有传输任务正在运行，请等待完成或取消后再启动下载".to_string(),
                ));
                return;
            };
            let cfg = me.config.lock().await.clone();
            let Some(target) = cfg.targets.iter().find(|t| t.id == target_id).cloned() else {
                let _ = me.tx.send(EngineEvent::SyncIdle);
                return;
            };
            let _ = me.tx.send(EngineEvent::SyncStarted);
            me.watcher.notify_sync_started();
            let max_hist = cfg.clamped_max_history();
            let tx_prog = &me.tx;
            let record = download_cloud_items_with_progress(
                &cfg,
                &target,
                area,
                &base_rel_path,
                &selected_items,
                &target_dir,
                me.job_ctrl.clone(),
                |ev| {
                    let _ = tx_prog.send(EngineEvent::Progress(ev));
                },
            )
            .await;
            let history = append_history(&me.data_dir, record.clone(), max_hist)
                .unwrap_or_else(|_| load_history(&me.data_dir));
            let _ = me.tx.send(EngineEvent::SyncFinished {
                record,
                history,
                all_done: true,
            });
            me.watcher.notify_sync_finished();
        });
    }

    pub fn spawn_storage_upload(
        self: &Arc<Self>,
        target_id: String,
        dest_rel_path: String,
        local_paths: Vec<String>,
    ) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = me.sync_lock.try_lock() else {
                let _ = me.tx.send(EngineEvent::ToastError(
                    "当前已有传输任务正在运行，请等待完成或取消后再上传".to_string(),
                ));
                return;
            };
            let cfg = me.config.lock().await.clone();
            let Some(target) = cfg.targets.iter().find(|t| t.id == target_id).cloned() else {
                let _ = me.tx.send(EngineEvent::SyncIdle);
                return;
            };
            let _ = me.tx.send(EngineEvent::SyncStarted);
            me.watcher.notify_sync_started();
            let max_hist = cfg.clamped_max_history();
            let tx_prog = &me.tx;
            let record = upload_to_storage_with_progress(
                &cfg,
                &target,
                &dest_rel_path,
                &local_paths,
                me.job_ctrl.clone(),
                |ev| {
                    let _ = tx_prog.send(EngineEvent::Progress(ev));
                },
            )
            .await;
            let history = append_history(&me.data_dir, record.clone(), max_hist)
                .unwrap_or_else(|_| load_history(&me.data_dir));
            let _ = me.tx.send(EngineEvent::SyncFinished {
                record,
                history,
                all_done: true,
            });
            me.watcher.notify_sync_finished();
        });
    }

    pub async fn create_storage_folder(
        &self,
        target_id: &str,
        parent_rel_path: &str,
        folder_name: &str,
    ) -> Result<(), String> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Err("当前正在执行传输任务，请等待完成后再新建文件夹".to_string());
        };
        let cfg = self.config.lock().await.clone();
        let target = cfg
            .targets
            .iter()
            .find(|t| t.id == target_id)
            .cloned()
            .ok_or_else(|| "未找到指定的存储目标".to_string())?;
        create_storage_dir(&cfg, &target, parent_rel_path, folder_name).await
    }

    pub async fn delete_storage_entries(
        &self,
        target_id: &str,
        base_rel_path: &str,
        items: &[CloudItemRef],
    ) -> Result<usize, String> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Err("当前正在执行传输任务，请等待完成后再删除".to_string());
        };
        let cfg = self.config.lock().await.clone();
        let target = cfg
            .targets
            .iter()
            .find(|t| t.id == target_id)
            .cloned()
            .ok_or_else(|| "未找到指定的存储目标".to_string())?;
        let _ = self.tx.send(EngineEvent::SyncStarted);
        let tx_prog = &self.tx;
        let res = delete_storage_items_with_progress(
            &cfg,
            &target,
            base_rel_path,
            items,
            Some(self.job_ctrl.clone()),
            false,
            |ev| {
                let _ = tx_prog.send(EngineEvent::Progress(ev));
            },
        )
        .await;
        let _ = self.tx.send(EngineEvent::SyncIdle);
        // 回收站超期/超版本裁剪在后台异步执行，不再阻塞界面等待。
        if res.is_ok() && target.history_enabled {
            tokio::spawn(prune_storage_history_for_target(cfg, target));
        }
        res
    }

    pub async fn restore_history_entries(
        &self,
        target_id: &str,
        base_rel_path: &str,
        items: &[CloudItemRef],
    ) -> Result<usize, String> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Err("当前正在执行传输任务，请等待完成后再还原".to_string());
        };
        let cfg = self.config.lock().await.clone();
        let target = cfg
            .targets
            .iter()
            .find(|t| t.id == target_id)
            .cloned()
            .ok_or_else(|| "未找到指定的存储目标".to_string())?;
        let _ = self.tx.send(EngineEvent::SyncStarted);
        let tx_prog = &self.tx;
        let res = restore_history_items_with_progress(
            &cfg,
            &target,
            base_rel_path,
            items,
            Some(self.job_ctrl.clone()),
            |ev| {
                let _ = tx_prog.send(EngineEvent::Progress(ev));
            },
        )
        .await;
        let _ = self.tx.send(EngineEvent::SyncIdle);
        res
    }

    pub async fn delete_history_entries(
        &self,
        target_id: &str,
        base_rel_path: &str,
        items: &[CloudItemRef],
    ) -> Result<usize, String> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Err("当前正在执行传输任务，请等待完成后再删除".to_string());
        };
        let cfg = self.config.lock().await.clone();
        let target = cfg
            .targets
            .iter()
            .find(|t| t.id == target_id)
            .cloned()
            .ok_or_else(|| "未找到指定的存储目标".to_string())?;
        let _ = self.tx.send(EngineEvent::SyncStarted);
        let tx_prog = &self.tx;
        let res = delete_history_items_with_progress(
            &cfg,
            &target,
            base_rel_path,
            items,
            Some(self.job_ctrl.clone()),
            |ev| {
                let _ = tx_prog.send(EngineEvent::Progress(ev));
            },
        )
        .await;
        let _ = self.tx.send(EngineEvent::SyncIdle);
        res
    }

    pub fn flush_and_shutdown_blocking(&self, pending_cfg: Option<AppConfig>) {
        if let Some(cfg) = pending_cfg {
            let normalized = normalize_config(cfg);
            let _ = save_config(&self.data_dir, &normalized);
        }
        self.watcher.shutdown();
        self.job_ctrl.cancel_blocking();
        crate::rcd::shutdown_rcd_blocking();
    }

    pub fn shutdown(&self) {
        self.watcher.shutdown();
        self.job_ctrl.cancel_blocking();
    }
}
