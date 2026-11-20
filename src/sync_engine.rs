use crate::config::{
    append_history, clear_history, load_history, normalize_config, save_config, trim_history,
    AppConfig, CloudTarget, SyncRecord,
};
use crate::rclone::{
    restore_from_remote_with_progress, run_bisync_with_progress, run_sync_with_progress,
    ActiveJobControl, SyncProgressEvent,
};
use crate::watcher::{WatcherController, WatcherStateEvent};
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

impl SyncCoordinator {
    pub fn new(
        data_dir: PathBuf,
        initial_cfg: AppConfig,
        tx: mpsc::UnboundedSender<EngineEvent>,
    ) -> Arc<Self> {
        let state_tx = tx.clone();
        let watcher_ref: Arc<std::sync::OnceLock<Arc<SyncCoordinator>>> =
            Arc::new(std::sync::OnceLock::new());
        let trigger_ref = watcher_ref.clone();

        let watcher = WatcherController::start(
            move |ev| {
                let _ = state_tx.send(EngineEvent::WatcherState(ev));
            },
            move || {
                if let Some(coord) = trigger_ref.get() {
                    coord.spawn_batch_sync("文件变更自动同步".to_string(), None, false);
                }
            },
        );

        watcher.update_config(
            initial_cfg.local_dir.clone(),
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
                    sched_coord.spawn_batch_sync("定时周期同步".to_string(), None, false);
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
            normalized.local_dir.clone(),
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
                me.spawn_batch_sync("软件启动自动同步".to_string(), None, false);
            } else {
                let interval = cfg.clamped_sync_interval_minutes();
                if is_periodic_sync_due(now_epoch_secs(), cfg.last_sync_epoch_secs, interval) {
                    me.spawn_batch_sync("定时到期补漏同步".to_string(), None, false);
                }
            }
        });
    }

    pub fn spawn_batch_sync(
        self: &Arc<Self>,
        trigger: String,
        single_target_id: Option<String>,
        force_bisync_only: bool,
    ) {
        let me = self.clone();
        tokio::spawn(async move {
            let Ok(_guard) = me.sync_lock.try_lock() else {
                return;
            };

            let cfg = me.config.lock().await.clone();
            if !cfg.is_ready() {
                let _ = me.tx.send(EngineEvent::SyncIdle);
                me.watcher.notify_sync_finished();
                return;
            }

            let _ = me.tx.send(EngineEvent::SyncStarted);
            me.watcher.notify_sync_started();
            let max_hist = cfg.clamped_max_history();
            let tx_prog = &me.tx;

            let mut handled_bisync_id: Option<String> = None;

            if force_bisync_only {
                let mut sent_all_done = false;
                if let Some(target) = cfg.bisync_target() {
                    if target.is_valid() {
                        let record = run_bisync_with_progress(
                            &cfg,
                            target,
                            &me.data_dir,
                            &trigger,
                            me.job_ctrl.clone(),
                            |ev| {
                                let _ = tx_prog.send(EngineEvent::Progress(ev));
                            },
                        )
                        .await;
                        let ok_sync = record.status == "success";
                        let history = append_history(&me.data_dir, record.clone(), max_hist)
                            .unwrap_or_else(|_| load_history(&me.data_dir));
                        if ok_sync {
                            me.mark_last_sync_now().await;
                        }
                        let _ = me.tx.send(EngineEvent::SyncFinished {
                            record,
                            history,
                            all_done: true,
                        });
                        sent_all_done = true;
                    }
                }
                if !sent_all_done {
                    let _ = me.tx.send(EngineEvent::SyncIdle);
                }
                me.watcher.notify_sync_finished();
                return;
            }

            if let Some(ref tid) = single_target_id {
                let mut sent_all_done = false;
                if let Some(target) = cfg.targets.iter().find(|t| &t.id == tid && t.is_valid()) {
                    let record = run_sync_with_progress(
                        &cfg,
                        target,
                        &trigger,
                        me.job_ctrl.clone(),
                        |ev| {
                            let _ = tx_prog.send(EngineEvent::Progress(ev));
                        },
                    )
                    .await;
                    let ok_sync = record.status == "success";
                    let history = append_history(&me.data_dir, record.clone(), max_hist)
                        .unwrap_or_else(|_| load_history(&me.data_dir));
                    if ok_sync {
                        me.mark_last_sync_now().await;
                    }
                    let _ = me.tx.send(EngineEvent::SyncFinished {
                        record,
                        history,
                        all_done: true,
                    });
                    sent_all_done = true;
                }
                if !sent_all_done {
                    let _ = me.tx.send(EngineEvent::SyncIdle);
                }
                me.watcher.notify_sync_finished();
                return;
            }

            let mut any_success = false;
            let mut sent_all_done = false;
            if cfg.bisync_enabled && cfg.bisync_auto {
                if let Some(target) = cfg.bisync_target() {
                    if target.is_valid() {
                        handled_bisync_id = Some(target.id.clone());
                        let record = run_bisync_with_progress(
                            &cfg,
                            target,
                            &me.data_dir,
                            &format!("{trigger} · 双向主盘"),
                            me.job_ctrl.clone(),
                            |ev| {
                                let _ = tx_prog.send(EngineEvent::Progress(ev));
                            },
                        )
                        .await;
                        any_success |= record.status == "success";
                        let was_cancelled = record.status == "cancelled";
                        let history = append_history(&me.data_dir, record.clone(), max_hist)
                            .unwrap_or_else(|_| load_history(&me.data_dir));
                        let has_more_targets = !was_cancelled
                            && cfg.targets.iter().any(|t| {
                                t.enabled
                                    && t.is_valid()
                                    && handled_bisync_id.as_deref() != Some(&t.id)
                            });
                        sent_all_done = !has_more_targets;
                        if sent_all_done && any_success {
                            me.mark_last_sync_now().await;
                        }
                        let _ = me.tx.send(EngineEvent::SyncFinished {
                            record,
                            history,
                            all_done: sent_all_done,
                        });
                        if was_cancelled {
                            me.watcher.notify_sync_finished();
                            return;
                        }
                    }
                }
            }

            let queue: Vec<CloudTarget> = cfg
                .targets
                .iter()
                .filter(|t| {
                    t.enabled && t.is_valid() && handled_bisync_id.as_deref() != Some(&t.id)
                })
                .cloned()
                .collect();

            if queue.is_empty() {
                if !sent_all_done {
                    let _ = me.tx.send(EngineEvent::SyncIdle);
                }
                me.watcher.notify_sync_finished();
                return;
            }

            for (idx, target) in queue.iter().enumerate() {
                let is_last = idx + 1 == queue.len();
                let record = run_sync_with_progress(
                    &cfg,
                    target,
                    &trigger,
                    me.job_ctrl.clone(),
                    |ev| {
                        let _ = tx_prog.send(EngineEvent::Progress(ev));
                    },
                )
                .await;
                any_success |= record.status == "success";
                let was_cancelled = record.status == "cancelled";
                let history = append_history(&me.data_dir, record.clone(), max_hist)
                    .unwrap_or_else(|_| load_history(&me.data_dir));
                let all_done = is_last || was_cancelled;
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
        });
    }

    pub fn spawn_restore(self: &Arc<Self>, target_id: String, target_dir: String) {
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
