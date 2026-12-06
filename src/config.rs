use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use crate::dpapi;

#[cfg(windows)]
const CONFIG_FILENAME: &str = "config.vault";
#[cfg(not(windows))]
const CONFIG_FILENAME: &str = "config.json";
const HISTORY_FILENAME: &str = "history.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudTarget {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub protocol: String,
    pub remote_dir: String,
    /// 本地删除文件时是否同步移除云端 sync/ 中对应文件（关闭则仅上传新增与修改）。
    pub sync_deletions: bool,
    /// 是否将覆盖或删除的旧文件移入云端 history/（回收站）。
    pub history_enabled: bool,
    /// 回收站保留天数上限（0 表示无上限）。
    pub history_retention_days: u64,
    /// 单文件旧版本保留条数上限（0 表示无上限）。
    pub history_max_versions: u32,
    /// 同时传输文件并发数（对应 rclone --transfers，默认 2，范围 1-32）。
    pub transfers: u32,
    /// 同时比对文件并发数（对应 rclone --checkers，默认 4，范围 1-64）。
    pub checkers: u32,
    pub options: BTreeMap<String, String>,
}

impl Default for CloudTarget {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "新建存储目标".to_string(),
            enabled: true,
            protocol: "webdav".to_string(),
            remote_dir: "RcloneFlash".to_string(),
            sync_deletions: true,
            history_enabled: false,
            history_retention_days: 30,
            history_max_versions: 0,
            transfers: 2,
            checkers: 4,
            options: BTreeMap::new(),
        }
    }
}

impl CloudTarget {
    pub fn opt(&self, key: &str) -> &str {
        self.options.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn clamped_retention_days(&self) -> u64 {
        if self.history_retention_days == 0 {
            0
        } else {
            self.history_retention_days.clamp(1, 3650)
        }
    }

    pub fn clamped_max_versions(&self) -> u32 {
        if self.history_max_versions == 0 {
            0
        } else {
            self.history_max_versions.clamp(1, 500)
        }
    }

    pub fn clamped_transfers(&self) -> u32 {
        if self.transfers == 0 {
            2
        } else {
            self.transfers.clamp(1, 32)
        }
    }

    pub fn clamped_checkers(&self) -> u32 {
        if self.checkers == 0 {
            4
        } else {
            self.checkers.clamp(1, 64)
        }
    }

    pub fn behavior_label(&self) -> &'static str {
        match (self.sync_deletions, self.history_enabled) {
            (true, false) => "镜像同步",
            (true, true) => "同步 + 回收站",
            (false, false) => "仅上传不删",
            (false, true) => "仅上传 + 旧版本",
        }
    }

    pub fn is_valid(&self) -> bool {
        let proto = self.protocol.trim();
        if proto.is_empty() {
            return false;
        }
        match proto {
            "local" => !self.remote_dir.trim().is_empty(),
            "webdav" => !self.opt("url").trim().is_empty(),
            "s3" => !self.remote_dir.trim().is_empty(),
            "sftp" | "ftp" => !self.opt("host").trim().is_empty(),
            _ => !self.options.is_empty() || !self.remote_dir.trim().is_empty(),
        }
    }

    pub fn sanitized_remote_dir(&self) -> String {
        let proto = self.protocol.trim();
        if proto == "local" {
            let norm = self.remote_dir.trim().replace('\\', "/");
            if norm == "/" {
                return "/".to_string();
            }
            let bytes = norm.as_bytes();
            if bytes.len() == 3 && bytes[1] == b':' && bytes[2] == b'/' {
                return norm;
            }
            return norm.trim_end_matches('/').to_string();
        }
        let norm = self.remote_dir.trim().replace('\\', "/");
        if matches!(proto, "sftp" | "ftp") && norm.starts_with('/') {
            let trimmed = norm.trim_end_matches('/').to_string();
            return if trimmed.is_empty() { "/".to_string() } else { trimmed };
        }
        let trimmed = norm.trim_matches('/').to_string();
        if trimmed.is_empty() {
            "RcloneFlash".to_string()
        } else {
            trimmed
        }
    }

    pub fn formatted_destination(&self) -> String {
        let dir = {
            let t = self.remote_dir.trim();
            if t.is_empty() { "RcloneFlash" } else { t }
        };
        if self.protocol == "webdav" {
            let url = self.opt("url").trim();
            if let Some(after_scheme) = url.split("://").nth(1) {
                let host = after_scheme.split('/').next().unwrap_or("");
                if !host.is_empty() {
                    return format!("{host} · /{dir}");
                }
            }
            return if url.is_empty() {
                format!("webdav · /{dir}")
            } else {
                format!("{url} · /{dir}")
            };
        }
        if self.protocol == "sftp" || self.protocol == "ftp" {
            let host = self.opt("host").trim();
            return if host.is_empty() {
                format!("{} · /{dir}", self.protocol)
            } else {
                format!("{host} · /{dir}")
            };
        }
        if self.protocol == "local" {
            return dir.to_string();
        }
        format!("{} · {dir}", self.protocol)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FolderFilterMode {
    #[default]
    All,
    Include,
    Exclude,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FolderSyncDirection {
    #[default]
    Upload,
    Bisync,
    Download,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SyncFolder {
    pub id: String,
    pub name: String,
    pub local_dir: String,
    pub remote_subdir: String,
    pub enabled: bool,
    /// Upload 模式下：空表示全部已启用目标，非空表示仅同步指定目标；
    /// Bisync 模式下：可选的额外单向冷备目标列表（不含双向主盘自身）；
    /// Download 模式下：恒为空。
    pub target_ids: Vec<String>,
    /// 同步内容范围模式：全部（all）、白名单仅同步（include）、黑名单排除（exclude）。
    #[serde(default)]
    pub filter_mode: FolderFilterMode,
    /// 多层相对路径规则（目录以 `/` 结尾如 `src/cache/`，文件不带 `/` 如 `config.db`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_rules: Vec<String>,
    /// 同步方向：upload（本地→云端）、bisync（本地⇄主盘双向，可附带其他盘冷备）或 download（仅从单盘云端→本地）。
    #[serde(default)]
    pub sync_direction: FolderSyncDirection,
    /// 当 sync_direction == bisync 时指定的唯一双向主盘目标 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bisync_target_id: Option<String>,
    /// 当 sync_direction == download 时指定唯一来源存储目标 ID，避免多目标互相覆盖本地目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_source_target_id: Option<String>,
    /// 单向拉取时是否严格镜像删除本地独有文件（默认 false，只拉取新增与较新文件，不删本地）。
    #[serde(default)]
    pub pull_delete_local: bool,
    /// 兼容旧版配置的一级子目录白名单；normalize_config 时会自动迁移到 filter_mode + filter_rules。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_subdirs: Vec<String>,
}

impl Default for SyncFolder {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            local_dir: String::new(),
            remote_subdir: String::new(),
            enabled: true,
            target_ids: Vec::new(),
            filter_mode: FolderFilterMode::All,
            filter_rules: Vec::new(),
            sync_direction: FolderSyncDirection::Upload,
            bisync_target_id: None,
            pull_source_target_id: None,
            pull_delete_local: false,
            include_subdirs: Vec::new(),
        }
    }
}

impl SyncFolder {
    pub fn is_valid(&self) -> bool {
        Path::new(self.local_dir.trim()).is_absolute() && !self.sanitized_remote_subdir().is_empty()
    }

    pub fn is_download_only(&self) -> bool {
        self.sync_direction == FolderSyncDirection::Download
    }

    pub fn is_bisync(&self) -> bool {
        self.sync_direction == FolderSyncDirection::Bisync
    }

    pub fn matches_target(&self, target_id: &str) -> bool {
        match self.sync_direction {
            FolderSyncDirection::Download => {
                self.pull_source_target_id.as_deref() == Some(target_id)
            }
            FolderSyncDirection::Bisync => {
                self.bisync_target_id.as_deref() == Some(target_id)
                    || self.target_ids.iter().any(|id| id == target_id)
            }
            FolderSyncDirection::Upload => {
                self.target_ids.is_empty() || self.target_ids.iter().any(|id| id == target_id)
            }
        }
    }

    pub fn is_valid_include_subdir(raw: &str) -> bool {
        !raw.is_empty()
            && raw != "."
            && raw != ".."
            && !raw.contains('/')
            && !raw.contains('\\')
            && !raw.chars().any(|c| c.is_control())
    }

    /// 规范化单条多层相对路径规则：目录规则以 `/` 结尾，文件规则无尾部 `/`。
    pub fn normalize_filter_rule(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return None;
        }
        let slash_norm = trimmed.replace('\\', "/");
        let is_dir = slash_norm.ends_with('/');
        let body = slash_norm.trim_matches('/');
        if body.is_empty() {
            return None;
        }
        let mut segs = Vec::new();
        for seg in body.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return None;
            }
            segs.push(seg);
        }
        let mut out = segs.join("/");
        if is_dir {
            out.push('/');
        }
        Some(out)
    }

    pub fn normalized_include_subdirs(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for raw in &self.include_subdirs {
            if !Self::is_valid_include_subdir(raw) {
                continue;
            }
            let dedup_key = if cfg!(windows) {
                raw.to_lowercase()
            } else {
                raw.clone()
            };
            if seen.insert(dedup_key) {
                out.push(raw.clone());
            }
        }
        out
    }

    pub fn normalize_rule_list(rules: &[String]) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for raw in rules {
            let Some(clean) = Self::normalize_filter_rule(raw) else {
                continue;
            };
            let dedup_key = if cfg!(windows) {
                clean.to_lowercase()
            } else {
                clean.clone()
            };
            if seen.insert(dedup_key) {
                out.push(clean);
            }
        }
        out
    }

    /// 返回当前生效的过滤模式与规范化规则（自动兼容尚未迁移的旧版 include_subdirs）。
    pub fn effective_filter(&self) -> (FolderFilterMode, Vec<String>) {
        if self.filter_mode != FolderFilterMode::All {
            let rules = Self::normalize_rule_list(&self.filter_rules);
            if rules.is_empty() {
                (FolderFilterMode::All, Vec::new())
            } else {
                (self.filter_mode, rules)
            }
        } else if !self.include_subdirs.is_empty() {
            let rules: Vec<String> = self
                .normalized_include_subdirs()
                .into_iter()
                .map(|sub| format!("{sub}/"))
                .collect();
            if rules.is_empty() {
                (FolderFilterMode::All, Vec::new())
            } else {
                (FolderFilterMode::Include, rules)
            }
        } else {
            (FolderFilterMode::All, Vec::new())
        }
    }

    /// 统一的相对路径匹配逻辑，供文件监听与增量过滤共同复用。
    pub fn matches_filter_parts(
        mode: FolderFilterMode,
        rules: &[String],
        relative: &str,
        path_is_dir: bool,
        is_remove_or_rename: bool,
    ) -> bool {
        if mode == FolderFilterMode::All || rules.is_empty() {
            return true;
        }
        let clean = relative.replace('\\', "/");
        let rel = clean.trim_matches('/');
        if rel.is_empty() {
            // 启用任何过滤规则时忽略根目录自身的伴随修改事件，避免排除目录变动误唤醒同步。
            return false;
        }
        let rel_cmp = if cfg!(windows) {
            rel.to_lowercase()
        } else {
            rel.to_string()
        };

        let hits_rule = |rule: &str, require_dir_for_exact_dir: bool| -> bool {
            let rule_cmp = if cfg!(windows) {
                rule.to_lowercase()
            } else {
                rule.to_string()
            };
            if let Some(dir_prefix) = rule_cmp.strip_suffix('/') {
                if rel_cmp == dir_prefix {
                    !require_dir_for_exact_dir || path_is_dir || is_remove_or_rename
                } else {
                    rel_cmp.starts_with(&rule_cmp)
                }
            } else {
                rel_cmp == rule_cmp
            }
        };

        match mode {
            FolderFilterMode::All => true,
            FolderFilterMode::Include => rules.iter().any(|r| hits_rule(r, true)),
            FolderFilterMode::Exclude => !rules.iter().any(|r| hits_rule(r, false)),
        }
    }

    pub fn matches_relative_path(
        &self,
        relative: &str,
        path_is_dir: bool,
        is_remove_or_rename: bool,
    ) -> bool {
        let (mode, rules) = self.effective_filter();
        Self::matches_filter_parts(mode, &rules, relative, path_is_dir, is_remove_or_rename)
    }

    pub fn sanitize_subdir_segment(raw: &str) -> String {
        let cleaned: String = raw
            .chars()
            .filter(|&ch| !ch.is_control() && !"/\\:*?\"<>|".contains(ch))
            .collect();
        let cleaned = cleaned.replace("..", "").trim_matches(['.', ' ']).to_string();
        let stem = cleaned.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.get(3..), Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
        {
            return format!("_{cleaned}");
        }
        cleaned
    }

    pub fn sanitized_remote_subdir(&self) -> String {
        Self::sanitize_subdir_segment(&self.remote_subdir)
    }
}

fn local_folder_name(local_dir: &str) -> &str {
    local_dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").trim()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub folders: Vec<SyncFolder>,
    pub rclone_path: String,
    /// 本机默认云端文件下载目录（留空则每次下载前弹窗选择，不随跨机配置包导出）。
    pub download_dir: String,
    pub crypt_enabled: bool,
    pub crypt_password: String,
    pub crypt_salt: String,
    pub targets: Vec<CloudTarget>,
    pub bisync_enabled: bool,
    pub bisync_target_id: Option<String>,
    pub bisync_auto: bool,
    pub auto_sync_on_launch: bool,
    pub watch_enabled: bool,
    pub debounce_seconds: u64,
    pub sync_interval_minutes: u64,
    pub last_sync_epoch_secs: u64,
    pub max_history_records: usize,
    pub minimize_to_tray: bool,
    pub webview_low_memory: bool,
    pub theme: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            rclone_path: String::new(),
            download_dir: String::new(),
            crypt_enabled: true,
            crypt_password: String::new(),
            crypt_salt: String::new(),
            targets: Vec::new(),
            bisync_enabled: false,
            bisync_target_id: None,
            bisync_auto: false,
            auto_sync_on_launch: true,
            watch_enabled: true,
            debounce_seconds: 20,
            sync_interval_minutes: 0,
            last_sync_epoch_secs: 0,
            max_history_records: 50,
            minimize_to_tray: false,
            webview_low_memory: false,
            theme: "system".to_string(),
        }
    }
}

impl AppConfig {
    pub fn bisync_target(&self) -> Option<&CloudTarget> {
        let id = self.bisync_target_id.as_deref()?;
        self.targets.iter().find(|t| t.id == id)
    }

    pub fn is_ready(&self) -> bool {
        if self.crypt_enabled && self.crypt_password.is_empty() {
            return false;
        }
        self.folders.iter().any(|folder| {
            folder.enabled
                && folder.is_valid()
                && self.targets.iter().any(|target| {
                    target.enabled && target.is_valid() && folder.matches_target(&target.id)
                })
        })
    }

    pub fn clamped_debounce_seconds(&self) -> u64 {
        self.debounce_seconds.clamp(3, 600)
    }

    pub fn clamped_sync_interval_minutes(&self) -> u64 {
        if self.sync_interval_minutes == 0 {
            0
        } else {
            self.sync_interval_minutes.clamp(1, 10080)
        }
    }

    pub fn clamped_max_history(&self) -> usize {
        if self.max_history_records == 0 {
            0
        } else {
            self.max_history_records.clamp(1, 2000)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncRecord {
    pub id: String,
    pub timestamp: String,
    pub target_name: String,
    pub trigger: String,
    pub mode: String,
    pub status: String,
    pub transferred_files: u64,
    pub deleted_or_archived: u64,
    pub checked_files: u64,
    pub transferred_bytes: u64,
    pub duration_ms: u64,
    pub summary: String,
    pub error_detail: Option<String>,
}

impl Default for SyncRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            timestamp: String::new(),
            target_name: String::new(),
            trigger: String::new(),
            mode: String::new(),
            status: String::new(),
            transferred_files: 0,
            deleted_or_archived: 0,
            checked_files: 0,
            transferred_bytes: 0,
            duration_ms: 0,
            summary: String::new(),
            error_detail: None,
        }
    }
}

/// 优先把配置放在程序旁边，开发时放在项目目录。
pub fn resolve_data_dir() -> PathBuf {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let mut cargo_project_root = None;
            if exe_dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "debug" || n == "release")
            {
                if let Some(parent1) = exe_dir.parent() {
                    if parent1
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n == "target")
                    {
                        cargo_project_root = parent1.parent().map(Path::to_path_buf);
                    } else if let Some(parent2) = parent1.parent() {
                        if parent2
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n == "target")
                        {
                            cargo_project_root = parent2.parent().map(Path::to_path_buf);
                        }
                    }
                }
            }
            let candidate = cargo_project_root
                .map(|root| root.join("rcloneflash-data"))
                .unwrap_or_else(|| exe_dir.join("rcloneflash-data"));

            if ensure_writable_dir(&candidate) {
                return candidate;
            }
        }
    }

    let fallback = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").into_os_string())
        })
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("RcloneFlash");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn ensure_writable_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write_probe");
    if fs::write(&probe, b"ok").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

pub fn load_config(data_dir: &Path) -> Result<AppConfig, String> {
    let path = data_dir.join(CONFIG_FILENAME);
    if !path.exists() {
        return Ok(AppConfig::default());
    }
    let raw = fs::read(&path).map_err(|e| format!("读取配置文件失败: {e}"))?;

    #[cfg(windows)]
    let plaintext = dpapi::unprotect_bytes(&raw)?;
    #[cfg(not(windows))]
    let plaintext = raw;

    let cfg: AppConfig =
        serde_json::from_slice(&plaintext).map_err(|e| format!("解析配置内容失败: {e}"))?;
    Ok(normalize_config(cfg))
}

pub fn normalize_config(mut normalized: AppConfig) -> AppConfig {
    normalized.debounce_seconds = normalized.clamped_debounce_seconds();
    normalized.sync_interval_minutes = normalized.clamped_sync_interval_minutes();
    normalized.max_history_records = normalized.clamped_max_history();
    normalized.rclone_path = normalized.rclone_path.trim().to_string();
    normalized.download_dir = normalized.download_dir.trim().to_string();
    for t in &mut normalized.targets {
        t.name = t.name.trim().to_string();
        if t.name.is_empty() {
            t.name = t.protocol.clone();
        }
        t.protocol = t.protocol.trim().to_string();
        t.remote_dir = t.sanitized_remote_dir();
        t.history_retention_days = t.clamped_retention_days();
        t.history_max_versions = t.clamped_max_versions();
        t.transfers = t.clamped_transfers();
        t.checkers = t.clamped_checkers();
    }
    let target_ids: BTreeSet<_> = normalized.targets.iter().map(|target| target.id.as_str()).collect();
    let all_target_ids: Vec<String> = normalized.targets.iter().map(|t| t.id.clone()).collect();
    // 平滑迁移旧版全局主盘双向配置到文件夹级三合一同步方向。
    let legacy_bisync_tid = if normalized.bisync_enabled {
        normalized
            .bisync_target_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty() && target_ids.contains(*id))
            .map(str::to_string)
    } else {
        None
    };
    let already_has_folder_bisync = normalized.folders.iter().any(|f| f.is_bisync());
    if let Some(ref bid) = legacy_bisync_tid {
        if !already_has_folder_bisync {
            for folder in &mut normalized.folders {
                if folder.sync_direction == FolderSyncDirection::Upload
                    && (folder.target_ids.is_empty()
                        || folder.target_ids.iter().any(|id| id.trim() == bid))
                {
                    let aux_targets: Vec<String> = if folder.target_ids.is_empty() {
                        all_target_ids
                            .iter()
                            .filter(|id| *id != bid)
                            .cloned()
                            .collect()
                    } else {
                        folder
                            .target_ids
                            .iter()
                            .map(|id| id.trim().to_string())
                            .filter(|id| id != bid && target_ids.contains(id.as_str()))
                            .collect()
                    };
                    folder.sync_direction = FolderSyncDirection::Bisync;
                    folder.bisync_target_id = Some(bid.clone());
                    folder.target_ids = aux_targets;
                }
            }
        }
    }
    normalized.bisync_enabled = false;
    normalized.bisync_target_id = None;
    normalized.bisync_auto = false;

    let mut folder_ids = BTreeSet::new();
    for folder in &mut normalized.folders {
        folder.id = folder.id.trim().chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_').collect();
        if !folder.id.is_empty() && !folder_ids.insert(folder.id.to_ascii_lowercase()) {
            folder.id.clear();
        }
    }
    let mut next_id = 1;
    for folder in &mut normalized.folders {
        if folder.id.is_empty() {
            loop {
                let id = format!("folder_{next_id}");
                next_id += 1;
                if folder_ids.insert(id.clone()) {
                    folder.id = id;
                    break;
                }
            }
        }
        folder.local_dir = folder.local_dir.trim().to_string();
        folder.name = folder.name.trim().to_string();
        folder.remote_subdir = folder.sanitized_remote_subdir();
        let local_name = local_folder_name(&folder.local_dir);
        if folder.name.is_empty() {
            folder.name = if !folder.remote_subdir.is_empty() {
                folder.remote_subdir.clone()
            } else if !local_name.is_empty() {
                local_name.to_string()
            } else {
                folder.id.clone()
            };
        }
        match folder.sync_direction {
            FolderSyncDirection::Download => {
                folder.target_ids.clear();
                folder.bisync_target_id = None;
                let valid_source = folder
                    .pull_source_target_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && target_ids.contains(*id))
                    .map(str::to_string);
                folder.pull_source_target_id = valid_source;
                if folder.pull_source_target_id.is_none() {
                    // 单向拉取来源失效时暂停，避免无来源触发或误向其他盘写入。
                    folder.enabled = false;
                }
            }
            FolderSyncDirection::Bisync => {
                folder.pull_source_target_id = None;
                folder.pull_delete_local = false;
                let valid_primary = folder
                    .bisync_target_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && target_ids.contains(*id))
                    .map(str::to_string);
                folder.bisync_target_id = valid_primary.clone();
                let mut seen_aux = BTreeSet::new();
                folder.target_ids.retain_mut(|id| {
                    *id = id.trim().to_string();
                    Some(id.as_str()) != valid_primary.as_deref()
                        && target_ids.contains(id.as_str())
                        && seen_aux.insert(id.clone())
                });
                if folder.bisync_target_id.is_none() {
                    // 双向主盘失效时暂停，防止误回退成向其他盘覆盖写入。
                    folder.enabled = false;
                }
            }
            FolderSyncDirection::Upload => {
                folder.bisync_target_id = None;
                folder.pull_source_target_id = None;
                folder.pull_delete_local = false;
                let restricted = !folder.target_ids.is_empty();
                let mut seen_targets = BTreeSet::new();
                folder.target_ids.retain_mut(|id| {
                    *id = id.trim().to_string();
                    target_ids.contains(id.as_str()) && seen_targets.insert(id.clone())
                });
                if restricted && folder.target_ids.is_empty() {
                    // 指定目标全部失效时暂停，避免意外改成向所有目标写入。
                    folder.enabled = false;
                }
            }
        }
        // 自动把旧版一级白名单平滑迁移到统一的 filter_mode + filter_rules。
        let (eff_mode, eff_rules) = folder.effective_filter();
        folder.filter_mode = eff_mode;
        folder.filter_rules = eff_rules;
        folder.include_subdirs.clear();
    }

    // 优先保留已填写的子目录，再为留空或重名的目录分配唯一名称。
    let reserved: BTreeSet<_> = normalized.folders.iter().filter(|folder| !folder.remote_subdir.is_empty())
        .map(|folder| folder.remote_subdir.to_lowercase()).collect();
    let mut used = BTreeSet::new();
    for folder in &mut normalized.folders {
        if !folder.remote_subdir.is_empty() && used.insert(folder.remote_subdir.to_lowercase()) {
            continue;
        }
        let base = if folder.remote_subdir.is_empty() {
            [folder.name.as_str(), local_folder_name(&folder.local_dir), folder.id.as_str()]
                .into_iter().map(SyncFolder::sanitize_subdir_segment).find(|part| !part.is_empty())
                .unwrap_or_else(|| folder.id.clone())
        } else {
            folder.remote_subdir.clone()
        };
        let mut candidate = base.clone();
        let mut suffix = 2;
        while reserved.contains(&candidate.to_lowercase()) || !used.insert(candidate.to_lowercase()) {
            candidate = format!("{base}-{suffix}");
            suffix += 1;
        }
        folder.remote_subdir = candidate;
    }
    normalized
}

/// 通过同目录临时文件写入、落盘并原子替换目标文件，避免中途中断损坏原文件。
pub fn write_file_atomic(path: &Path, bytes: &[u8], restrictive_unix_mode: bool) -> Result<(), String> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;

    let mut rand_bytes = [0u8; 8];
    getrandom::fill(&mut rand_bytes).map_err(|e| format!("生成临时文件名失败: {e}"))?;
    let rand_hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{base_name}.{}.{rand_hex}.tmp", std::process::id()));

    let write_res: Result<(), String> = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restrictive_unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = restrictive_unix_mode;

        let mut file = opts
            .open(&tmp_path)
            .map_err(|e| format!("创建临时文件失败: {e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("写入临时文件失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("刷新临时文件到磁盘失败: {e}"))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            let os_err = std::io::Error::last_os_error();
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换目标文件失败: {os_err}"));
        }
    }

    #[cfg(not(windows))]
    {
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换目标文件失败: {e}"));
        }
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(())
}

pub fn save_config(data_dir: &Path, cfg: &AppConfig) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("创建配置目录失败: {e}"))?;
    let normalized = normalize_config(cfg.clone());
    let json =
        serde_json::to_vec_pretty(&normalized).map_err(|e| format!("序列化配置失败: {e}"))?;

    #[cfg(windows)]
    let payload = dpapi::protect_bytes(&json)?;
    #[cfg(not(windows))]
    let payload = json;

    let cfg_path = data_dir.join(CONFIG_FILENAME);
    write_file_atomic(&cfg_path, &payload, true).map_err(|e| format!("写入配置失败: {e}"))?;
    Ok(())
}

pub fn load_history(data_dir: &Path) -> Vec<SyncRecord> {
    let path = data_dir.join(HISTORY_FILENAME);
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn append_history(
    data_dir: &Path,
    record: SyncRecord,
    max_records: usize,
) -> Result<Vec<SyncRecord>, String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("创建历史目录失败: {e}"))?;
    let mut items = load_history(data_dir);
    items.insert(0, record);
    if max_records > 0 {
        items.truncate(max_records);
    }
    let json = serde_json::to_string_pretty(&items)
        .map_err(|e| format!("序列化历史记录失败: {e}"))?;
    fs::write(data_dir.join(HISTORY_FILENAME), json)
        .map_err(|e| format!("保存历史记录失败: {e}"))?;
    Ok(items)
}

pub fn trim_history(data_dir: &Path, max_records: usize) -> Vec<SyncRecord> {
    let mut items = load_history(data_dir);
    if max_records > 0 && items.len() > max_records {
        items.truncate(max_records);
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let _ = fs::write(data_dir.join(HISTORY_FILENAME), json);
        }
    }
    items
}

pub fn clear_history(data_dir: &Path) -> Result<(), String> {
    let path = data_dir.join(HISTORY_FILENAME);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("清空历史失败: {e}"))?;
    }
    Ok(())
}

pub fn get_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        };
        let subkey: Vec<u16> = std::ffi::OsStr::new("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let val_name: Vec<u16> = std::ffi::OsStr::new("RcloneFlash")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != 0 {
            return false;
        }
        let mut len: u32 = 0;
        let q = unsafe {
            RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut len,
            )
        };
        unsafe { RegCloseKey(hkey) };
        q == 0 && len > 0
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        {
            return home.join("autostart/rcloneflash.desktop").is_file();
        }
        false
    }
}

pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY,
            HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
        };
        let subkey: Vec<u16> = std::ffi::OsStr::new("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let val_name: Vec<u16> = std::ffi::OsStr::new("RcloneFlash")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(format!("打开自启动注册表项失败 (错误码 {rc})"));
        }
        let result = if enabled {
            let cmd_str = format!("\"{}\" --tray", exe.display());
            let wide: Vec<u16> = std::ffi::OsStr::new(&cmd_str)
                .encode_wide()
                .chain(Some(0))
                .collect();
            let byte_len = (wide.len() * 2) as u32;
            let wr = unsafe {
                RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr() as *const u8,
                    byte_len,
                )
            };
            if wr == 0 {
                Ok(())
            } else {
                Err(format!("写入开机自启失败 (错误码 {wr})"))
            }
        } else {
            let del = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
            if del == 0 || del == 2 {
                Ok(())
            } else {
                Err(format!("取消开机自启失败 (错误码 {del})"))
            }
        };
        unsafe { RegCloseKey(hkey) };
        result
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or_else(|| "无法定位用户配置目录".to_string())?
            .join("autostart");
        let desktop_file = dir.join("rcloneflash.desktop");
        if enabled {
            fs::create_dir_all(&dir).map_err(|e| format!("创建 autostart 目录失败: {e}"))?;
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=RcloneFlash\nExec=\"{}\" --tray\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            );
            fs::write(&desktop_file, content).map_err(|e| format!("写入自启配置失败: {e}"))?;
        } else if desktop_file.exists() {
            fs::remove_file(&desktop_file).map_err(|e| format!("删除自启配置失败: {e}"))?;
        }
        Ok(())
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 || val >= 100.0 {
        format!("{val:.0} {}", units[idx])
    } else {
        format!("{val:.2} {}", units[idx])
    }
}

pub fn format_speed(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bytes_per_sec as u64))
}

pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} 毫秒");
    }
    let secs = ms as f64 / 1000.0;
    if secs < 60.0 {
        return format!("{secs:.1} 秒");
    }
    let mins = (secs / 60.0).floor() as u64;
    let rem = (secs % 60.0).round() as u64;
    format!("{mins} 分 {rem} 秒")
}

pub fn generate_random_secret(len: usize) -> String {
    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_";
    let mut out = String::with_capacity(len);
    let mut bytes = vec![0u8; len];
    fill_os_random(&mut bytes);
    for b in bytes {
        out.push(CHARSET[(b as usize) % CHARSET.len()] as char);
    }
    out
}

fn fill_os_random(buf: &mut [u8]) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            return;
        }
    }

    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                return;
            }
        }
    }

    // 只在无法使用系统随机源时走后备路径。
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15);
    for slot in buf.iter_mut() {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *slot = (seed >> 24) as u8;
    }
}

pub fn build_recovery_guide_text(cfg: &AppConfig) -> String {
    let mut lines = vec![
        "=== RcloneFlash 紧急恢复凭证（请妥善离线保存，切勿明文上传至同一云端） ===".to_string(),
        format!(
            "端到端加密开关: {}",
            if cfg.crypt_enabled {
                "已开启 (rclone crypt)"
            } else {
                "未开启"
            }
        ),
        format!(
            "加密主密码 (password): {}",
            if cfg.crypt_password.is_empty() {
                "(未设置)"
            } else {
                &cfg.crypt_password
            }
        ),
        format!(
            "加密盐值 (password2): {}",
            if cfg.crypt_salt.is_empty() {
                "(未设置)"
            } else {
                &cfg.crypt_salt
            }
        ),
        String::new(),
        "已配置同步文件夹:".to_string(),
    ];

    for folder in &cfg.folders {
        let subdir = folder.sanitized_remote_subdir();
        let status = if folder.enabled { "启用" } else { "停用" };
        lines.push(format!("{} [{status}]：{} → sync/{subdir}", folder.name, folder.local_dir));
    }
    lines.push(String::new());
    lines.push("已配置存储目标:".to_string());
    for (idx, t) in cfg.targets.iter().enumerate() {
        lines.push(format!("--- 目标 {}: {} [{}] ---", idx + 1, t.name, t.protocol));
        lines.push(format!("远端路径: {}", t.remote_dir));
        for (k, v) in &t.options {
            if !v.is_empty() {
                lines.push(format!("  {k}: {v}"));
            }
        }
    }

    lines.push(String::new());
    lines.push("使用标准 rclone CLI 恢复方法:".to_string());
    lines.push("1. 运行 rclone config 创建对应协议远端（如 webdav / s3 / sftp / onedrive 等）；".to_string());
    lines.push("2. 若已开启端到端加密，再创建一个 crypt 远端，remote 指向 <目标远端>:<远端路径>，并设置 filename_encryption=standard、directory_name_encryption=true 以及上述 password 与 password2；".to_string());
    lines.push("3. 云端三大目录分别为：sync/<子目录>（自动同步目录）、storage（独立仓库）与 history（回收站，内分 history/sync/<子目录> 与 history/storage）。加密时执行 rclone copy <crypt名称>:sync/<子目录> <本地恢复路径>（或将 sync 替换为 storage / history）；未加密时源路径为 <目标远端>:<远端路径>/sync/<子目录>。".to_string());
    lines.join("\n")
}
