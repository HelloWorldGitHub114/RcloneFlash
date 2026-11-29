use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use crate::dpapi;

#[cfg(windows)]
const CONFIG_FILENAME: &str = "config.vault";
#[cfg(not(windows))]
const CONFIG_FILENAME: &str = "config.json";
const HISTORY_FILENAME: &str = "history.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// 仅上传新增和修改的文件。
    Copy,
    /// 镜像同步，并按时间归档被替换或删除的文件。
    SyncArchive,
    /// 云端严格跟随本地目录。
    SyncMirror,
}

impl Default for SyncMode {
    fn default() -> Self {
        Self::SyncMirror
    }
}

impl SyncMode {
    pub const ALL: [SyncMode; 3] = [Self::SyncMirror, Self::Copy, Self::SyncArchive];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Copy => "仅增改不删",
            Self::SyncArchive => "镜像 + 历史归档",
            Self::SyncMirror => "镜像同步",
        }
    }

    pub fn backend_label(&self) -> &'static str {
        match self {
            Self::Copy => "仅增改不删",
            Self::SyncArchive => "镜像 + 历史归档",
            Self::SyncMirror => "镜像同步（省空间）",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::SyncMirror => "云端与本地保持一比一同步：修改覆盖、删除移除，不保留额外旧版本。",
            Self::Copy => "只上传新增和修改的文件，本地删除的文件云端仍保留。",
            Self::SyncArchive => "同步最新文件，并将被覆盖或删除的旧版移入云端 history 目录。",
        }
    }
}

impl fmt::Display for SyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudTarget {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub protocol: String,
    pub remote_dir: String,
    pub sync_mode: SyncMode,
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
            sync_mode: SyncMode::SyncMirror,
            options: BTreeMap::new(),
        }
    }
}

impl CloudTarget {
    pub fn opt(&self, key: &str) -> &str {
        self.options.get(key).map(String::as_str).unwrap_or("")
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SyncFolder {
    pub id: String,
    pub name: String,
    pub local_dir: String,
    pub remote_subdir: String,
    pub enabled: bool,
    pub target_ids: Vec<String>,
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
        }
    }
}

impl SyncFolder {
    pub fn is_valid(&self) -> bool {
        Path::new(self.local_dir.trim()).is_absolute() && !self.sanitized_remote_subdir().is_empty()
    }

    pub fn matches_target(&self, target_id: &str) -> bool {
        self.target_ids.is_empty() || self.target_ids.iter().any(|id| id == target_id)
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
    pub archive_retention_days: u64,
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
            archive_retention_days: 30,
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

    pub fn clamped_retention_days(&self) -> u64 {
        if self.archive_retention_days == 0 {
            0
        } else {
            self.archive_retention_days.clamp(1, 3650)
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
    normalized.archive_retention_days = normalized.clamped_retention_days();
    normalized.rclone_path = normalized.rclone_path.trim().to_string();
    for t in &mut normalized.targets {
        t.name = t.name.trim().to_string();
        if t.name.is_empty() {
            t.name = t.protocol.clone();
        }
        t.protocol = t.protocol.trim().to_string();
        t.remote_dir = t.sanitized_remote_dir();
    }
    if let Some(ref bid) = normalized.bisync_target_id {
        if !normalized.targets.iter().any(|t| &t.id == bid) {
            normalized.bisync_target_id = None;
            normalized.bisync_enabled = false;
        }
    } else {
        normalized.bisync_enabled = false;
    }

    let target_ids: BTreeSet<_> = normalized.targets.iter().map(|target| target.id.as_str()).collect();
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
    fs::write(&cfg_path, payload).map_err(|e| format!("写入配置失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600));
    }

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
        lines.push(format!("{} [{status}]：{} → files/{subdir}", folder.name, folder.local_dir));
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
    lines.push("3. 加密时执行 rclone copy <crypt名称>:files/<子目录> <本地恢复路径>；未加密时源路径为 <目标远端>:<远端路径>/files/<子目录>。要还原全部目录，直接使用 files；历史版本在同级 history/<子目录> 下。".to_string());
    lines.join("\n")
}
