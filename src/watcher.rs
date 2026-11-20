use notify::{Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, Sleep};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherStateEvent {
    pub status: String,
    pub remaining_secs: u64,
    pub total_secs: u64,
    pub last_file: Option<String>,
    pub error: Option<String>,
}

impl Default for WatcherStateEvent {
    fn default() -> Self {
        Self {
            status: "disabled".to_string(),
            remaining_secs: 0,
            total_secs: 20,
            last_file: None,
            error: None,
        }
    }
}

#[derive(Debug)]
pub enum WatcherCmd {
    UpdateConfig {
        local_dir: String,
        enabled: bool,
        debounce_secs: u64,
    },
    FsChange {
        file_name: Option<String>,
    },
    SyncStarted,
    SyncFinished,
    SkipPending,
    Shutdown,
}

#[derive(Clone)]
pub struct WatcherController {
    tx: mpsc::UnboundedSender<WatcherCmd>,
}

impl WatcherController {
    pub fn start<F, S>(on_state: S, on_trigger: F) -> Self
    where
        S: Fn(WatcherStateEvent) + Send + Sync + 'static,
        F: Fn() + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let tx_clone = tx.clone();
        let state_cb: Arc<dyn Fn(WatcherStateEvent) + Send + Sync> = Arc::new(on_state);
        tokio::spawn(async move {
            run_coordinator(tx_clone, rx, state_cb, on_trigger).await;
        });
        Self { tx }
    }

    pub fn update_config(&self, local_dir: String, enabled: bool, debounce_secs: u64) {
        let _ = self.tx.send(WatcherCmd::UpdateConfig {
            local_dir,
            enabled,
            debounce_secs: debounce_secs.clamp(3, 600),
        });
    }

    pub fn notify_sync_started(&self) {
        let _ = self.tx.send(WatcherCmd::SyncStarted);
    }

    pub fn notify_sync_finished(&self) {
        let _ = self.tx.send(WatcherCmd::SyncFinished);
    }

    pub fn skip_pending(&self) {
        let _ = self.tx.send(WatcherCmd::SkipPending);
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(WatcherCmd::Shutdown);
    }
}

fn should_react(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    )
}

fn extract_display_name(root: &Path, paths: &[PathBuf]) -> Option<String> {
    let first = paths.first()?;
    if let Ok(rel) = first.strip_prefix(root) {
        let text = rel.to_string_lossy().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    first
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
}

fn create_watcher(
    local_dir: &str,
    tx: mpsc::UnboundedSender<WatcherCmd>,
) -> Result<RecommendedWatcher, String> {
    let root = PathBuf::from(local_dir);
    let root_for_cb = root.clone();
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if should_react(&event.kind) {
                    let file_name = extract_display_name(&root_for_cb, &event.paths);
                    let _ = tx.send(WatcherCmd::FsChange { file_name });
                }
            }
        },
        NotifyConfig::default(),
    )
    .map_err(|e| format!("创建文件夹监听失败: {e}"))?;

    watcher
        .watch(&root, RecursiveMode::Recursive)
        .map_err(|e| format!("无法监听目录 {local_dir}: {e}"))?;

    Ok(watcher)
}

async fn run_coordinator<F>(
    self_tx: mpsc::UnboundedSender<WatcherCmd>,
    mut rx: mpsc::UnboundedReceiver<WatcherCmd>,
    on_state: Arc<dyn Fn(WatcherStateEvent) + Send + Sync>,
    on_trigger: F,
) where
    F: Fn() + Send + Sync + 'static,
{
    let mut local_dir = String::new();
    let mut enabled = false;
    let mut debounce_secs: u64 = 20;
    let mut watcher_handle: Option<RecommendedWatcher> = None;
    let mut watch_error: Option<String> = None;

    let mut is_syncing = false;
    let mut pending_after_sync = false;
    let mut deadline: Option<Instant> = None;
    let mut last_file: Option<String> = None;
    let mut last_emitted_rem: Option<u64> = None;

    let emit_state = |status: &str, rem: u64, total: u64, file: &Option<String>, err: &Option<String>| {
        on_state(WatcherStateEvent {
            status: status.to_string(),
            remaining_secs: rem,
            total_secs: total,
            last_file: file.clone(),
            error: err.clone(),
        });
    };

    loop {
        let sleep_fut: std::pin::Pin<Box<Sleep>> = if deadline.is_some() {
            Box::pin(tokio::time::sleep(Duration::from_millis(250)))
        } else {
            Box::pin(tokio::time::sleep(Duration::from_secs(3600)))
        };

        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else { break };
                match cmd {
                    WatcherCmd::Shutdown => {
                        drop(watcher_handle.take());
                        break;
                    }
                    WatcherCmd::UpdateConfig { local_dir: new_dir, enabled: new_enabled, debounce_secs: new_secs } => {
                        let dir_changed = new_dir.trim() != local_dir.trim();
                        local_dir = new_dir.trim().to_string();
                        enabled = new_enabled;
                        debounce_secs = new_secs;
                        watch_error = None;

                        if !enabled || local_dir.is_empty() || !Path::new(&local_dir).is_dir() {
                            drop(watcher_handle.take());
                            deadline = None;
                            pending_after_sync = false;
                            last_emitted_rem = None;
                            if enabled && !local_dir.is_empty() && !Path::new(&local_dir).is_dir() {
                                watch_error = Some("目标文件夹不存在，监听未启动".to_string());
                            }
                            emit_state("disabled", 0, debounce_secs, &None, &watch_error);
                        } else if dir_changed || watcher_handle.is_none() {
                            drop(watcher_handle.take());
                            deadline = None;
                            last_emitted_rem = None;
                            match create_watcher(&local_dir, self_tx.clone()) {
                                Ok(w) => {
                                    watcher_handle = Some(w);
                                    let status = if is_syncing { "syncing" } else { "idle" };
                                    emit_state(status, 0, debounce_secs, &last_file, &None);
                                }
                                Err(e) => {
                                    watch_error = Some(e);
                                    emit_state("disabled", 0, debounce_secs, &None, &watch_error);
                                }
                            }
                        } else if let Some(d) = deadline {
                            let rem = d.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000) as u64;
                            let clamped = rem.min(debounce_secs);
                            deadline = Some(Instant::now() + Duration::from_secs(clamped));
                            last_emitted_rem = Some(clamped);
                            emit_state("counting", clamped, debounce_secs, &last_file, &None);
                        } else {
                            let status = if is_syncing { "syncing" } else { "idle" };
                            emit_state(status, 0, debounce_secs, &last_file, &None);
                        }
                    }
                    WatcherCmd::FsChange { file_name } => {
                        if !enabled || watcher_handle.is_none() {
                            continue;
                        }
                        if file_name.is_some() {
                            last_file = file_name;
                        }
                        if is_syncing {
                            pending_after_sync = true;
                            emit_state("syncing", 0, debounce_secs, &last_file, &None);
                        } else {
                            deadline = Some(Instant::now() + Duration::from_secs(debounce_secs));
                            last_emitted_rem = Some(debounce_secs);
                            emit_state("counting", debounce_secs, debounce_secs, &last_file, &None);
                        }
                    }
                    WatcherCmd::SyncStarted => {
                        is_syncing = true;
                        deadline = None;
                        last_emitted_rem = None;
                        emit_state("syncing", 0, debounce_secs, &last_file, &None);
                    }
                    WatcherCmd::SyncFinished => {
                        is_syncing = false;
                        if pending_after_sync && enabled && watcher_handle.is_some() {
                            pending_after_sync = false;
                            deadline = Some(Instant::now() + Duration::from_secs(debounce_secs));
                            last_emitted_rem = Some(debounce_secs);
                            emit_state("counting", debounce_secs, debounce_secs, &last_file, &None);
                        } else {
                            pending_after_sync = false;
                            last_file = None;
                            let status = if enabled && watcher_handle.is_some() { "idle" } else { "disabled" };
                            emit_state(status, 0, debounce_secs, &None, &watch_error);
                        }
                    }
                    WatcherCmd::SkipPending => {
                        deadline = None;
                        pending_after_sync = false;
                        last_emitted_rem = None;
                        last_file = None;
                        let status = if enabled && watcher_handle.is_some() {
                            if is_syncing { "syncing" } else { "idle" }
                        } else {
                            "disabled"
                        };
                        emit_state(status, 0, debounce_secs, &None, &watch_error);
                    }
                }
            }
            _ = sleep_fut => {
                if let Some(d) = deadline {
                    let now = Instant::now();
                    if now >= d {
                        deadline = None;
                        last_emitted_rem = None;
                        is_syncing = true;
                        emit_state("syncing", 0, debounce_secs, &last_file, &None);
                        on_trigger();
                    } else {
                        let rem = d.saturating_duration_since(now).as_millis().div_ceil(1000) as u64;
                        let rem = rem.max(1).min(debounce_secs);
                        if last_emitted_rem != Some(rem) {
                            last_emitted_rem = Some(rem);
                            emit_state("counting", rem, debounce_secs, &last_file, &None);
                        }
                    }
                }
            }
        }
    }
}
