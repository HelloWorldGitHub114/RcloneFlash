use notify::{Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFolder {
    pub id: String,
    pub name: String,
    pub local_dir: String,
}

enum WatcherCmd {
    UpdateConfig {
        folders: Vec<WatchedFolder>,
        enabled: bool,
        debounce_secs: u64,
    },
    FsChange(Vec<PathBuf>),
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
        F: Fn(Vec<String>) + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let tx_clone = tx.clone();
        let state_cb: Arc<dyn Fn(WatcherStateEvent) + Send + Sync> = Arc::new(on_state);
        tokio::spawn(async move {
            run_coordinator(tx_clone, rx, state_cb, on_trigger).await;
        });
        Self { tx }
    }

    pub fn update_config(&self, folders: Vec<WatchedFolder>, enabled: bool, debounce_secs: u64) {
        let _ = self.tx.send(WatcherCmd::UpdateConfig {
            folders,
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

fn create_watcher(
    folders: &[WatchedFolder],
    tx: mpsc::UnboundedSender<WatcherCmd>,
) -> (Option<RecommendedWatcher>, Vec<WatchedFolder>, Option<String>) {
    let mut watcher = match RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if should_react(&event.kind) {
                    let _ = tx.send(WatcherCmd::FsChange(event.paths));
                }
            }
        },
        NotifyConfig::default(),
    ) {
        Ok(watcher) => watcher,
        Err(err) => return (None, Vec::new(), Some(format!("创建文件夹监听失败: {err}"))),
    };
    let mut watched = Vec::new();
    let mut errors = Vec::new();
    for folder in folders {
        let root = Path::new(&folder.local_dir);
        if !root.is_dir() {
            errors.push(format!("{}：文件夹不存在", root.display()));
        } else if let Err(err) = watcher.watch(root, RecursiveMode::Recursive) {
            errors.push(format!("{}：{err}", root.display()));
        } else {
            watched.push(folder.clone());
        }
    }
    let watch_error = (!errors.is_empty()).then(|| errors.join("；"));
    ((!watched.is_empty()).then_some(watcher), watched, watch_error)
}

async fn run_coordinator<F>(
    self_tx: mpsc::UnboundedSender<WatcherCmd>,
    mut rx: mpsc::UnboundedReceiver<WatcherCmd>,
    on_state: Arc<dyn Fn(WatcherStateEvent) + Send + Sync>,
    on_trigger: F,
) where
    F: Fn(Vec<String>) + Send + Sync + 'static,
{
    let mut configured = Vec::new();
    let mut watched = Vec::new();
    let mut debounce_secs: u64 = 20;
    let mut watcher_handle: Option<RecommendedWatcher> = None;
    let mut watch_error: Option<String> = None;

    let mut is_syncing = false;
    let mut dirty_folder_ids = BTreeSet::new();
    let mut pending_after_sync_ids = BTreeSet::new();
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
        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else { break };
                match cmd {
                    WatcherCmd::Shutdown => {
                        drop(watcher_handle.take());
                        break;
                    }
                    WatcherCmd::UpdateConfig { mut folders, enabled, debounce_secs: new_secs } => {
                        debounce_secs = new_secs;
                        if !enabled {
                            folders.clear();
                        }
                        if folders != configured || watch_error.is_some() {
                            drop(watcher_handle.take());
                            configured = folders;
                            if configured.is_empty() {
                                watched.clear();
                                watch_error = None;
                            } else {
                                (watcher_handle, watched, watch_error) =
                                    create_watcher(&configured, self_tx.clone());
                            }
                            let still_watched = |id: &String| watched.iter().any(|folder| &folder.id == id);
                            dirty_folder_ids.retain(still_watched);
                            pending_after_sync_ids.retain(still_watched);
                            if dirty_folder_ids.is_empty() {
                                deadline = None;
                                last_emitted_rem = None;
                                last_file = None;
                            }
                        }
                        if let Some(d) = deadline {
                            let rem = d.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000) as u64;
                            let clamped = rem.min(debounce_secs);
                            deadline = Some(Instant::now() + Duration::from_secs(clamped));
                            last_emitted_rem = Some(clamped);
                            emit_state("counting", clamped, debounce_secs, &last_file, &watch_error);
                        } else {
                            let status = if watched.is_empty() { "disabled" } else if is_syncing { "syncing" } else { "idle" };
                            emit_state(status, 0, debounce_secs, &last_file, &watch_error);
                        }
                    }
                    WatcherCmd::FsChange(paths) => {
                        let mut matched = false;
                        for path in paths {
                            // 嵌套目录以最具体的监听根为准，重命名则分别处理两端。
                            let owner = watched.iter().filter_map(|folder| {
                                let root = Path::new(&folder.local_dir);
                                path.strip_prefix(root).ok().map(|relative| (root.components().count(), folder, relative))
                            }).max_by_key(|(depth, _, _)| *depth);
                            let Some((_, folder, relative)) = owner else { continue };
                            matched = true;
                            if is_syncing {
                                pending_after_sync_ids.insert(folder.id.clone());
                            } else {
                                dirty_folder_ids.insert(folder.id.clone());
                            }
                            let relative = if relative.as_os_str().is_empty() { ".".into() } else { relative.to_string_lossy() };
                            last_file = Some(if configured.len() > 1 {
                                format!("[{}] {relative}", folder.name)
                            } else {
                                relative.into_owned()
                            });
                        }
                        if !matched { continue; }
                        if is_syncing {
                            emit_state("syncing", 0, debounce_secs, &last_file, &watch_error);
                        } else {
                            deadline = Some(Instant::now() + Duration::from_secs(debounce_secs));
                            last_emitted_rem = Some(debounce_secs);
                            emit_state("counting", debounce_secs, debounce_secs, &last_file, &watch_error);
                        }
                    }
                    WatcherCmd::SyncStarted => {
                        is_syncing = true;
                        pending_after_sync_ids.append(&mut dirty_folder_ids);
                        deadline = None;
                        last_emitted_rem = None;
                        let status = if watched.is_empty() { "disabled" } else { "syncing" };
                        emit_state(status, 0, debounce_secs, &last_file, &watch_error);
                    }
                    WatcherCmd::SyncFinished => {
                        is_syncing = false;
                        if !pending_after_sync_ids.is_empty() && !watched.is_empty() {
                            dirty_folder_ids.append(&mut pending_after_sync_ids);
                            deadline = Some(Instant::now() + Duration::from_secs(debounce_secs));
                            last_emitted_rem = Some(debounce_secs);
                            emit_state("counting", debounce_secs, debounce_secs, &last_file, &watch_error);
                        } else {
                            last_file = None;
                            let status = if watched.is_empty() { "disabled" } else { "idle" };
                            emit_state(status, 0, debounce_secs, &None, &watch_error);
                        }
                    }
                    WatcherCmd::SkipPending => {
                        if deadline.is_some() {
                            deadline = Some(Instant::now());
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)), if deadline.is_some() => {
                if let Some(d) = deadline {
                    let now = Instant::now();
                    if now >= d {
                        deadline = None;
                        last_emitted_rem = None;
                        is_syncing = true;
                        emit_state("syncing", 0, debounce_secs, &last_file, &watch_error);
                        on_trigger(std::mem::take(&mut dirty_folder_ids).into_iter().collect());
                    } else {
                        let rem = d.saturating_duration_since(now).as_millis().div_ceil(1000) as u64;
                        let rem = rem.max(1).min(debounce_secs);
                        if last_emitted_rem != Some(rem) {
                            last_emitted_rem = Some(rem);
                            emit_state("counting", rem, debounce_secs, &last_file, &watch_error);
                        }
                    }
                }
            }
        }
    }
}
