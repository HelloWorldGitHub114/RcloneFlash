use notify::{
    event::ModifyKind, Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// 单个同步目录内超过此变动文件数时直接回退整目录同步，避免临时清单过大。
const MAX_TARGETED_FILES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderChangeBatch {
    pub folder_id: String,
    /// 仅当本次变更全部为明确存在的少量新增/修改普通文件时为 Some(相对路径列表)；
    /// 遇到删除、重命名、目录事件、事件溢出或超出上限时为 None（自动回退整目录全量同步）。
    pub only_rel_paths: Option<Vec<String>>,
}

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
    /// 仅监听并触发指定一级子目录内的变更；为空表示监听整个目录。
    pub include_subdirs: Vec<String>,
}

fn matches_include_subdirs(
    include_subdirs: &[String],
    relative: &Path,
    path_is_dir: bool,
    is_remove_or_rename: bool,
) -> bool {
    if include_subdirs.is_empty() {
        return true;
    }
    let mut comps = relative.components().filter_map(|c| match c {
        std::path::Component::Normal(os) => Some(os.to_string_lossy()),
        _ => None,
    });
    let Some(first) = comps.next() else {
        // 启用子目录白名单时，忽略根目录自身的伴随修改事件，防止排除目录变动误唤醒同步。
        return false;
    };
    let first_matches = include_subdirs.iter().any(|allowed| {
        if cfg!(windows) {
            allowed.to_lowercase() == first.to_lowercase()
        } else {
            allowed == first.as_ref()
        }
    });
    if !first_matches {
        return false;
    }
    if comps.next().is_some() {
        true
    } else {
        path_is_dir || is_remove_or_rename
    }
}

enum WatcherCmd {
    UpdateConfig {
        folders: Vec<WatchedFolder>,
        enabled: bool,
        debounce_secs: u64,
        generation: u64,
        clear_pending: bool,
    },
    FsChange {
        kind: EventKind,
        paths: Vec<PathBuf>,
        need_rescan: bool,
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
        F: Fn(Vec<String>) + Send + Sync + 'static,
    {
        Self::start_detailed(on_state, move |batches, _gen| {
            on_trigger(batches.into_iter().map(|b| b.folder_id).collect());
        })
    }

    pub fn start_versioned<F, S>(on_state: S, on_trigger: F) -> Self
    where
        S: Fn(WatcherStateEvent) + Send + Sync + 'static,
        F: Fn(Vec<String>, u64) + Send + Sync + 'static,
    {
        Self::start_detailed(on_state, move |batches, gen| {
            on_trigger(batches.into_iter().map(|b| b.folder_id).collect(), gen);
        })
    }

    pub fn start_detailed<F, S>(on_state: S, on_trigger: F) -> Self
    where
        S: Fn(WatcherStateEvent) + Send + Sync + 'static,
        F: Fn(Vec<FolderChangeBatch>, u64) + Send + Sync + 'static,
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
        self.update_config_versioned(folders, enabled, debounce_secs, 0, false);
    }

    pub fn update_config_versioned(
        &self,
        folders: Vec<WatchedFolder>,
        enabled: bool,
        debounce_secs: u64,
        generation: u64,
        clear_pending: bool,
    ) {
        let _ = self.tx.send(WatcherCmd::UpdateConfig {
            folders,
            enabled,
            debounce_secs: debounce_secs.clamp(3, 600),
            generation,
            clear_pending,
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
                let need_rescan = event.need_rescan();
                if need_rescan || should_react(&event.kind) {
                    let _ = tx.send(WatcherCmd::FsChange {
                        kind: event.kind,
                        paths: event.paths,
                        need_rescan,
                    });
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

#[derive(Debug, Clone)]
enum FolderDirty {
    /// 仅收到父目录时间戳伴随修改事件（Windows 新建子文件常伴随发出）；若同批收到具体文件则升级为 Targeted，否则到期走全量。
    DirTouchOnly,
    /// 本批均为明确存在的少量新增/修改普通文件（<= MAX_TARGETED_FILES）。
    Targeted(BTreeSet<String>),
    /// 发生删除、重命名、新建目录、事件溢出或文件超限，强制整目录全量同步。
    Full,
}

type DirtyMap = BTreeMap<String, FolderDirty>;

enum DirtySignal {
    File(String),
    DirTouch,
    Full,
}

fn record_dirty_change(map: &mut DirtyMap, folder_id: &str, signal: DirtySignal) {
    match (map.get_mut(folder_id), signal) {
        (Some(FolderDirty::Full), _) => {}
        (_, DirtySignal::Full) => {
            map.insert(folder_id.to_string(), FolderDirty::Full);
        }
        (Some(FolderDirty::Targeted(set)), DirtySignal::File(file)) => {
            set.insert(file);
            if set.len() > MAX_TARGETED_FILES {
                map.insert(folder_id.to_string(), FolderDirty::Full);
            }
        }
        (Some(FolderDirty::Targeted(_)), DirtySignal::DirTouch) => {
            // 已有具体文件改动，忽略 Windows 对父目录发出的伴随 mtime 修改事件，不误降级为全量。
        }
        (Some(FolderDirty::DirTouchOnly), DirtySignal::File(file))
        | (None, DirtySignal::File(file)) => {
            let mut set = BTreeSet::new();
            set.insert(file);
            map.insert(folder_id.to_string(), FolderDirty::Targeted(set));
        }
        (Some(FolderDirty::DirTouchOnly), DirtySignal::DirTouch) => {}
        (None, DirtySignal::DirTouch) => {
            map.insert(folder_id.to_string(), FolderDirty::DirTouchOnly);
        }
    }
}

fn merge_dirty_maps(dst: &mut DirtyMap, src: &mut DirtyMap) {
    for (folder_id, val) in std::mem::take(src) {
        match val {
            FolderDirty::Full => {
                dst.insert(folder_id, FolderDirty::Full);
            }
            FolderDirty::DirTouchOnly => {
                record_dirty_change(dst, &folder_id, DirtySignal::DirTouch);
            }
            FolderDirty::Targeted(files) => {
                for f in files {
                    record_dirty_change(dst, &folder_id, DirtySignal::File(f));
                }
            }
        }
    }
}

fn finalize_change_batches(dirty: DirtyMap, watched: &[WatchedFolder]) -> Vec<FolderChangeBatch> {
    dirty
        .into_iter()
        .map(|(folder_id, state)| {
            let only_rel_paths = match state {
                FolderDirty::Full | FolderDirty::DirTouchOnly => None,
                FolderDirty::Targeted(files) if files.is_empty() => None,
                FolderDirty::Targeted(files) => {
                    // 触发前最后复核：若防抖期间有文件被删除或移动，立即回退全量同步，绝不漏删。
                    let root = watched
                        .iter()
                        .find(|w| w.id == folder_id)
                        .map(|w| PathBuf::from(&w.local_dir));
                    match root {
                        Some(r)
                            if files.iter().all(|rel| {
                                let p = r.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                                p.is_file()
                            }) =>
                        {
                            Some(files.into_iter().collect())
                        }
                        _ => None,
                    }
                }
            };
            FolderChangeBatch {
                folder_id,
                only_rel_paths,
            }
        })
        .collect()
}

async fn run_coordinator<F>(
    self_tx: mpsc::UnboundedSender<WatcherCmd>,
    mut rx: mpsc::UnboundedReceiver<WatcherCmd>,
    on_state: Arc<dyn Fn(WatcherStateEvent) + Send + Sync>,
    on_trigger: F,
) where
    F: Fn(Vec<FolderChangeBatch>, u64) + Send + Sync + 'static,
{
    let mut configured = Vec::new();
    let mut watched = Vec::new();
    let mut debounce_secs: u64 = 20;
    let mut generation: u64 = 0;
    let mut watcher_handle: Option<RecommendedWatcher> = None;
    let mut watch_error: Option<String> = None;

    let mut is_syncing = false;
    let mut dirty_folders: DirtyMap = BTreeMap::new();
    let mut pending_after_sync: DirtyMap = BTreeMap::new();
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
                    WatcherCmd::UpdateConfig {
                        mut folders,
                        enabled,
                        debounce_secs: new_secs,
                        generation: new_gen,
                        clear_pending,
                    } => {
                        debounce_secs = new_secs;
                        generation = new_gen;
                        if !enabled {
                            folders.clear();
                        }
                        if clear_pending {
                            dirty_folders.clear();
                            pending_after_sync.clear();
                            deadline = None;
                            last_emitted_rem = None;
                            last_file = None;
                        }
                        if folders != configured || watch_error.is_some() || clear_pending {
                            drop(watcher_handle.take());
                            configured = folders;
                            if configured.is_empty() {
                                watched.clear();
                                watch_error = None;
                            } else {
                                (watcher_handle, watched, watch_error) =
                                    create_watcher(&configured, self_tx.clone());
                            }
                            let still_watched = |id: &String, _: &mut FolderDirty| {
                                watched.iter().any(|folder| &folder.id == id)
                            };
                            dirty_folders.retain(still_watched);
                            pending_after_sync.retain(still_watched);
                            if dirty_folders.is_empty() {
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
                    WatcherCmd::FsChange { kind, paths, need_rescan } => {
                        let mut matched = false;
                        if need_rescan {
                            for folder in &watched {
                                matched = true;
                                if is_syncing {
                                    record_dirty_change(&mut pending_after_sync, &folder.id, DirtySignal::Full);
                                } else {
                                    record_dirty_change(&mut dirty_folders, &folder.id, DirtySignal::Full);
                                }
                            }
                        }
                        let force_full_event = matches!(
                            kind,
                            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                        );
                        let is_dir_mtime_only = matches!(
                            kind,
                            EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any)
                                | EventKind::Any
                        );
                        for path in paths {
                            // 嵌套目录以最具体的监听根为准，重命名则分别处理两端。
                            let owner = watched.iter().filter_map(|folder| {
                                let root = Path::new(&folder.local_dir);
                                path.strip_prefix(root).ok().map(|relative| (root.components().count(), folder, relative))
                            }).max_by_key(|(depth, _, _)| *depth);
                            let Some((_, folder, relative)) = owner else { continue };
                            if !matches_include_subdirs(
                                &folder.include_subdirs,
                                relative,
                                path.is_dir(),
                                force_full_event,
                            ) {
                                continue;
                            }
                            matched = true;

                            let signal = if !force_full_event
                                && !relative.as_os_str().is_empty()
                                && path.is_file()
                            {
                                DirtySignal::File(relative.to_string_lossy().replace('\\', "/"))
                            } else if is_dir_mtime_only && path.is_dir() {
                                DirtySignal::DirTouch
                            } else {
                                DirtySignal::Full
                            };

                            if is_syncing {
                                record_dirty_change(&mut pending_after_sync, &folder.id, signal);
                            } else {
                                record_dirty_change(&mut dirty_folders, &folder.id, signal);
                            }
                            let relative_disp = if relative.as_os_str().is_empty() {
                                ".".into()
                            } else {
                                relative.to_string_lossy()
                            };
                            last_file = Some(if configured.len() > 1 {
                                format!("[{}] {relative_disp}", folder.name)
                            } else {
                                relative_disp.into_owned()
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
                        merge_dirty_maps(&mut pending_after_sync, &mut dirty_folders);
                        deadline = None;
                        last_emitted_rem = None;
                        let status = if watched.is_empty() { "disabled" } else { "syncing" };
                        emit_state(status, 0, debounce_secs, &last_file, &watch_error);
                    }
                    WatcherCmd::SyncFinished => {
                        is_syncing = false;
                        if !pending_after_sync.is_empty() && !watched.is_empty() {
                            merge_dirty_maps(&mut dirty_folders, &mut pending_after_sync);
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
                        let batches = finalize_change_batches(std::mem::take(&mut dirty_folders), &watched);
                        on_trigger(batches, generation);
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
