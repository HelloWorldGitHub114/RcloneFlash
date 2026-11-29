use crate::config::{
    append_history, clear_history, load_history, normalize_config, save_config, trim_history,
    AppConfig, CloudTarget, SyncFolder, SyncRecord,
};
use crate::rclone::{
    restore_from_remote_with_progress, run_bisync_with_progress, run_sync_with_progress,
    ActiveJobControl, SyncProgressEvent,
};
use crate::watcher::{WatchedFolder, WatcherController, WatcherStateEvent};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
    pub tx: mpsc::UnboundedSender<EngineEvent>,
}

fn watched_folders(cfg: &AppConfig) -> Vec<WatchedFolder> {
    cfg.folders.iter().filter(|folder| folder.enabled && folder.is_valid()).map(|folder| WatchedFolder {
        id: folder.id.clone(),
        name: folder.name.clone(),
        local_dir: folder.local_dir.clone(),
    }).collect()
}

fn sync_queue<'a>(
    cfg: &'a AppConfig,
    folder_ids: Option<&[String]>,
    single_target_id: Option<&str>,
    force_bisync_only: bool,
) -> Vec<(&'a SyncFolder, &'a CloudTarget, bool)> {
    let mut queue = Vec::new();
    let bisync = cfg.bisync_target().filter(|target| {
        cfg.bisync_enabled && target.enabled && target.is_valid()
    });
    for folder in cfg.folders.iter().filter(|folder| {
        folder.enabled && folder.is_valid() && folder_ids.is_none_or(|ids| ids.contains(&folder.id))
    }) {
        let primary = bisync.filter(|target| folder.matches_target(&target.id));
        if force_bisync_only {
            queue.extend(primary.map(|target| (folder, target, true)));
            continue;
        }
        if single_target_id.is_none() && cfg.bisync_auto {
            queue.extend(primary.map(|target| (folder, target, true)));
        }
        for target in cfg.targets.iter().filter(|target| {
            target.enabled && target.is_valid() && folder.matches_target(&target.id)
                && match single_target_id {
                    Some(id) => target.id == id,
                    None => !cfg.bisync_auto || primary.is_none_or(|item| item.id != target.id),
                }
        }) {
            queue.push((folder, target, false));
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

        let watcher = WatcherController::start(
            move |ev| {
                let _ = state_tx.send(EngineEvent::WatcherState(ev));
            },
            move |changed_ids| {
                if let Some(coord) = trigger_ref.get() {
                    coord.spawn_batch_sync("文件变更自动同步".to_string(), Some(changed_ids), None, false);
                }
            },
        );

        watcher.update_config(
            watched_folders(&initial_cfg),
            initial_cfg.watch_enabled,
            initial_cfg.clamped_debounce_seconds(),
        );

        let coord = Arc::new(Self {
            data_dir,
            config: Mutex::new(initial_cfg),
            persist_lock: Mutex::new(()),
            sync_lock: Arc::new(Mutex::new(())),
            job_ctrl: Arc::new(ActiveJobControl::default()),
            watcher,
            launch_sync_ran: AtomicBool::new(false),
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
                let cfg = sched_coord.config.lock().await.clone();
                if !cfg.is_ready() {
                    continue;
                }
                let interval = cfg.clamped_sync_interval_minutes();
                if is_periodic_sync_due(now_epoch_secs(), cfg.last_sync_epoch_secs, interval) {
                    sched_coord.spawn_batch_sync("定时周期同步".to_string(), None, None, false);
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

        self.watcher.update_config(
            watched_folders(&normalized),
            normalized.watch_enabled,
            normalized.clamped_debounce_seconds(),
        );

        let history = trim_history(&self.data_dir, normalized.clamped_max_history());
        Ok((normalized, history))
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

    pub fn spawn_batch_sync(
        self: &Arc<Self>,
        trigger: String,
        folder_ids: Option<Vec<String>>,
        single_target_id: Option<String>,
        force_bisync_only: bool,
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

            let cfg = me.config.lock().await.clone();
            let queue = sync_queue(&cfg, folder_ids.as_deref(), single_target_id.as_deref(), force_bisync_only);
            if queue.is_empty() || (cfg.crypt_enabled && cfg.crypt_password.is_empty()) {
                let _ = me.tx.send(EngineEvent::SyncIdle);
                me.watcher.notify_sync_finished();
                return;
            }

            let _ = me.tx.send(EngineEvent::SyncStarted);
            me.watcher.notify_sync_started();
            let max_hist = cfg.clamped_max_history();
            let mut any_success = false;
            let on_progress = |event| {
                let _ = me.tx.send(EngineEvent::Progress(event));
            };
            let queue_len = queue.len();
            for (idx, (folder, target, is_bisync)) in queue.into_iter().enumerate() {
                let record = if is_bisync {
                    let reason = if force_bisync_only { trigger.clone() } else { format!("{trigger} · 双向主盘") };
                    run_bisync_with_progress(&cfg, folder, target, &me.data_dir, &reason, me.job_ctrl.clone(), on_progress).await
                } else {
                    run_sync_with_progress(&cfg, folder, target, &trigger, me.job_ctrl.clone(), on_progress).await
                };
                any_success |= record.status == "success";
                let was_cancelled = record.status == "cancelled";
                let history = append_history(&me.data_dir, record.clone(), max_hist)
                    .unwrap_or_else(|_| load_history(&me.data_dir));
                let all_done = idx + 1 == queue_len || was_cancelled;
                if all_done && any_success {
                    me.mark_last_sync_now().await;
                }
                let _ = me.tx.send(EngineEvent::SyncFinished {
                    record,
                    history,
                    all_done,
                });
                if was_cancelled {
                    break;
                }
            }

            me.watcher.notify_sync_finished();
            drop(guard);
        });
    }

    pub fn spawn_restore(self: &Arc<Self>, target_id: String, remote_subdir: String, target_dir: String) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = me.sync_lock.try_lock() else {
                let _ = me.tx.send(EngineEvent::ToastError(
                    "当前已有同步任务正在运行，请等待完成或取消后再启动还原".to_string(),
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
            let record = restore_from_remote_with_progress(
                &cfg,
                &target,
                &remote_subdir,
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

    pub fn flush_and_shutdown_blocking(&self, pending_cfg: Option<AppConfig>) {
        if let Some(cfg) = pending_cfg {
            let normalized = normalize_config(cfg);
            let _ = save_config(&self.data_dir, &normalized);
        }
        self.watcher.shutdown();
        self.job_ctrl.cancel_blocking();
    }

    pub fn shutdown(&self) {
        self.watcher.shutdown();
        self.job_ctrl.cancel_blocking();
    }
}
