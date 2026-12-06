use crate::config::{AppConfig, CloudTarget, FolderFilterMode, SyncFolder, SyncRecord};
use chrono::{Local, NaiveDateTime};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
const NULL_CONFIG: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

fn configure_std_cmd(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

fn configure_tokio_cmd(cmd: &mut Command) {
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

static PROVIDERS_CACHE: OnceLock<StdMutex<Option<(PathBuf, Vec<RcloneProviderInfo>)>>> =
    OnceLock::new();

/// 内存缓存 rclone obscure 编码结果（仅驻留进程内存、不落盘），避免每次列目录/上传/删除重复拉起 3 次 rclone 子进程。
static OBSCURED_SECRET_CACHE: OnceLock<StdMutex<HashMap<(PathBuf, String), String>>> =
    OnceLock::new();

/// 缓存本轮运行已初始化好的远端目录，避免每次操作前重复发多次 mkdir 消耗 WebDAV 频率配额与响应时间。
static ENSURED_REMOTE_DIRS: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();

/// 记录每个同步目标子目录上次执行回收站裁剪的时间，无新归档时每 6 小时最多后台清理一次。
static LAST_HISTORY_PRUNE: OnceLock<StdMutex<HashMap<String, Instant>>> = OnceLock::new();
/// 防止同一目标、同一子目录在上一次后台裁剪尚未结束时重复拉起并行裁剪。
static IN_FLIGHT_HISTORY_PRUNE: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();

struct PruneInFlightGuard(String);

impl Drop for PruneInFlightGuard {
    fn drop(&mut self) {
        if let Some(lock) = IN_FLIGHT_HISTORY_PRUNE.get() {
            if let Ok(mut set) = lock.lock() {
                set.remove(&self.0);
            }
        }
    }
}

fn try_begin_sync_history_prune(key: &str, had_archived: bool) -> Option<PruneInFlightGuard> {
    if !can_prune_sync_history(key, had_archived) {
        return None;
    }
    let lock = IN_FLIGHT_HISTORY_PRUNE.get_or_init(|| StdMutex::new(HashSet::new()));
    let Ok(mut set) = lock.lock() else {
        return None;
    };
    if set.insert(key.to_string()) {
        Some(PruneInFlightGuard(key.to_string()))
    } else {
        None
    }
}

fn can_prune_sync_history(key: &str, had_archived: bool) -> bool {
    const PRUNE_COOLDOWN_SECS: u64 = 6 * 3600;
    if had_archived {
        return true;
    }
    let lock = LAST_HISTORY_PRUNE.get_or_init(|| StdMutex::new(HashMap::new()));
    let Ok(map) = lock.lock() else {
        return false;
    };
    match map.get(key) {
        Some(prev) => Instant::now().duration_since(*prev).as_secs() >= PRUNE_COOLDOWN_SECS,
        None => true,
    }
}

fn mark_sync_history_pruned(key: &str) {
    let lock = LAST_HISTORY_PRUNE.get_or_init(|| StdMutex::new(HashMap::new()));
    if let Ok(mut map) = lock.lock() {
        map.insert(key.to_string(), Instant::now());
    }
}

fn ensured_base_dir_key(target: &CloudTarget) -> String {
    format!(
        "base|{}|{}|{}|{}|{}|{}",
        target.id,
        target.protocol.trim(),
        target.sanitized_remote_dir(),
        target.opt("url"),
        target.opt("host"),
        target.opt("endpoint"),
    )
}

fn ensured_area_subpath_key(
    cfg: &AppConfig,
    target: &CloudTarget,
    root: &str,
    rel_path: &str,
) -> String {
    format!(
        "sub|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        target.id,
        target.protocol.trim(),
        target.sanitized_remote_dir(),
        target.opt("url"),
        target.opt("host"),
        target.opt("endpoint"),
        cfg.crypt_enabled,
        root,
        rel_path
    )
}

fn forget_target_ensured_dirs(target_id: &str) {
    let lock = ENSURED_REMOTE_DIRS.get_or_init(|| StdMutex::new(HashSet::new()));
    if let Ok(mut set) = lock.lock() {
        let p1 = format!("base|{target_id}|");
        let p2 = format!("sub|{target_id}|");
        let p3 = format!("{target_id}|");
        set.retain(|k| !k.starts_with(&p1) && !k.starts_with(&p2) && !k.starts_with(&p3));
    }
}

fn ensured_dir_cache_key(
    cfg: &AppConfig,
    target: &CloudTarget,
    subdir: &str,
    need_history: bool,
) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}",
        target.id,
        target.protocol.trim(),
        target.sanitized_remote_dir(),
        target.opt("url"),
        target.opt("host"),
        target.opt("endpoint"),
        cfg.crypt_enabled,
        subdir,
        need_history
    )
}

fn is_dir_ensured(key: &str) -> bool {
    let lock = ENSURED_REMOTE_DIRS.get_or_init(|| StdMutex::new(HashSet::new()));
    lock.lock().map(|set| set.contains(key)).unwrap_or(false)
}

fn mark_dir_ensured(key: String) {
    let lock = ENSURED_REMOTE_DIRS.get_or_init(|| StdMutex::new(HashSet::new()));
    if let Ok(mut set) = lock.lock() {
        set.insert(key);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RcloneBinaryInfo {
    pub found: bool,
    pub resolved_path: String,
    pub version: Option<String>,
    pub meets_recommended: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RcloneExample {
    #[serde(rename = "Value", alias = "value")]
    pub value: String,
    #[serde(rename = "Help", alias = "help")]
    pub help: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RcloneProviderOption {
    #[serde(rename = "Name", alias = "name")]
    pub name: String,
    #[serde(rename = "Help", alias = "help", default)]
    pub help: String,
    #[serde(rename = "DefaultStr", alias = "default_str", default)]
    pub default_str: String,
    #[serde(rename = "IsPassword", alias = "is_password", default)]
    pub is_password: bool,
    #[serde(rename = "Required", alias = "required", default)]
    pub required: bool,
    #[serde(rename = "Advanced", alias = "advanced", default)]
    pub advanced: bool,
    #[serde(rename = "Type", alias = "option_type", default)]
    pub option_type: String,
    #[serde(rename = "Examples", alias = "examples", default)]
    pub examples: Vec<RcloneExample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RcloneProviderInfo {
    #[serde(rename = "Name", alias = "name")]
    pub name: String,
    #[serde(rename = "Description", alias = "description", default)]
    pub description: String,
    #[serde(rename = "Options", alias = "options", default)]
    pub options: Vec<RcloneProviderOption>,
    #[serde(default)]
    pub has_oauth: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncProgressEvent {
    pub phase: String,
    pub target_name: String,
    pub trigger: String,
    pub current_file: String,
    pub bytes: u64,
    pub total_bytes: u64,
    pub transfers: u64,
    pub total_transfers: u64,
    pub checks: u64,
    pub total_checks: u64,
    pub deleted_or_archived: u64,
    pub speed: f64,
    pub eta: Option<f64>,
    pub percent: f64,
    pub is_restore: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileItem {
    pub path: String,
    pub name: String,
    pub size: i64,
    pub mod_time: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloudArea {
    Sync,
    Storage,
    History,
}

impl CloudArea {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Sync => "同步目录",
            Self::Storage => "独立仓库",
            Self::History => "回收站",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloudItemRef {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestConnectionResult {
    pub ok: bool,
    pub message: String,
    pub detail: Option<String>,
}

#[derive(Default)]
pub struct ActiveJobControl {
    pub active_pid: AtomicU32,
    pub cancel_tx: StdMutex<Option<watch::Sender<bool>>>,
}

impl ActiveJobControl {
    pub async fn begin(&self) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        *self.cancel_tx.lock().unwrap() = Some(tx);
        rx
    }

    pub async fn set_pid(&self, pid: Option<u32>) {
        self.active_pid
            .store(pid.unwrap_or(0), AtomicOrdering::SeqCst);
    }

    pub fn cancel_blocking(&self) {
        if let Some(tx) = self.cancel_tx.lock().unwrap().as_ref() {
            let _ = tx.send(true);
        }
        let pid = self.active_pid.swap(0, AtomicOrdering::SeqCst);
        if pid != 0 {
            kill_process_tree(pid);
        }
    }

    pub async fn cancel(&self) {
        self.cancel_blocking();
    }

    pub async fn clear(&self) {
        self.active_pid.store(0, AtomicOrdering::SeqCst);
        *self.cancel_tx.lock().unwrap() = None;
    }
}

pub fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_std_cmd(&mut cmd);
        let _ = cmd.status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn find_rclone_exe() -> Result<PathBuf, String> {
    find_rclone_exe_with_override("")
}

pub fn find_rclone_exe_with_override(custom_path: &str) -> Result<PathBuf, String> {
    let custom = custom_path
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("自定义 rclone 路径不存在或不是有效文件: {custom}"));
    }

    let mut candidates = Vec::new();
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            if cfg!(windows) {
                candidates.push(dir.join("rclone.exe"));
                candidates.push(dir.join("rclone-x86_64-pc-windows-gnu.exe"));
                candidates.push(dir.join("rclone-x86_64-pc-windows-msvc.exe"));
            } else {
                candidates.push(dir.join("rclone"));
                candidates.push(dir.join("rclone-x86_64-unknown-linux-gnu"));
            }
        }
    }
    let bin_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("binaries");
    if cfg!(windows) {
        candidates.push(bin_dir.join("rclone-x86_64-pc-windows-gnu.exe"));
        candidates.push(bin_dir.join("rclone-x86_64-pc-windows-msvc.exe"));
    } else {
        candidates.push(bin_dir.join("rclone"));
        candidates.push(bin_dir.join("rclone-x86_64-unknown-linux-gnu"));
    }

    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }

    if let Some(path_env) = std::env::var_os("PATH") {
        let bin_name = if cfg!(windows) { "rclone.exe" } else { "rclone" };
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(format!(
        "未找到 rclone 可执行文件（请将 {} 置于程序同级目录，或直接在“设置 -> Rclone 内核”中指定路径）",
        if cfg!(windows) { "rclone.exe" } else { "rclone" }
    ))
}

fn parse_rclone_version(stdout: &str) -> Option<(String, (u32, u32, u32))> {
    let first_line = stdout.lines().next()?.trim();
    let ver_token = first_line
        .split_whitespace()
        .find(|t| t.starts_with('v') && t.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))?;
    let clean = ver_token.trim_start_matches('v');
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|p| p.split('-').next())
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|p| p.split('-').next())
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    Some((clean.to_string(), (major, minor, patch)))
}

pub fn probe_rclone_info(custom_path: &str) -> RcloneBinaryInfo {
    let exe = match find_rclone_exe_with_override(custom_path) {
        Ok(p) => p,
        Err(err) => {
            return RcloneBinaryInfo {
                found: false,
                resolved_path: String::new(),
                version: None,
                meets_recommended: false,
                warning: Some(err),
            }
        }
    };

    let resolved_path = exe.to_string_lossy().to_string();
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["--config", NULL_CONFIG, "version"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_std_cmd(&mut cmd);

    let Ok(output) = cmd.output() else {
        return RcloneBinaryInfo {
            found: true,
            resolved_path,
            version: None,
            meets_recommended: false,
            warning: Some("无法执行 rclone version，请确认所选文件是有效的 rclone 内核".to_string()),
        };
    };

    if !output.status.success() {
        return RcloneBinaryInfo {
            found: true,
            resolved_path,
            version: None,
            meets_recommended: false,
            warning: Some(format!(
                "执行 rclone version 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        };
    }

    let out_str = String::from_utf8_lossy(&output.stdout);
    match parse_rclone_version(&out_str) {
        Some((ver_str, (major, minor, _))) => {
            let meets_recommended = major > 1 || (major == 1 && minor >= 67);
            let warning = if meets_recommended {
                None
            } else {
                Some(format!(
                    "检测到 rclone v{ver_str} 版本偏旧；双向同步等高级特性建议升级至 v1.67 及以上"
                ))
            };
            RcloneBinaryInfo {
                found: true,
                resolved_path,
                version: Some(ver_str),
                meets_recommended,
                warning,
            }
        }
        None => RcloneBinaryInfo {
            found: true,
            resolved_path,
            version: None,
            meets_recommended: false,
            warning: Some("未能解析 rclone 版本号，请确认二进制文件未损坏".to_string()),
        },
    }
}

pub fn load_rclone_providers() -> Result<Vec<RcloneProviderInfo>, String> {
    load_rclone_providers_with_path("")
}

pub fn load_rclone_providers_with_path(custom_path: &str) -> Result<Vec<RcloneProviderInfo>, String> {
    let rclone_exe = find_rclone_exe_with_override(custom_path)?;
    load_rclone_providers_for_exe(&rclone_exe)
}

fn load_rclone_providers_for_exe(rclone_exe: &Path) -> Result<Vec<RcloneProviderInfo>, String> {
    let cache = PROVIDERS_CACHE.get_or_init(|| StdMutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_exe, cached_list)) = guard.as_ref() {
            if cached_exe == rclone_exe {
                return Ok(cached_list.clone());
            }
        }
    }

    let mut cmd = std::process::Command::new(rclone_exe);
    cmd.args(["--config", NULL_CONFIG, "config", "providers"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_std_cmd(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("读取 rclone 协议清单失败: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "rclone config providers 执行失败: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let mut list: Vec<RcloneProviderInfo> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("解析 rclone 协议定义失败: {e}"))?;

    for p in &mut list {
        p.has_oauth = p.options.iter().any(|o| o.name == "token");
    }

    // 包装其他远端的协议不作为直接存储目标。
    let skip: HashSet<&str> = ["crypt", "alias", "chunker", "compress", "hasher", "union"].into();
    list.retain(|p| !skip.contains(p.name.as_str()));

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((rclone_exe.to_path_buf(), list.clone()));
    }
    Ok(list)
}

fn is_password_field(rclone_exe: &Path, protocol: &str, key: &str) -> bool {
    // 常用协议的密码字段直接静态判定，避免首次同步时额外拉起 300ms+ 的 `rclone config providers` 子进程。
    match protocol.trim().to_ascii_lowercase().as_str() {
        "webdav" | "ftp" | "smb" => return key == "pass",
        "sftp" => return key == "pass" || key == "key_file_pass",
        "s3" | "local" | "onedrive" | "drive" | "dropbox" => return false,
        _ => {}
    }
    if let Ok(providers) = load_rclone_providers_for_exe(rclone_exe) {
        if let Some(p) = providers.iter().find(|p| p.name == protocol) {
            if let Some(opt) = p.options.iter().find(|o| o.name == key) {
                return opt.is_password;
            }
        }
    }
    key == "pass" || key == "key_file_pass" || key.ends_with("_pass")
}

fn obscure_secret(rclone_exe: &Path, secret: &str) -> Result<String, String> {
    if secret.is_empty() {
        return Ok(String::new());
    }
    let cache = OBSCURED_SECRET_CACHE.get_or_init(|| StdMutex::new(HashMap::new()));
    let cache_key = (rclone_exe.to_path_buf(), secret.to_string());
    if let Ok(map) = cache.lock() {
        if let Some(hit) = map.get(&cache_key) {
            return Ok(hit.clone());
        }
    }

    let mut cmd = std::process::Command::new(rclone_exe);
    cmd.args(["--config", NULL_CONFIG, "obscure", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_std_cmd(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 rclone 密码编码失败: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(secret.as_bytes())
            .map_err(|e| format!("写入 rclone obscure 输入失败: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("等待 rclone obscure 失败: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("密码编码失败: {err}"));
    }

    let obscured = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if let Ok(mut map) = cache.lock() {
        if map.len() >= 128 {
            map.clear();
        }
        map.insert(cache_key, obscured.clone());
    }
    Ok(obscured)
}

fn reveal_secret(rclone_exe: &Path, obscured: &str) -> String {
    if obscured.is_empty() {
        return String::new();
    }
    let mut cmd = std::process::Command::new(rclone_exe);
    // 加 "--" 防止以 '-' 开头的 URL-safe Base64 混淆串被 rclone 误解析为命令行开关。
    cmd.args(["--config", NULL_CONFIG, "reveal", "--", obscured])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_std_cmd(&mut cmd);
    let out = cmd.output();

    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => obscured.to_string(),
    }
}

pub fn import_rclone_conf_file(path: &Path) -> Result<Vec<CloudTarget>, String> {
    import_rclone_conf_file_with_path(path, "")
}

pub fn import_rclone_conf_file_with_path(
    path: &Path,
    custom_rclone_path: &str,
) -> Result<Vec<CloudTarget>, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读取配置文件失败: {e}"))?;
    let rclone_exe = find_rclone_exe_with_override(custom_rclone_path)?;

    let mut targets = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_opts: BTreeMap<String, String> = BTreeMap::new();

    let flush_section = |name_opt: Option<String>,
                         opts: BTreeMap<String, String>,
                         out: &mut Vec<CloudTarget>| {
        let Some(name) = name_opt else { return };
        let Some(proto) = opts.get("type").cloned() else { return };
        if matches!(proto.as_str(), "crypt" | "alias" | "chunker" | "compress" | "union") {
            return;
        }
        let mut clean_opts = BTreeMap::new();
        for (k, v) in opts {
            if k == "type" {
                continue;
            }
            let decoded = if is_password_field(&rclone_exe, &proto, &k) {
                reveal_secret(&rclone_exe, &v)
            } else {
                v
            };
            clean_opts.insert(k, decoded);
        }
        out.push(CloudTarget {
            id: format!("imp_{}_{}", Local::now().format("%H%M%S%3f"), out.len()),
            name,
            enabled: true,
            protocol: proto,
            remote_dir: "RcloneFlash".to_string(),
            options: clean_opts,
            ..CloudTarget::default()
        });
    };

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_section(cur_name.take(), std::mem::take(&mut cur_opts), &mut targets);
            cur_name = Some(line[1..line.len() - 1].trim().to_string());
        } else if let Some((k, v)) = line.split_once('=') {
            cur_opts.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    flush_section(cur_name.take(), cur_opts, &mut targets);

    if targets.is_empty() {
        return Err("未在所选配置文件中找到可导入的存储目标（已自动忽略 crypt 等封装层）".to_string());
    }
    Ok(targets)
}

pub async fn authorize_rclone_provider(
    protocol: &str,
    job_ctrl: Arc<ActiveJobControl>,
) -> Result<String, String> {
    authorize_rclone_provider_with_path(protocol, "", job_ctrl).await
}

pub async fn authorize_rclone_provider_with_path(
    protocol: &str,
    custom_rclone_path: &str,
    job_ctrl: Arc<ActiveJobControl>,
) -> Result<String, String> {
    let rclone_exe = find_rclone_exe_with_override(custom_rclone_path)?;
    let mut cancel_rx = job_ctrl.begin().await;

    let mut cmd = Command::new(&rclone_exe);
    cmd.args(["--config", NULL_CONFIG, "authorize", protocol.trim()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 rclone 浏览器授权进程: {e}"))?;
    job_ctrl.set_pid(child.id()).await;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let read_all = tokio::spawn(async move {
        let mut out_buf = String::new();
        let mut err_buf = String::new();
        if let Some(so) = stdout_pipe {
            let mut r = BufReader::new(so).lines();
            while let Ok(Some(l)) = r.next_line().await {
                out_buf.push_str(&l);
                out_buf.push('\n');
            }
        }
        if let Some(se) = stderr_pipe {
            let mut r = BufReader::new(se).lines();
            while let Ok(Some(l)) = r.next_line().await {
                err_buf.push_str(&l);
                err_buf.push('\n');
            }
        }
        (out_buf, err_buf)
    });

    let wait_res = if *cancel_rx.borrow() {
        if let Some(pid) = child.id() {
            kill_process_tree(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        job_ctrl.clear().await;
        return Err("已取消浏览器授权".to_string());
    } else {
        loop {
            tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        if let Some(pid) = child.id() {
                            kill_process_tree(pid);
                        }
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        job_ctrl.clear().await;
                        return Err("已取消浏览器授权".to_string());
                    }
                }
                st = child.wait() => break st,
            }
        }
    };
    job_ctrl.clear().await;

    let (stdout, stderr) = read_res_or_empty(read_all).await;
    if !wait_res.map(|s| s.success()).unwrap_or(false) {
        return Err(format!("授权失败: {}", stderr.trim()));
    }

    // 从授权输出的粘贴标记之间提取令牌。
    if let Some(start_marker) = stdout.find("--->") {
        let after = &stdout[start_marker + 4..];
        let block = if let Some(end_marker) = after.find("<---End paste") {
            &after[..end_marker]
        } else {
            after
        };
        let trimmed = block.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    // 兼容只输出一行 JSON 的 rclone 版本。
    for line in stdout.lines() {
        let t = line.trim();
        if t.starts_with('{') && t.ends_with('}') {
            return Ok(t.to_string());
        }
    }

    Err("授权完成但未解析到 Token，请重试".to_string())
}

async fn read_res_or_empty(
    handle: tokio::task::JoinHandle<(String, String)>,
) -> (String, String) {
    handle.await.unwrap_or_default()
}

pub struct TargetEnvSpec {
    pub envs: Vec<(String, String)>,
    pub sync_root: String,
    pub storage_root: String,
    pub history_root: String,
    pub history_sync_root: String,
    pub history_storage_root: String,
    pub live_remote: String,
    pub history_remote: String,
    pub base_remote: String,
}

fn build_target_envs(
    rclone_exe: &Path,
    cfg: &AppConfig,
    target: &CloudTarget,
    remote_subdir: &str,
) -> Result<TargetEnvSpec, String> {
    if SyncFolder::sanitize_subdir_segment(remote_subdir) != remote_subdir {
        return Err("云端子目录名不合法".to_string());
    }
    let proto = target.protocol.trim();
    if proto.is_empty() {
        return Err("存储协议不能为空".to_string());
    }

    let clean_dir = target.sanitized_remote_dir();
    let mut envs = Vec::new();
    envs.push(("RCLONE_CONFIG_TARGET_TYPE".into(), proto.to_string()));

    for (k, v) in &target.options {
        let trimmed_key = k.trim();
        if trimmed_key.is_empty() || v.is_empty() {
            continue;
        }
        let env_key = format!("RCLONE_CONFIG_TARGET_{}", trimmed_key.to_ascii_uppercase());
        let env_val = if is_password_field(rclone_exe, proto, trimmed_key) {
            obscure_secret(rclone_exe, v)?
        } else {
            v.clone()
        };
        envs.push((env_key, env_val));
    }

    let base_remote = format!("target:{clean_dir}");

    if cfg.crypt_enabled {
        let obs_crypt_pass = obscure_secret(rclone_exe, &cfg.crypt_password)?;
        let obs_crypt_salt = obscure_secret(rclone_exe, &cfg.crypt_salt)?;

        envs.push(("RCLONE_CONFIG_VAULT_TYPE".into(), "crypt".into()));
        envs.push(("RCLONE_CONFIG_VAULT_REMOTE".into(), base_remote.clone()));
        envs.push((
            "RCLONE_CONFIG_VAULT_FILENAME_ENCRYPTION".into(),
            "standard".into(),
        ));
        envs.push((
            "RCLONE_CONFIG_VAULT_DIRECTORY_NAME_ENCRYPTION".into(),
            "true".into(),
        ));
        envs.push(("RCLONE_CONFIG_VAULT_PASSWORD".into(), obs_crypt_pass));
        if !obs_crypt_salt.is_empty() {
            envs.push(("RCLONE_CONFIG_VAULT_PASSWORD2".into(), obs_crypt_salt));
        }
    }
    let (sync_root, storage_root, history_root) = if cfg.crypt_enabled {
        (
            "vault:sync".to_string(),
            "vault:storage".to_string(),
            "vault:history".to_string(),
        )
    } else {
        let base = base_remote.trim_end_matches('/');
        (
            format!("{base}/sync"),
            format!("{base}/storage"),
            format!("{base}/history"),
        )
    };
    let history_sync_root = format!("{history_root}/sync");
    let history_storage_root = format!("{history_root}/storage");
    let with_subdir = |root: &str| {
        if remote_subdir.is_empty() {
            root.to_string()
        } else {
            format!("{root}/{remote_subdir}")
        }
    };
    Ok(TargetEnvSpec {
        envs,
        live_remote: with_subdir(&sync_root),
        history_remote: with_subdir(&history_sync_root),
        sync_root,
        storage_root,
        history_root,
        history_sync_root,
        history_storage_root,
        base_remote,
    })
}

async fn run_mkdir(
    rclone_exe: &Path,
    envs: &[(String, String)],
    target: &str,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    if let Some((_, rx)) = ctrl.as_ref() {
        if *rx.borrow() {
            return Err("CANCELLED".to_string());
        }
    }

    let mut cmd = Command::new(rclone_exe);
    cmd.args([
        "--config",
        NULL_CONFIG,
        "mkdir",
        target,
        "--contimeout",
        "12s",
        "--timeout",
        "20s",
        "--retries",
        "2",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);

    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("创建远端目录 {target} 失败: {e}"))?;

    if let Some((jc, _)) = ctrl.as_ref() {
        jc.set_pid(child.id()).await;
    }

    let stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let status = if let Some((jc, rx)) = ctrl.as_mut() {
        loop {
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        if let Some(pid) = child.id() {
                            kill_process_tree(pid);
                        }
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        jc.set_pid(None).await;
                        stderr_task.abort();
                        return Err("CANCELLED".to_string());
                    }
                }
                res = child.wait() => break res,
            }
        }
    } else {
        child.wait().await
    }
    .map_err(|e| format!("创建远端目录 {target} 失败: {e}"))?;

    if let Some((jc, _)) = ctrl.as_ref() {
        jc.set_pid(None).await;
    }

    if !status.success() {
        let err_raw = stderr_task.await.unwrap_or_default();
        return Err(translate_error(&err_raw));
    }
    Ok(())
}

async fn ensure_base_remote_dirs(
    rclone_exe: &Path,
    spec: &TargetEnvSpec,
    target: &CloudTarget,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    let base_key = ensured_base_dir_key(target);
    if is_dir_ensured(&base_key) {
        return Ok(());
    }
    let clean = target.sanitized_remote_dir();
    let proto = target.protocol.trim();

    if proto == "local" {
        std::fs::create_dir_all(&clean)
            .map_err(|e| format!("无法创建目标本地目录 {clean}: {e}"))?;
    } else if proto == "s3" {
        if let Some(bucket) = clean.split('/').find(|s| !s.is_empty()) {
            // 桶可能已存在，已有桶的读写权限也可能不包含建桶权限。
            match run_mkdir(
                rclone_exe,
                &spec.envs,
                &format!("target:{bucket}"),
                ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
            )
            .await
            {
                Err(e) if e == "CANCELLED" => return Err(e),
                _ => {}
            }
        }
    } else if !clean.is_empty() {
        // 优先单次 mkdir 建好目标根目录，失败时再回退逐层建目录兼容老旧 WebDAV。
        let direct = run_mkdir(
            rclone_exe,
            &spec.envs,
            &format!("target:{clean}"),
            ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
        )
        .await;
        if let Err(err) = direct {
            if err == "CANCELLED" {
                return Err(err);
            }
            let mut current = String::new();
            for seg in clean.split('/').filter(|s| !s.is_empty()) {
                if !current.is_empty() {
                    current.push('/');
                }
                current.push_str(seg);
                run_mkdir(
                    rclone_exe,
                    &spec.envs,
                    &format!("target:{current}"),
                    ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                )
                .await?;
            }
        }
    }
    mark_dir_ensured(base_key);
    Ok(())
}

async fn ensure_remote_subpath_dirs(
    rclone_exe: &Path,
    envs: &[(String, String)],
    root: &str,
    rel_path: &str,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    let trimmed = rel_path.trim_matches('/');
    let full_target = if trimmed.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{trimmed}")
    };
    // 优先单次 mkdir 直建最深目标目录，将多级子目录的多次子进程合并为 1 次；失败再回退逐层创建。
    match run_mkdir(
        rclone_exe,
        envs,
        &full_target,
        ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
    )
    .await
    {
        Ok(()) => return Ok(()),
        Err(e) if e == "CANCELLED" => return Err(e),
        Err(_) if !trimmed.is_empty() => {}
        Err(e) => return Err(e),
    }

    run_mkdir(
        rclone_exe,
        envs,
        root,
        ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
    )
    .await?;
    let mut current = root.to_string();
    for seg in trimmed.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(seg);
        run_mkdir(
            rclone_exe,
            envs,
            &current,
            ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
        )
        .await?;
    }
    Ok(())
}

async fn ensure_remote_subpath_cached(
    cfg: &AppConfig,
    target: &CloudTarget,
    rclone_exe: &Path,
    envs: &[(String, String)],
    root: &str,
    rel_path: &str,
    ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    let key = ensured_area_subpath_key(cfg, target, root, rel_path);
    if is_dir_ensured(&key) {
        return Ok(());
    }
    ensure_remote_subpath_dirs(rclone_exe, envs, root, rel_path, ctrl).await?;
    mark_dir_ensured(key);
    Ok(())
}

async fn ensure_target_dirs_impl(
    rclone_exe: &Path,
    spec: &TargetEnvSpec,
    target: &CloudTarget,
    need_history: bool,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    ensure_base_remote_dirs(
        rclone_exe,
        spec,
        target,
        ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
    )
    .await?;

    let live_rel = spec
        .live_remote
        .strip_prefix(&spec.sync_root)
        .unwrap_or("")
        .trim_start_matches('/');
    ensure_remote_subpath_dirs(
        rclone_exe,
        &spec.envs,
        &spec.sync_root,
        live_rel,
        ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
    )
    .await?;

    if need_history {
        let hist_rel = spec
            .history_remote
            .strip_prefix(&spec.history_root)
            .unwrap_or("")
            .trim_start_matches('/');
        ensure_remote_subpath_dirs(
            rclone_exe,
            &spec.envs,
            &spec.history_root,
            hist_rel,
            ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
        )
        .await?;
    }
    Ok(())
}

fn looks_like_missing_parent_dir(rec: &SyncRecord) -> bool {
    let hay = format!(
        "{} {}",
        rec.summary,
        rec.error_detail.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    hay.contains("404")
        || hay.contains("409")
        || hay.contains("not found")
        || hay.contains("conflict")
        || hay.contains("nosuchbucket")
        || hay.contains("doesn't exist")
        || hay.contains("does not exist")
        || hay.contains("不存在")
        || hay.contains("目录缺失")
}

async fn ensure_target_dirs(
    rclone_exe: &Path,
    spec: &TargetEnvSpec,
    target: &CloudTarget,
    need_history: bool,
) -> Result<(), String> {
    ensure_target_dirs_impl(rclone_exe, spec, target, need_history, None).await
}

pub async fn test_target_connection(cfg: &AppConfig, target: &CloudTarget) -> TestConnectionResult {
    if !target.is_valid() {
        return TestConnectionResult {
            ok: false,
            message: "请先填写完整的协议连接地址或路径参数".to_string(),
            detail: None,
        };
    }

    if target.protocol.trim() == "local" {
        let p = Path::new(target.remote_dir.trim());
        if p.exists() {
            return TestConnectionResult {
                ok: true,
                message: format!("本地目标路径已就绪：{}", p.display()),
                detail: None,
            };
        }
        return match std::fs::create_dir_all(p) {
            Ok(()) => TestConnectionResult {
                ok: true,
                message: format!("已自动创建并验证本地目标路径：{}", p.display()),
                detail: None,
            },
            Err(e) => TestConnectionResult {
                ok: false,
                message: format!("无法创建或访问本地目标路径: {e}"),
                detail: None,
            },
        };
    }

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return TestConnectionResult {
                ok: false,
                message: e,
                detail: None,
            }
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, "") {
        Ok(s) => s,
        Err(e) => {
            return TestConnectionResult {
                ok: false,
                message: e,
                detail: None,
            }
        }
    };

    let probe_path = if target.protocol.trim() == "s3" {
        let bucket = target
            .sanitized_remote_dir()
            .split('/')
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        if bucket.is_empty() {
            "target:".to_string()
        } else {
            format!("target:{bucket}")
        }
    } else {
        "target:".to_string()
    };

    let mut cmd = Command::new(&rclone_exe);
    cmd.args([
        "--config",
        NULL_CONFIG,
        "lsd",
        &probe_path,
        "--contimeout",
        "10s",
        "--timeout",
        "15s",
        "--retries",
        "1",
        "--low-level-retries",
        "2",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);

    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }

    match cmd.output().await {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let folder_count = stdout.lines().filter(|l| !l.trim().is_empty()).count();
            TestConnectionResult {
                ok: true,
                message: format!(
                    "连接成功（协议: {} · 当前可见 {folder_count} 个子目录/存储桶）",
                    target.protocol
                ),
                detail: None,
            }
        }
        Ok(out) => {
            let err_raw = String::from_utf8_lossy(&out.stderr).trim().to_string();
            TestConnectionResult {
                ok: false,
                message: translate_error(&err_raw),
                detail: if err_raw.is_empty() {
                    None
                } else {
                    Some(err_raw)
                },
            }
        }
        Err(e) => TestConnectionResult {
            ok: false,
            message: format!("无法执行连接测试: {e}"),
            detail: None,
        },
    }
}

fn make_error_record(
    id: String,
    timestamp: String,
    target_name: &str,
    trigger: &str,
    mode_label: &str,
    duration_ms: u64,
    summary: String,
    error_detail: Option<String>,
) -> SyncRecord {
    SyncRecord {
        id,
        timestamp,
        target_name: target_name.to_string(),
        trigger: trigger.to_string(),
        mode: mode_label.to_string(),
        status: "error".to_string(),
        transferred_files: 0,
        deleted_or_archived: 0,
        checked_files: 0,
        transferred_bytes: 0,
        duration_ms,
        summary,
        error_detail,
    }
}

fn sync_target_name(cfg: &AppConfig, folder: &SyncFolder, target: &CloudTarget) -> String {
    if cfg.folders.len() > 1 {
        format!("{} → {}", folder.name, target.name)
    } else {
        target.name.clone()
    }
}

pub async fn run_sync_with_progress<F>(
    cfg: &AppConfig,
    folder: &SyncFolder,
    target: &CloudTarget,
    trigger: &str,
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    run_sync_with_progress_filtered(cfg, folder, target, trigger, None, job_ctrl, on_progress).await
}

/// 执行单目录同步；传入 `only_rel_paths` 时仅对变动的少量文件做 `--files-from-raw --no-traverse` 精准增量上传，跳过整棵云端目录树扫描。
pub async fn run_sync_with_progress_filtered<F>(
    cfg: &AppConfig,
    folder: &SyncFolder,
    target: &CloudTarget,
    trigger: &str,
    only_rel_paths: Option<&[String]>,
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let is_targeted_files = only_rel_paths.is_some_and(|p| !p.is_empty());
    let mode_label = if is_targeted_files {
        if target.history_enabled {
            "精准增量 · 含回收站".to_string()
        } else {
            "精准增量上传".to_string()
        }
    } else {
        target.behavior_label().to_string()
    };
    let id = Local::now().format("%Y%m%d%H%M%S%3f").to_string();
    let target_name = sync_target_name(cfg, folder, target);
    let subdir = folder.sanitized_remote_subdir();

    if subdir.is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target_name,
            trigger,
            &mode_label,
            started.elapsed().as_millis() as u64,
            "云端子目录名不能为空，请编辑该文件夹并设置云端子目录".to_string(),
            None,
        );
    }

    if !folder.is_download_only() && !Path::new(folder.local_dir.trim()).is_dir() {
        return make_error_record(
            id,
            timestamp,
            &target_name,
            trigger,
            &mode_label,
            started.elapsed().as_millis() as u64,
            "本地同步文件夹不存在，请检查路径设置".to_string(),
            Some(format!("路径无效: {}", folder.local_dir)),
        );
    }

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                started.elapsed().as_millis() as u64,
                e,
                None,
            );
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, &subdir) {
        Ok(s) => s,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                started.elapsed().as_millis() as u64,
                e,
                None,
            );
        }
    };

    on_progress(SyncProgressEvent {
        phase: "preparing".to_string(),
        target_name: target_name.clone(),
        trigger: trigger.to_string(),
        current_file: if folder.is_download_only() {
            format!("正在从 [{}] 拉取文件差异...", target.name)
        } else if is_targeted_files {
            format!("正在精准同步变动文件到 [{}]...", target.name)
        } else {
            format!("正在连接 [{}] 并对比文件差异...", target.name)
        },
        bytes: 0,
        total_bytes: 0,
        transfers: 0,
        total_transfers: 0,
        checks: 0,
        total_checks: 0,
        deleted_or_archived: 0,
        speed: 0.0,
        eta: None,
        percent: 0.0,
        is_restore: folder.is_download_only(),
    });

    // 本地盘仅用毫秒级原生建目录；远端盘跳过预建 mkdir 直接开跑，仅在真正缺少父目录时自动补建重试。
    if !folder.is_download_only() && target.protocol.trim() == "local" {
        let clean = target.sanitized_remote_dir();
        if let Err(e) = std::fs::create_dir_all(&clean) {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                started.elapsed().as_millis() as u64,
                format!("无法创建目标本地目录 {clean}: {e}"),
                None,
            );
        }
    }

    let (filter_mode, filter_rules) = folder.effective_filter();

    // 单向拉取（云端 → 本地）：仅读取云端同步区并写入本地，绝不反向修改云端。
    if folder.is_download_only() {
        let pull_mode_label = if folder.pull_delete_local {
            "仅拉取镜像 (云端→本地)".to_string()
        } else {
            "仅拉取更新 (云端→本地)".to_string()
        };
        if let Err(e) = std::fs::create_dir_all(folder.local_dir.trim()) {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &pull_mode_label,
                started.elapsed().as_millis() as u64,
                format!("无法创建本地接收目录 {}: {e}", folder.local_dir.trim()),
                None,
            );
        }
        let filter_file_guard = if filter_mode != FolderFilterMode::All && !filter_rules.is_empty() {
            let lines = build_folder_filter_lines(filter_mode, &filter_rules);
            match write_temp_lines_file("flt", &lines) {
                Ok(g) => Some(g),
                Err(e) => {
                    return make_error_record(
                        id,
                        timestamp,
                        &target_name,
                        trigger,
                        &pull_mode_label,
                        started.elapsed().as_millis() as u64,
                        e,
                        None,
                    );
                }
            }
        } else {
            None
        };
        let command = if folder.pull_delete_local { "sync" } else { "copy" };
        let mut args = vec![
            "--config".to_string(),
            NULL_CONFIG.to_string(),
            command.to_string(),
            spec.live_remote.clone(),
            folder.local_dir.trim().to_string(),
        ];
        if let Some(ref guard) = filter_file_guard {
            args.push("--filter-from".to_string());
            args.push(guard.0.to_string_lossy().to_string());
            #[cfg(windows)]
            args.push("--ignore-case".to_string());
        }
        args.extend(transfer_flags_for_target(target));
        let cancel_rx = job_ctrl.begin().await;
        return execute_rclone_transfer(
            &rclone_exe,
            &spec.envs,
            &args,
            &target_name,
            trigger,
            &pull_mode_label,
            false,
            started,
            id,
            timestamp,
            job_ctrl,
            cancel_rx,
            &on_progress,
        )
        .await;
    }

    let filtered_targeted: Option<Vec<String>> = only_rel_paths.filter(|p| !p.is_empty()).map(|paths| {
        if filter_mode == FolderFilterMode::All || filter_rules.is_empty() {
            paths.to_vec()
        } else {
            paths
                .iter()
                .filter(|rel| {
                    SyncFolder::matches_filter_parts(filter_mode, &filter_rules, rel, false, false)
                })
                .cloned()
                .collect()
        }
    });
    if filtered_targeted.as_ref().is_some_and(Vec::is_empty) {
        return SyncRecord {
            id,
            timestamp,
            target_name,
            trigger: trigger.to_string(),
            mode: mode_label,
            status: "success".to_string(),
            transferred_files: 0,
            deleted_or_archived: 0,
            checked_files: 0,
            transferred_bytes: 0,
            duration_ms: started.elapsed().as_millis() as u64,
            summary: "本次变更不在同步过滤规则范围内，已跳过".to_string(),
            error_detail: None,
        };
    }

    let files_list_guard = if let Some(ref paths) = filtered_targeted {
        match write_temp_lines_file("inc", paths) {
            Ok(g) => Some(g),
            Err(e) => {
                return make_error_record(
                    id,
                    timestamp,
                    &target_name,
                    trigger,
                    &mode_label,
                    started.elapsed().as_millis() as u64,
                    e,
                    None,
                );
            }
        }
    } else {
        None
    };

    // rclone 不允许同时使用 --files-from-raw 与 --filter-from；非增量同步且启用了过滤规则时写入临时规则文件。
    let filter_file_guard = if files_list_guard.is_none()
        && filter_mode != FolderFilterMode::All
        && !filter_rules.is_empty()
    {
        let lines = build_folder_filter_lines(filter_mode, &filter_rules);
        match write_temp_lines_file("flt", &lines) {
            Ok(g) => Some(g),
            Err(e) => {
                return make_error_record(
                    id,
                    timestamp,
                    &target_name,
                    trigger,
                    &mode_label,
                    started.elapsed().as_millis() as u64,
                    e,
                    None,
                );
            }
        }
    } else {
        None
    };

    // 精准单文件同步使用 copy --files-from-raw --no-traverse，避免整棵目录树遍历与误删其他文件。
    let command = if is_targeted_files || !target.sync_deletions {
        "copy"
    } else {
        "sync"
    };
    let mut args = vec![
        "--config".to_string(),
        NULL_CONFIG.to_string(),
        command.to_string(),
        folder.local_dir.trim().to_string(),
        spec.live_remote.clone(),
    ];
    if let Some(ref guard) = files_list_guard {
        args.push("--files-from-raw".to_string());
        args.push(guard.0.to_string_lossy().to_string());
        args.push("--no-traverse".to_string());
    } else if let Some(ref guard) = filter_file_guard {
        args.push("--filter-from".to_string());
        args.push(guard.0.to_string_lossy().to_string());
        #[cfg(windows)]
        args.push("--ignore-case".to_string());
    }
    if target.history_enabled {
        let stamp = Local::now().format("%Y-%m-%d_%H%M%S");
        args.push("--backup-dir".to_string());
        args.push(format!("{}/{stamp}", spec.history_remote));
    }

    args.extend(transfer_flags_for_target(target));

    let cancel_rx = job_ctrl.begin().await;
    let mut record = execute_rclone_transfer(
        &rclone_exe,
        &spec.envs,
        &args,
        &target_name,
        trigger,
        &mode_label,
        false,
        started,
        id.clone(),
        timestamp.clone(),
        job_ctrl.clone(),
        cancel_rx,
        &on_progress,
    )
    .await;

    // 首次接入全新空白网盘（尤其是 WebDAV/S3）若因父目录/桶不存在失败，自动补建目录并重试一次。
    if record.status != "success"
        && record.status != "cancelled"
        && target.protocol.trim() != "local"
        && looks_like_missing_parent_dir(&record)
    {
        forget_target_ensured_dirs(&target.id);
        let mut retry_cancel = job_ctrl.begin().await;
        match ensure_target_dirs_impl(
            &rclone_exe,
            &spec,
            target,
            target.history_enabled,
            Some((&job_ctrl, &mut retry_cancel)),
        )
        .await
        {
            Ok(()) => {
                let retry_rx = job_ctrl.begin().await;
                record = execute_rclone_transfer(
                    &rclone_exe,
                    &spec.envs,
                    &args,
                    &target_name,
                    trigger,
                    &mode_label,
                    false,
                    started,
                    id,
                    timestamp,
                    job_ctrl,
                    retry_rx,
                    &on_progress,
                )
                .await;
            }
            Err(err) if err == "CANCELLED" => {
                job_ctrl.clear().await;
                record = make_cancelled_record(
                    id,
                    timestamp,
                    &target_name,
                    trigger,
                    &mode_label,
                    started.elapsed().as_millis() as u64,
                );
            }
            Err(_) => {
                job_ctrl.clear().await;
            }
        }
    }

    let retention_days = target.clamped_retention_days();
    let max_versions = target.clamped_max_versions();
    let prune_key = format!("{}|{}", target.id, subdir);
    if record.status == "success"
        && target.history_enabled
        && (retention_days > 0 || max_versions > 0)
    {
        if let Some(prune_guard) =
            try_begin_sync_history_prune(&prune_key, record.deleted_or_archived > 0)
        {
            // 回收站清理放入后台异步执行，同目标同目录不重叠启动，完成后再记录 6 小时冷却时间。
            let exe_bg = rclone_exe.clone();
            let envs_bg = spec.envs.clone();
            let hist_bg = spec.history_remote.clone();
            tokio::spawn(async move {
                let _guard = prune_guard;
                if prune_history_remote(
                    &exe_bg,
                    &envs_bg,
                    &hist_bg,
                    retention_days,
                    max_versions,
                    Local::now().naive_local(),
                )
                .await
                .is_ok()
                {
                    mark_sync_history_pruned(&prune_key);
                }
            });
        }
    }

    record
}

fn escape_rclone_filter_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 为多层白名单 / 黑名单生成 rclone 过滤规则（目录规则以 `/` 结尾，自动实现目录级剪枝）。
pub fn build_folder_filter_lines(mode: FolderFilterMode, rules: &[String]) -> Vec<String> {
    if mode == FolderFilterMode::All {
        return Vec::new();
    }
    let normalized = SyncFolder::normalize_rule_list(rules);
    if normalized.is_empty() {
        return Vec::new();
    }
    let prefix = match mode {
        FolderFilterMode::Include => '+',
        FolderFilterMode::Exclude => '-',
        FolderFilterMode::All => return Vec::new(),
    };
    let mut lines = Vec::with_capacity(normalized.len() + 1);
    for rule in normalized {
        if let Some(dir_path) = rule.strip_suffix('/') {
            lines.push(format!("{prefix} /{}/**", escape_rclone_filter_literal(dir_path)));
        } else {
            lines.push(format!("{prefix} /{}", escape_rclone_filter_literal(&rule)));
        }
    }
    match mode {
        FolderFilterMode::Include => lines.push("- **".to_string()),
        FolderFilterMode::Exclude => lines.push("+ **".to_string()),
        FolderFilterMode::All => {}
    }
    lines
}

/// 兼容旧调用的一级子目录白名单过滤规则构造器。
pub fn build_include_subdir_filter_lines(include_subdirs: &[String]) -> Vec<String> {
    let rules: Vec<String> = include_subdirs
        .iter()
        .filter(|s| SyncFolder::is_valid_include_subdir(s))
        .map(|s| format!("{s}/"))
        .collect();
    build_folder_filter_lines(FolderFilterMode::Include, &rules)
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_lines_file(prefix: &str, lines: &[String]) -> Result<TempFileGuard, String> {
    let mut rand_bytes = [0u8; 8];
    getrandom::fill(&mut rand_bytes).map_err(|e| format!("生成临时文件失败: {e}"))?;
    let hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let path = std::env::temp_dir().join(format!(
        "rcloneflash_{prefix}_{}_{hex}.txt",
        std::process::id()
    ));
    let mut file = std::fs::File::create(&path).map_err(|e| format!("创建临时清单失败: {e}"))?;
    for line in lines {
        file.write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|e| format!("写入临时清单失败: {e}"))?;
    }
    Ok(TempFileGuard(path))
}

/// 根据归档时间戳目录名（YYYY-MM-DD_HHMMSS）计算过期项，并按单文件保留最近 N 个版本。
pub fn select_expired_history_paths(
    paths: &[String],
    now: NaiveDateTime,
    retention_days: u64,
    max_versions: u32,
) -> Vec<String> {
    if retention_days == 0 && max_versions == 0 {
        return Vec::new();
    }
    let retention_secs = (retention_days as i64).saturating_mul(86_400);
    let mut to_delete = Vec::new();
    let mut kept_by_file: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    for full_path in paths {
        let normalized = full_path.replace('\\', "/");
        let Some((stamp, rel)) = normalized.split_once('/') else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let Ok(archived_at) = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H%M%S") else {
            continue;
        };
        if retention_days > 0 {
            let age_secs = now.signed_duration_since(archived_at).num_seconds();
            if age_secs >= retention_secs {
                to_delete.push(normalized);
                continue;
            }
        }
        if max_versions > 0 {
            kept_by_file
                .entry(rel.to_string())
                .or_default()
                .push((stamp.to_string(), normalized));
        }
    }

    if max_versions > 0 {
        let keep = max_versions as usize;
        for mut versions in kept_by_file.into_values() {
            // YYYY-MM-DD_HHMMSS 字典序倒排即最新归档在前。
            versions.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, path) in versions.into_iter().skip(keep) {
                to_delete.push(path);
            }
        }
    }

    to_delete.sort();
    to_delete.dedup();
    to_delete
}

pub async fn prune_history_remote(
    rclone_exe: &Path,
    envs: &[(String, String)],
    history_remote: &str,
    retention_days: u64,
    max_versions: u32,
    now: NaiveDateTime,
) -> Result<usize, String> {
    if retention_days == 0 && max_versions == 0 {
        return Ok(0);
    }

    let mut ls_cmd = Command::new(rclone_exe);
    ls_cmd
        .args([
            "--config",
            NULL_CONFIG,
            "lsjson",
            history_remote,
            "--recursive",
            "--files-only",
            "--no-mimetype",
            "--contimeout",
            "12s",
            "--timeout",
            "30s",
            "--retries",
            "2",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_tokio_cmd(&mut ls_cmd);
    for (k, v) in envs {
        ls_cmd.env(k, v);
    }

    let ls_out = ls_cmd
        .output()
        .await
        .map_err(|e| format!("读取回收站清单失败: {e}"))?;
    if !ls_out.status.success() {
        let err = String::from_utf8_lossy(&ls_out.stderr);
        if is_remote_not_found(&err) {
            return Ok(0);
        }
        return Err(translate_error(&err));
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct HistEntry {
        path: String,
    }
    let entries: Vec<HistEntry> = serde_json::from_slice(&ls_out.stdout).unwrap_or_default();
    let all_paths: Vec<String> = entries.into_iter().map(|e| e.path).collect();
    let expired = select_expired_history_paths(&all_paths, now, retention_days, max_versions);
    if expired.is_empty() {
        return Ok(0);
    }

    let count = expired.len();
    let list_file = write_temp_lines_file("prune", &expired)?;

    let mut del_cmd = Command::new(rclone_exe);
    del_cmd
        .args([
            "--config",
            NULL_CONFIG,
            "delete",
            history_remote,
            "--files-from-raw",
            &list_file.0.to_string_lossy(),
            "--contimeout",
            "12s",
            "--timeout",
            "30s",
            "--retries",
            "2",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_tokio_cmd(&mut del_cmd);
    for (k, v) in envs {
        del_cmd.env(k, v);
    }

    let del_out = del_cmd
        .output()
        .await
        .map_err(|e| format!("清理过期旧版本失败: {e}"))?;
    if !del_out.status.success() {
        let err = String::from_utf8_lossy(&del_out.stderr).trim().to_string();
        return Err(translate_error(&err));
    }

    let mut rmd_cmd = Command::new(rclone_exe);
    rmd_cmd
        .args([
            "--config",
            NULL_CONFIG,
            "rmdirs",
            history_remote,
            "--leave-root",
            "--contimeout",
            "12s",
            "--timeout",
            "20s",
            "--retries",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_tokio_cmd(&mut rmd_cmd);
    for (k, v) in envs {
        rmd_cmd.env(k, v);
    }
    let _ = rmd_cmd.output().await;
    Ok(count)
}

pub async fn prune_target_history_at(
    cfg: &AppConfig,
    target: &CloudTarget,
    subdir: &str,
    now: NaiveDateTime,
) -> Result<usize, String> {
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, subdir)?;
    prune_history_remote(
        &rclone_exe,
        &spec.envs,
        &spec.history_remote,
        target.clamped_retention_days(),
        target.clamped_max_versions(),
        now,
    )
    .await
}

pub async fn run_bisync_with_progress<F>(
    cfg: &AppConfig,
    folder: &SyncFolder,
    target: &CloudTarget,
    data_dir: &Path,
    trigger: &str,
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mode_label = "主盘双向同步".to_string();
    let id = Local::now().format("%Y%m%d%H%M%S%3f").to_string();
    let target_name = sync_target_name(cfg, folder, target);
    let subdir = folder.sanitized_remote_subdir();

    if subdir.is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target_name,
            trigger,
            &mode_label,
            started.elapsed().as_millis() as u64,
            "云端子目录名不能为空，请编辑该文件夹并设置云端子目录".to_string(),
            None,
        );
    }

    if !folder.is_download_only() && !Path::new(folder.local_dir.trim()).is_dir() {
        return make_error_record(
            id,
            timestamp,
            &target_name,
            trigger,
            &mode_label,
            started.elapsed().as_millis() as u64,
            "本地同步文件夹不存在，请检查路径设置".to_string(),
            None,
        );
    }

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                0,
                e,
                None,
            );
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, &subdir) {
        Ok(s) => s,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                0,
                e,
                None,
            );
        }
    };

    on_progress(SyncProgressEvent {
        phase: "preparing".to_string(),
        target_name: target_name.clone(),
        trigger: trigger.to_string(),
        current_file: format!("正在与主盘 [{}] 双向比对差异...", target.name),
        bytes: 0,
        total_bytes: 0,
        transfers: 0,
        total_transfers: 0,
        checks: 0,
        total_checks: 0,
        deleted_or_archived: 0,
        speed: 0.0,
        eta: None,
        percent: 0.0,
        is_restore: false,
    });

    let mut cancel_rx = job_ctrl.begin().await;
    let dir_cache_key = ensured_dir_cache_key(cfg, target, &subdir, true);
    let need_mkdir = target.protocol.trim() == "local" || !is_dir_ensured(&dir_cache_key);

    if need_mkdir {
        if let Err(err) = ensure_target_dirs_impl(
            &rclone_exe,
            &spec,
            target,
            true,
            Some((&job_ctrl, &mut cancel_rx)),
        )
        .await
        {
            job_ctrl.clear().await;
            if err == "CANCELLED" {
                return make_cancelled_record(
                    id,
                    timestamp,
                    &target_name,
                    trigger,
                    &mode_label,
                    started.elapsed().as_millis() as u64,
                );
            }
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                started.elapsed().as_millis() as u64,
                format!("初始化主盘目录失败：{err}"),
                Some(err),
            );
        }
        mark_dir_ensured(dir_cache_key.clone());
    }

    let bisync_workdir = data_dir.join("bisync").join(format!("{}_{}", target.id, folder.id));
    if let Err(e) = std::fs::create_dir_all(&bisync_workdir) {
        job_ctrl.clear().await;
        return make_error_record(
            id,
            timestamp,
            &target_name,
            trigger,
            &mode_label,
            started.elapsed().as_millis() as u64,
            format!("创建双向同步状态目录失败: {e}"),
            None,
        );
    }

    let (filter_mode, filter_rules) = folder.effective_filter();
    let mode_tag = match filter_mode {
        FolderFilterMode::All => "all",
        FolderFilterMode::Include => "include",
        FolderFilterMode::Exclude => "exclude",
    };
    let pair_key = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        folder.local_dir.trim(),
        target.protocol.trim(),
        target.sanitized_remote_dir(),
        cfg.crypt_enabled,
        subdir,
        mode_tag,
        filter_rules.join("\u{001f}")
    );
    let pair_key_path = bisync_workdir.join(".pair_key");
    let prev_key = std::fs::read_to_string(&pair_key_path).unwrap_or_default();
    if !prev_key.is_empty() && prev_key != pair_key {
        if let Ok(entries) = std::fs::read_dir(&bisync_workdir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    if ext == "lst" || ext == "lck" || ext == "md5" {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }
    let _ = std::fs::write(&pair_key_path, pair_key.as_bytes());

    let filters_file_path = bisync_workdir.join("filters.txt");
    let filters_file_arg = if filter_mode != FolderFilterMode::All && !filter_rules.is_empty() {
        let lines = build_folder_filter_lines(filter_mode, &filter_rules);
        if let Err(e) = std::fs::write(&filters_file_path, format!("{}\n", lines.join("\n"))) {
            job_ctrl.clear().await;
            return make_error_record(
                id,
                timestamp,
                &target_name,
                trigger,
                &mode_label,
                started.elapsed().as_millis() as u64,
                format!("写入双向同步过滤规则失败: {e}"),
                None,
            );
        }
        Some(filters_file_path.to_string_lossy().to_string())
    } else {
        let _ = std::fs::remove_file(&filters_file_path);
        let _ = std::fs::remove_file(bisync_workdir.join("filters.txt.md5"));
        None
    };

    let has_prior_listing = std::fs::read_dir(&bisync_workdir)
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext == "lst")
            })
        })
        .unwrap_or(false);

    let stamp = Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let mut args = vec![
        "--config".to_string(),
        NULL_CONFIG.to_string(),
        "bisync".to_string(),
        folder.local_dir.trim().to_string(),
        spec.live_remote.clone(),
        "--workdir".to_string(),
        bisync_workdir.to_string_lossy().to_string(),
        "--backup-dir2".to_string(),
        format!("{}/{stamp}", spec.history_remote),
        "--conflict-resolve".to_string(),
        "newer".to_string(),
        "--conflict-suffix".to_string(),
        "conflict".to_string(),
        "--resilient".to_string(),
        "--recover".to_string(),
    ];
    if let Some(flt_path) = filters_file_arg {
        args.push("--filters-file".to_string());
        args.push(flt_path);
        #[cfg(windows)]
        args.push("--ignore-case".to_string());
    }

    if !has_prior_listing {
        args.push("--resync".to_string());
        args.push("--resync-mode".to_string());
        args.push("newer".to_string());
    }

    args.extend(transfer_flags_for_target(target));

    let record = execute_rclone_transfer(
        &rclone_exe,
        &spec.envs,
        &args,
        &target_name,
        trigger,
        &mode_label,
        false,
        started,
        id,
        timestamp,
        job_ctrl,
        cancel_rx,
        on_progress,
    )
    .await;

    if record.status == "cancelled" {
        if let Ok(entries) = std::fs::read_dir(&bisync_workdir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("lck") {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }

    let retention_days = target.clamped_retention_days();
    let max_versions = target.clamped_max_versions();
    if record.status == "success" && (retention_days > 0 || max_versions > 0) {
        let _ = prune_history_remote(
            &rclone_exe,
            &spec.envs,
            &spec.history_remote,
            retention_days,
            max_versions,
            Local::now().naive_local(),
        )
        .await;
    }

    record
}

fn is_remote_not_found(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("directory not found")
        || lower.contains("object not found")
        || lower.contains("not found")
        || lower.contains("doesn't exist")
        || lower.contains("no such file or directory")
}

pub fn sanitize_cloud_rel_path(raw: &str) -> Result<String, String> {
    if raw.contains('\\') {
        return Err("云端路径包含不支持的反斜杠字符".to_string());
    }
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.chars().any(|c| c.is_control()) {
            return Err("云端路径包含非法目录段".to_string());
        }
        segments.push(seg);
    }
    Ok(segments.join("/"))
}

fn validate_single_cloud_name(raw: &str) -> Result<String, String> {
    // 保留云端条目的原始首尾空格，防止改写文件名后误操作同名兄弟对象。
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.contains('/')
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control())
    {
        return Err("文件或文件夹名称不合法".to_string());
    }
    Ok(raw.to_string())
}

fn join_area_remote(spec: &TargetEnvSpec, area: CloudArea, clean_rel: &str) -> String {
    let root = match area {
        CloudArea::Sync => &spec.sync_root,
        CloudArea::Storage => &spec.storage_root,
        CloudArea::History => &spec.history_root,
    };
    if clean_rel.is_empty() {
        root.clone()
    } else {
        format!("{root}/{clean_rel}")
    }
}

fn check_crypt_ready(cfg: &AppConfig) -> Result<(), String> {
    if cfg.crypt_enabled && cfg.crypt_password.trim().is_empty() {
        return Err("已开启端到端加密，请先到「设置」填写或生成加密主密码".to_string());
    }
    Ok(())
}

fn rcd_join_area_root(roots: &crate::rcd::RcdRoots, area: CloudArea, clean_rel: &str) -> String {
    let root = match area {
        CloudArea::Sync => &roots.sync_root,
        CloudArea::Storage => &roots.storage_root,
        CloudArea::History => &roots.history_root,
    };
    if clean_rel.is_empty() {
        root.clone()
    } else {
        format!("{root}/{clean_rel}")
    }
}

fn sort_and_build_cloud_items(
    raw_items: Vec<(String, i64, String, bool)>,
    area: CloudArea,
    clean_rel: &str,
) -> Vec<RemoteFileItem> {
    let mut items: Vec<RemoteFileItem> = raw_items
        .into_iter()
        .map(|(name, size, mod_time, is_dir)| {
            let rel_full = if clean_rel.is_empty() {
                name.clone()
            } else {
                format!("{clean_rel}/{name}")
            };
            RemoteFileItem {
                path: rel_full,
                name,
                size,
                mod_time,
                is_dir,
            }
        })
        .collect();

    // 回收站时间戳层按最新归档倒序排，其余按文件夹在前、名称升序排。
    let all_dirs_are_stamps = area == CloudArea::History
        && !items.is_empty()
        && items.iter().all(|i| {
            i.is_dir && NaiveDateTime::parse_from_str(&i.name, "%Y-%m-%d_%H%M%S").is_ok()
        });

    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                if all_dirs_are_stamps {
                    b.name.cmp(&a.name)
                } else {
                    a.name.to_lowercase().cmp(&b.name.to_lowercase())
                }
            })
    });
    items
}

/// 懒加载浏览指定云端区域的单层目录内容（不递归全盘）；优先走按需 rcd 长连接消除进程冷启与 TLS 握手开销。
pub async fn browse_cloud_dir(
    cfg: &AppConfig,
    target: &CloudTarget,
    area: CloudArea,
    rel_path: &str,
) -> Result<Vec<RemoteFileItem>, String> {
    check_crypt_ready(cfg)?;
    let clean_rel = sanitize_cloud_rel_path(rel_path)?;
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;

    // 优先通过按需唤醒的 rclone rcd 复用长连接直接查询，大幅压缩浏览延迟。
    let rcd = crate::rcd::rcd_manager();
    match rcd
        .call_sync(&rclone_exe, cfg, target, "operations/list", |roots| {
            serde_json::json!({
                "fs": rcd_join_area_root(roots, area, &clean_rel),
                "remote": "",
                "opt": { "noMimeType": true }
            })
        })
        .await
    {
        Ok(val) => {
            if let Some(arr) = val.get("list").and_then(serde_json::Value::as_array) {
                let raw_items = arr
                    .iter()
                    .filter_map(|v| {
                        let name = v.get("Name")?.as_str()?.to_string();
                        let size = v.get("Size").and_then(serde_json::Value::as_i64).unwrap_or(0);
                        let mod_time = v
                            .get("ModTime")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let is_dir = v
                            .get("IsDir")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        Some((name, size, mod_time, is_dir))
                    })
                    .collect();
                return Ok(sort_and_build_cloud_items(raw_items, area, &clean_rel));
            }
            // 返回结构缺少 list 字段时不误判为空目录，透明回退 CLI 重新读取。
        }
        Err(e) if e.is_not_found() => return Ok(Vec::new()),
        Err(e) if e.status != 0 => return Err(e.translated()),
        Err(_) => {
            // 本地加速引擎不可用时透明回退 CLI，保证可用性。
        }
    }

    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    let remote = join_area_remote(&spec, area, &clean_rel);

    let mut cmd = Command::new(&rclone_exe);
    cmd.args([
        "--config",
        NULL_CONFIG,
        "lsjson",
        &remote,
        "--no-mimetype",
        "--contimeout",
        "15s",
        "--timeout",
        "30s",
        "--retries",
        "2",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);
    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }

    let out = cmd
        .output()
        .await
        .map_err(|e| format!("读取云端目录失败: {e}"))?;
    if !out.status.success() {
        let err_raw = String::from_utf8_lossy(&out.stderr).to_string();
        if is_remote_not_found(&err_raw) {
            return Ok(Vec::new());
        }
        return Err(translate_error(&err_raw));
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct RawEntry {
        name: String,
        size: i64,
        mod_time: String,
        is_dir: bool,
    }
    let raw_items: Vec<RawEntry> =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("解析云端目录失败: {e}"))?;

    let tuples = raw_items
        .into_iter()
        .map(|i| (i.name, i.size, i.mod_time, i.is_dir))
        .collect();
    Ok(sort_and_build_cloud_items(tuples, area, &clean_rel))
}

/// 在独立仓库（storage/）中新建文件夹。
pub async fn create_storage_dir(
    cfg: &AppConfig,
    target: &CloudTarget,
    parent_rel_path: &str,
    folder_name: &str,
) -> Result<(), String> {
    check_crypt_ready(cfg)?;
    let clean_parent = sanitize_cloud_rel_path(parent_rel_path)?;
    let trimmed = folder_name.trim();
    let clean_name = SyncFolder::sanitize_subdir_segment(trimmed);
    if trimmed.is_empty() || clean_name.is_empty() || clean_name != trimmed {
        return Err("文件夹名称不合法，不能包含斜杠、特殊符号或保留名".to_string());
    }

    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let full_rel = if clean_parent.is_empty() {
        clean_name
    } else {
        format!("{clean_parent}/{clean_name}")
    };

    if target.protocol.trim() == "local" {
        let _ = std::fs::create_dir_all(target.sanitized_remote_dir());
    }

    let rcd = crate::rcd::rcd_manager();
    match rcd
        .call_sync(&rclone_exe, cfg, target, "operations/mkdir", |roots| {
            serde_json::json!({
                "fs": roots.storage_root,
                "remote": full_rel,
            })
        })
        .await
    {
        Ok(_) => return Ok(()),
        Err(e) if e.status != 0 && !e.is_not_found() => {
            // 若是缺少远端根目录等 404/409 问题则回退下面完整补建，其余明确权限/限流错直接返回。
            let lower = e.raw.to_ascii_lowercase();
            if !lower.contains("409") && !lower.contains("conflict") && !lower.contains("nosuchbucket") {
                return Err(e.translated());
            }
        }
        Err(_) => {}
    }

    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    ensure_base_remote_dirs(&rclone_exe, &spec, target, None).await?;
    ensure_remote_subpath_dirs(&rclone_exe, &spec.envs, &spec.storage_root, &full_rel, None).await
}

/// 执行单次 rclone 轻操作并支持通过 ActiveJobControl 中途取消。
async fn run_rclone_op_with_cancel(
    rclone_exe: &Path,
    envs: &[(String, String)],
    args: &[&str],
    err_prefix: &str,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
    if let Some((_, rx)) = ctrl.as_ref() {
        if *rx.borrow() {
            return Err("CANCELLED".to_string());
        }
    }

    let mut cmd = Command::new(rclone_exe);
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|e| format!("{err_prefix}: {e}"))?;
    if let Some((jc, _)) = ctrl.as_ref() {
        jc.set_pid(child.id()).await;
    }

    let stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let status = if let Some((jc, rx)) = ctrl.as_mut() {
        loop {
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        if let Some(pid) = child.id() {
                            kill_process_tree(pid);
                        }
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        jc.set_pid(None).await;
                        stderr_task.abort();
                        return Err("CANCELLED".to_string());
                    }
                }
                res = child.wait() => break res,
            }
        }
    } else {
        child.wait().await
    }
    .map_err(|e| format!("{err_prefix}: {e}"))?;

    if let Some((jc, _)) = ctrl.as_ref() {
        jc.set_pid(None).await;
    }

    if !status.success() {
        let err_raw = stderr_task.await.unwrap_or_default();
        return Err(translate_error(err_raw.trim()));
    }
    Ok(())
}

/// 删除独立仓库（storage/）中的文件或文件夹；若当前目标启用了回收站，则先移入 history/storage/。
pub async fn delete_storage_items(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
) -> Result<usize, String> {
    delete_storage_items_with_progress(cfg, target, base_rel_path, items, None, true, |_| {}).await
}

/// 后台异步清理指定目标的独立仓库回收站超期/超版本旧文件（不阻塞前台交互）。
pub async fn prune_storage_history_for_target(cfg: AppConfig, target: CloudTarget) {
    if !target.history_enabled {
        return;
    }
    let retention_days = target.clamped_retention_days();
    let max_versions = target.clamped_max_versions();
    if retention_days == 0 && max_versions == 0 {
        return;
    }
    let Ok(rclone_exe) = find_rclone_exe_with_override(&cfg.rclone_path) else {
        return;
    };
    let Ok(spec) = build_target_envs(&rclone_exe, &cfg, &target, "") else {
        return;
    };
    let _ = prune_history_remote(
        &rclone_exe,
        &spec.envs,
        &spec.history_storage_root,
        retention_days,
        max_versions,
        Local::now().naive_local(),
    )
    .await;
}

/// 带实时步骤进度与取消支持的独立仓库删除（支持移入回收站或永久删除）。
pub async fn delete_storage_items_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
    job_ctrl: Option<Arc<ActiveJobControl>>,
    prune_inline: bool,
    on_progress: F,
) -> Result<usize, String>
where
    F: Fn(SyncProgressEvent),
{
    check_crypt_ready(cfg)?;
    if items.is_empty() {
        return Err("请先勾选要删除的文件或文件夹".to_string());
    }
    let clean_base = sanitize_cloud_rel_path(base_rel_path)?;
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    let stamp = Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let total = items.len();
    let trigger = if target.history_enabled {
        "移入回收站".to_string()
    } else {
        "永久删除".to_string()
    };

    let emit = |percent: f64, done: usize, action: String| {
        on_progress(SyncProgressEvent {
            phase: "deleting".to_string(),
            target_name: target.name.clone(),
            trigger: trigger.clone(),
            current_file: action,
            bytes: 0,
            total_bytes: 0,
            transfers: done as u64,
            total_transfers: total as u64,
            checks: 0,
            total_checks: 0,
            deleted_or_archived: done as u64,
            speed: 0.0,
            eta: None,
            percent,
            is_restore: false,
        });
    };

    let mut cancel_rx = match job_ctrl.as_ref() {
        Some(jc) => Some(jc.begin().await),
        None => None,
    };

    let mut deleted = 0usize;
    let rcd = crate::rcd::rcd_manager();
    let mut cli_dirs_ready = false;
    let res: Result<usize, String> = async {
        emit(
            5.0,
            0,
            if target.history_enabled {
                "正在连接云端准备移入回收站...".to_string()
            } else {
                "正在连接云端准备永久删除...".to_string()
            },
        );

        for (idx, item) in items.iter().enumerate() {
            let clean_name = validate_single_cloud_name(&item.name)?;
            let rel_item = if clean_base.is_empty() {
                clean_name.clone()
            } else {
                format!("{clean_base}/{clean_name}")
            };
            let start_pct = 12.0 + (idx as f64 / total as f64) * 73.0;
            let action = if target.history_enabled {
                format!("正在移入回收站 ({}/{}): {}", idx + 1, total, clean_name)
            } else {
                format!("正在永久删除 ({}/{}): {}", idx + 1, total, clean_name)
            };
            emit(start_pct, deleted, action);

            // 优先走按需 rcd 长连接直接执行移动或删除，无需预建 mkdir 与重复进程冷启。
            let rcd_res = {
                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                let ctrl_opt = ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx));
                if target.history_enabled {
                    if item.is_dir {
                        rcd.call_cancellable(&rclone_exe, cfg, target, "sync/move", ctrl_opt, |roots| {
                            let src_fs = format!("{}/{rel_item}", roots.storage_root);
                            let dst_fs = format!("{}/{stamp}/{rel_item}", roots.history_storage_root);
                            serde_json::json!({
                                "srcFs": src_fs,
                                "dstFs": dst_fs,
                                "createEmptySrcDirs": true,
                                "deleteEmptySrcDirs": true,
                            })
                        })
                        .await
                    } else {
                        rcd.call_cancellable(&rclone_exe, cfg, target, "operations/movefile", ctrl_opt, |roots| {
                            let src_fs = if clean_base.is_empty() {
                                roots.storage_root.clone()
                            } else {
                                format!("{}/{clean_base}", roots.storage_root)
                            };
                            let dst_fs = if clean_base.is_empty() {
                                format!("{}/{stamp}", roots.history_storage_root)
                            } else {
                                format!("{}/{stamp}/{clean_base}", roots.history_storage_root)
                            };
                            serde_json::json!({
                                "srcFs": src_fs,
                                "srcRemote": clean_name,
                                "dstFs": dst_fs,
                                "dstRemote": clean_name,
                            })
                        })
                        .await
                    }
                } else if item.is_dir {
                    rcd.call_cancellable(&rclone_exe, cfg, target, "operations/purge", ctrl_opt, |roots| {
                        serde_json::json!({
                            "fs": roots.storage_root,
                            "remote": rel_item,
                        })
                    })
                    .await
                } else {
                    rcd.call_cancellable(&rclone_exe, cfg, target, "operations/deletefile", ctrl_opt, |roots| {
                        serde_json::json!({
                            "fs": roots.storage_root,
                            "remote": rel_item,
                        })
                    })
                    .await
                }
            };

            let need_cli_fallback = match rcd_res {
                Ok(_) => false,
                Err(e) if e.raw == "CANCELLED" => return Err("CANCELLED".to_string()),
                Err(e) if e.status == 0 && !e.submitted => true,
                Err(e) if e.status == 0 => {
                    return Err(format!(
                        "云端删除请求已发出但连接中断（{}），请刷新当前目录确认是否已生效后再操作",
                        e.translated()
                    ));
                }
                Err(e) => return Err(e.translated()),
            };

            if need_cli_fallback {
                let src_remote = format!("{}/{rel_item}", spec.storage_root);
                if target.history_enabled && !cli_dirs_ready {
                    let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                    ensure_base_remote_dirs(
                        &rclone_exe,
                        &spec,
                        target,
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                    let hist_base_rel = if clean_base.is_empty() {
                        format!("storage/{stamp}")
                    } else {
                        format!("storage/{stamp}/{clean_base}")
                    };
                    let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                    ensure_remote_subpath_dirs(
                        &rclone_exe,
                        &spec.envs,
                        &spec.history_root,
                        &hist_base_rel,
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                    cli_dirs_ready = true;
                }

                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                if target.history_enabled {
                    let dst_remote = format!("{}/{stamp}/{rel_item}", spec.history_storage_root);
                    let mut owned_args = vec![
                        "--config".to_string(),
                        NULL_CONFIG.to_string(),
                        if item.is_dir { "move" } else { "moveto" }.to_string(),
                        src_remote,
                        dst_remote,
                        "--contimeout".to_string(),
                        "15s".to_string(),
                        "--timeout".to_string(),
                        "60s".to_string(),
                        "--retries".to_string(),
                        "2".to_string(),
                    ];
                    if item.is_dir {
                        owned_args.push("--create-empty-src-dirs".to_string());
                        owned_args.push("--delete-empty-src-dirs".to_string());
                    }
                    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
                    run_rclone_op_with_cancel(
                        &rclone_exe,
                        &spec.envs,
                        &arg_refs,
                        "移入回收站失败",
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                } else {
                    let subcmd = if item.is_dir { "purge" } else { "deletefile" };
                    run_rclone_op_with_cancel(
                        &rclone_exe,
                        &spec.envs,
                        &[
                            "--config",
                            NULL_CONFIG,
                            subcmd,
                            &src_remote,
                            "--contimeout",
                            "15s",
                            "--timeout",
                            "60s",
                            "--retries",
                            "2",
                        ],
                        "删除云端项目失败",
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                }
            }

            deleted += 1;
            let done_pct = 12.0 + (deleted as f64 / total as f64) * 73.0;
            let done_msg = if target.history_enabled {
                format!("已移入回收站 ({deleted}/{total}): {clean_name}")
            } else {
                format!("已永久删除 ({deleted}/{total}): {clean_name}")
            };
            emit(done_pct, deleted, done_msg);
        }

        if prune_inline && target.history_enabled {
            let retention_days = target.clamped_retention_days();
            let max_versions = target.clamped_max_versions();
            if retention_days > 0 || max_versions > 0 {
                emit(90.0, deleted, "正在按保留上限检查并清理回收站旧文件...".to_string());
                let _ = prune_history_remote(
                    &rclone_exe,
                    &spec.envs,
                    &spec.history_storage_root,
                    retention_days,
                    max_versions,
                    Local::now().naive_local(),
                )
                .await;
            }
        }

        emit(
            100.0,
            deleted,
            if target.history_enabled {
                format!("已完成：已将 {deleted} 项移入回收站")
            } else {
                format!("已完成：已永久删除 {deleted} 项")
            },
        );
        Ok(deleted)
    }
    .await;

    if let Some(jc) = job_ctrl.as_ref() {
        jc.clear().await;
    }

    if let Err(ref err) = res {
        if err.contains("404") || err.contains("不存在") {
            forget_target_ensured_dirs(&target.id);
        }
    }

    match res {
        Err(e) if e == "CANCELLED" => Err(if deleted > 0 {
            format!("已取消删除（此前已处理 {deleted} / {total} 项）")
        } else {
            "已取消删除操作".to_string()
        }),
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRestoreTarget {
    pub dest_area: CloudArea,
    /// 目标分区下的完整相对路径（含当前条目名），例如 `Work/doc.txt` 或 `important_backup/doc.txt`。
    pub dest_rel_path: String,
    /// 目标分区下的父目录相对路径（不含条目名），例如 `Work` 或 `important_backup`。
    pub dest_parent_rel: String,
    /// 若原位已有同名现役版本，覆盖前归档到 history/<backup_history_sub>/<new_stamp>/<backup_item_parent>/。
    pub backup_history_sub: String,
    /// 在归档时间戳目录下的父相对路径（不含 sync 的 subdir 前缀），用于保持对称结构。
    pub backup_parent_rel: String,
    /// 源时间戳目录路径（如 `storage/2026-12-03_150000` 或 `sync/docs/2026-12-03_150000`），还原后异步清理空目录壳。
    pub stamp_root_rel: String,
    pub src_stamp: String,
}

/// 根据回收站内对称路径反推原始网盘位置（无需本地数据库记录，跨机通用）。
pub fn parse_history_restore_target(
    base_rel_path: &str,
    item_name: &str,
) -> Result<HistoryRestoreTarget, String> {
    let clean_base = sanitize_cloud_rel_path(base_rel_path)?;
    let clean_item = validate_single_cloud_name(item_name)?;
    let segs: Vec<&str> = clean_base.split('/').filter(|s| !s.is_empty()).collect();

    if segs.len() >= 2 && segs[0] == "storage" {
        let stamp = segs[1];
        if NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H%M%S").is_err() {
            return Err("请先进入具体的时间戳归档目录内，再选择要还原的文件或文件夹".to_string());
        }
        let rest = &segs[2..];
        let dest_parent_rel = rest.join("/");
        let dest_rel_path = if dest_parent_rel.is_empty() {
            clean_item
        } else {
            format!("{dest_parent_rel}/{clean_item}")
        };
        return Ok(HistoryRestoreTarget {
            dest_area: CloudArea::Storage,
            dest_rel_path,
            backup_parent_rel: dest_parent_rel.clone(),
            dest_parent_rel,
            backup_history_sub: "storage".to_string(),
            stamp_root_rel: format!("storage/{stamp}"),
            src_stamp: stamp.to_string(),
        });
    }

    if segs.len() >= 3 && segs[0] == "sync" {
        let subdir = segs[1];
        let stamp = segs[2];
        if NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H%M%S").is_err() {
            return Err("请先进入具体的时间戳归档目录内，再选择要还原的文件或文件夹".to_string());
        }
        let rest = &segs[3..];
        let sub_rest = rest.join("/");
        let dest_parent_rel = if sub_rest.is_empty() {
            subdir.to_string()
        } else {
            format!("{subdir}/{sub_rest}")
        };
        let dest_rel_path = format!("{dest_parent_rel}/{clean_item}");
        return Ok(HistoryRestoreTarget {
            dest_area: CloudArea::Sync,
            dest_rel_path,
            dest_parent_rel,
            backup_history_sub: format!("sync/{subdir}"),
            backup_parent_rel: sub_rest,
            stamp_root_rel: format!("sync/{subdir}/{stamp}"),
            src_stamp: stamp.to_string(),
        });
    }

    Err("请先进入具体的时间戳归档目录内，再选择要还原的文件或文件夹".to_string())
}

/// 将回收站中选中的文件或文件夹原位还原到网盘对应分区（走服务端移动，几乎零流量）。
pub async fn restore_history_items(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
) -> Result<usize, String> {
    restore_history_items_with_progress(cfg, target, base_rel_path, items, None, |_| {}).await
}

/// 带实时步骤进度与中途取消支持的回收站原位还原。
pub async fn restore_history_items_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
    job_ctrl: Option<Arc<ActiveJobControl>>,
    on_progress: F,
) -> Result<usize, String>
where
    F: Fn(SyncProgressEvent),
{
    check_crypt_ready(cfg)?;
    if items.is_empty() {
        return Err("请先选择要还原的文件或文件夹".to_string());
    }
    let clean_base = sanitize_cloud_rel_path(base_rel_path)?;
    // 先校验全部条目路径合法性，确保处于合法的时间戳目录内。
    let mut plan = Vec::with_capacity(items.len());
    for item in items {
        let info = parse_history_restore_target(&clean_base, &item.name)?;
        plan.push((item, info));
    }

    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    let total = plan.len();
    let trigger = "回收站还原".to_string();

    let emit = |percent: f64, done: usize, action: String| {
        on_progress(SyncProgressEvent {
            phase: "restoring".to_string(),
            target_name: target.name.clone(),
            trigger: trigger.clone(),
            current_file: action,
            bytes: 0,
            total_bytes: 0,
            transfers: done as u64,
            total_transfers: total as u64,
            checks: 0,
            total_checks: 0,
            deleted_or_archived: 0,
            speed: 0.0,
            eta: None,
            percent,
            is_restore: true,
        });
    };

    let mut cancel_rx = match job_ctrl.as_ref() {
        Some(jc) => Some(jc.begin().await),
        None => None,
    };

    let first_info = plan[0].1.clone();
    let mut now_dt = Local::now();
    if now_dt.format("%Y-%m-%d_%H%M%S").to_string() == first_info.src_stamp {
        now_dt += chrono::Duration::seconds(1);
    }
    let backup_stamp = now_dt.format("%Y-%m-%d_%H%M%S").to_string();

    let mut restored = 0usize;
    let rcd = crate::rcd::rcd_manager();
    let mut cli_dirs_ready = false;
    let res: Result<usize, String> = async {
        emit(5.0, 0, "正在连接云端准备还原...".to_string());

        for (idx, (item, info)) in plan.iter().enumerate() {
            let clean_name = validate_single_cloud_name(&item.name)?;
            let start_pct = 12.0 + (idx as f64 / total as f64) * 80.0;
            emit(
                start_pct,
                restored,
                format!("正在还原 ({}/{}): {}", idx + 1, total, clean_name),
            );

            // 优先走按需 rcd 长连接直接服务端还原，零预建 mkdir 与零重复进程冷启。
            let rcd_res = {
                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                let ctrl_opt = ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx));
                let build_backup_dir = |roots: &crate::rcd::RcdRoots| -> Option<String> {
                    if !target.history_enabled {
                        return None;
                    }
                    let base_bak = if info.backup_parent_rel.is_empty() {
                        format!("{}/{}/{backup_stamp}", roots.history_root, info.backup_history_sub)
                    } else {
                        format!(
                            "{}/{}/{backup_stamp}/{}",
                            roots.history_root, info.backup_history_sub, info.backup_parent_rel
                        )
                    };
                    Some(if item.is_dir {
                        format!("{base_bak}/{clean_name}")
                    } else {
                        base_bak
                    })
                };

                if item.is_dir {
                    rcd.call_cancellable(&rclone_exe, cfg, target, "sync/move", ctrl_opt, |roots| {
                        let src_fs = format!("{}/{clean_base}/{clean_name}", roots.history_root);
                        let dst_fs = rcd_join_area_root(roots, info.dest_area, &info.dest_rel_path);
                        let mut body = serde_json::json!({
                            "srcFs": src_fs,
                            "dstFs": dst_fs,
                            "createEmptySrcDirs": true,
                            "deleteEmptySrcDirs": true,
                        });
                        if let Some(bak) = build_backup_dir(roots) {
                            body["_config"] = serde_json::json!({ "BackupDir": bak });
                        }
                        body
                    })
                    .await
                } else {
                    rcd.call_cancellable(&rclone_exe, cfg, target, "operations/movefile", ctrl_opt, |roots| {
                        let src_fs = format!("{}/{clean_base}", roots.history_root);
                        let dst_fs = rcd_join_area_root(roots, info.dest_area, &info.dest_parent_rel);
                        let mut body = serde_json::json!({
                            "srcFs": src_fs,
                            "srcRemote": clean_name,
                            "dstFs": dst_fs,
                            "dstRemote": clean_name,
                        });
                        if let Some(bak) = build_backup_dir(roots) {
                            body["_config"] = serde_json::json!({ "BackupDir": bak });
                        }
                        body
                    })
                    .await
                }
            };

            let need_cli_fallback = match rcd_res {
                Ok(_) => false,
                Err(e) if e.raw == "CANCELLED" => return Err("CANCELLED".to_string()),
                Err(e) if e.status == 0 && !e.submitted => true,
                Err(e) if e.status == 0 => {
                    return Err(format!(
                        "云端还原请求已发出但连接中断（{}），请刷新当前目录确认是否已生效后再操作",
                        e.translated()
                    ));
                }
                Err(e) => return Err(e.translated()),
            };

            if need_cli_fallback {
                if !cli_dirs_ready {
                    let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                    ensure_base_remote_dirs(
                        &rclone_exe,
                        &spec,
                        target,
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                    let dest_root = match first_info.dest_area {
                        CloudArea::Storage => &spec.storage_root,
                        CloudArea::Sync => &spec.sync_root,
                        CloudArea::History => &spec.history_root,
                    };
                    let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                    ensure_remote_subpath_cached(
                        cfg,
                        target,
                        &rclone_exe,
                        &spec.envs,
                        dest_root,
                        &first_info.dest_parent_rel,
                        ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                    )
                    .await?;
                    cli_dirs_ready = true;
                }

                let src_remote = format!("{}/{clean_base}/{clean_name}", spec.history_root);
                let dst_remote = join_area_remote(&spec, info.dest_area, &info.dest_rel_path);
                let backup_dir_arg = if target.history_enabled {
                    let base_bak = if info.backup_parent_rel.is_empty() {
                        format!("{}/{}/{backup_stamp}", spec.history_root, info.backup_history_sub)
                    } else {
                        format!(
                            "{}/{}/{backup_stamp}/{}",
                            spec.history_root, info.backup_history_sub, info.backup_parent_rel
                        )
                    };
                    Some(if item.is_dir {
                        format!("{base_bak}/{clean_name}")
                    } else {
                        base_bak
                    })
                } else {
                    None
                };

                let mut owned_args: Vec<String> = vec![
                    "--config".to_string(),
                    NULL_CONFIG.to_string(),
                    if item.is_dir { "move" } else { "moveto" }.to_string(),
                    src_remote,
                    dst_remote,
                    "--contimeout".to_string(),
                    "15s".to_string(),
                    "--timeout".to_string(),
                    "60s".to_string(),
                    "--retries".to_string(),
                    "2".to_string(),
                ];
                if item.is_dir {
                    owned_args.push("--create-empty-src-dirs".to_string());
                    owned_args.push("--delete-empty-src-dirs".to_string());
                }
                if let Some(bak) = backup_dir_arg {
                    owned_args.push("--backup-dir".to_string());
                    owned_args.push(bak);
                }
                let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                run_rclone_op_with_cancel(
                    &rclone_exe,
                    &spec.envs,
                    &arg_refs,
                    "还原回收站项目失败",
                    ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                )
                .await?;
            }

            restored += 1;
            let done_pct = 12.0 + (restored as f64 / total as f64) * 80.0;
            emit(
                done_pct,
                restored,
                format!("已还原 ({restored}/{total}): {clean_name}"),
            );
        }

        emit(100.0, restored, format!("已完成：已还原 {restored} 项到网盘原位置"));
        Ok(restored)
    }
    .await;

    if let Some(jc) = job_ctrl.as_ref() {
        jc.clear().await;
    }

    // 还原完成后仅沿当前操作路径自底向上尝试删除变空的祖先空壳（不递归清理其他未选中的空子目录）。
    if restored > 0 {
        let exe_bg = rclone_exe.clone();
        let cfg_bg = cfg.clone();
        let target_bg = target.clone();
        let start_rel_bg = clean_base.clone();
        let stop_rel_bg = first_info.stamp_root_rel.clone();
        tokio::spawn(async move {
            cleanup_empty_history_ancestors(exe_bg, cfg_bg, target_bg, start_rel_bg, stop_rel_bg).await;
        });
    }

    match res {
        Err(e) if e == "CANCELLED" => Err(if restored > 0 {
            format!("已取消还原（此前已还原 {restored} / {total} 项）")
        } else {
            "已取消还原操作".to_string()
        }),
        other => other,
    }
}

/// 仅沿当前操作目录自底向上清理变空的祖先目录（直到时间戳根为止），避免递归误删同批次内其他未选中的空子目录。
async fn cleanup_empty_history_ancestors(
    rclone_exe: PathBuf,
    cfg: AppConfig,
    target: CloudTarget,
    start_rel: String,
    stop_rel: String,
) {
    let mut cur = start_rel;
    loop {
        if cur.is_empty() || !cur.starts_with(&stop_rel) {
            break;
        }
        let res = crate::rcd::rcd_manager()
            .call_sync(&rclone_exe, &cfg, &target, "operations/rmdir", |roots| {
                serde_json::json!({
                    "fs": roots.history_root,
                    "remote": cur,
                })
            })
            .await;
        if res.is_err() || cur == stop_rel {
            break;
        }
        match cur.rsplit_once('/') {
            Some((parent, _)) => cur = parent.to_string(),
            None => break,
        }
    }
}

/// 手动彻底删除回收站（history/）中的文件、文件夹或整条时间戳快照（不可撤销）。
pub async fn delete_history_items(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
) -> Result<usize, String> {
    delete_history_items_with_progress(cfg, target, base_rel_path, items, None, |_| {}).await
}

/// 带实时步骤进度与中途取消支持的回收站彻底删除（优先走按需 rcd 长连接）。
pub async fn delete_history_items_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    base_rel_path: &str,
    items: &[CloudItemRef],
    job_ctrl: Option<Arc<ActiveJobControl>>,
    on_progress: F,
) -> Result<usize, String>
where
    F: Fn(SyncProgressEvent),
{
    check_crypt_ready(cfg)?;
    if items.is_empty() {
        return Err("请先选择要彻底删除的回收站项目".to_string());
    }
    let clean_base = sanitize_cloud_rel_path(base_rel_path)?;
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    let total = items.len();
    let trigger = "彻底删除回收站".to_string();

    let emit = |percent: f64, done: usize, action: String| {
        on_progress(SyncProgressEvent {
            phase: "deleting".to_string(),
            target_name: target.name.clone(),
            trigger: trigger.clone(),
            current_file: action,
            bytes: 0,
            total_bytes: 0,
            transfers: done as u64,
            total_transfers: total as u64,
            checks: 0,
            total_checks: 0,
            deleted_or_archived: done as u64,
            speed: 0.0,
            eta: None,
            percent,
            is_restore: false,
        });
    };

    let mut cancel_rx = match job_ctrl.as_ref() {
        Some(jc) => Some(jc.begin().await),
        None => None,
    };

    let mut deleted = 0usize;
    let rcd = crate::rcd::rcd_manager();
    let res: Result<usize, String> = async {
        emit(5.0, 0, "正在连接云端准备彻底删除...".to_string());

        for (idx, item) in items.iter().enumerate() {
            let clean_name = validate_single_cloud_name(&item.name)?;
            let rel_item = if clean_base.is_empty() {
                clean_name.clone()
            } else {
                format!("{clean_base}/{clean_name}")
            };
            let start_pct = 12.0 + (idx as f64 / total as f64) * 80.0;
            emit(
                start_pct,
                deleted,
                format!("正在彻底删除 ({}/{}): {}", idx + 1, total, clean_name),
            );

            let rcd_res = {
                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                let ctrl_opt = ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx));
                let endpoint = if item.is_dir {
                    "operations/purge"
                } else {
                    "operations/deletefile"
                };
                rcd.call_cancellable(&rclone_exe, cfg, target, endpoint, ctrl_opt, |roots| {
                    serde_json::json!({
                        "fs": roots.history_root,
                        "remote": rel_item,
                    })
                })
                .await
            };

            let need_cli_fallback = match rcd_res {
                Ok(_) => false,
                Err(e) if e.raw == "CANCELLED" => return Err("CANCELLED".to_string()),
                Err(e) if e.status == 0 && !e.submitted => true,
                Err(e) if e.status == 0 => {
                    return Err(format!(
                        "回收站删除请求已发出但连接中断（{}），请刷新当前目录确认是否已生效后再操作",
                        e.translated()
                    ));
                }
                Err(e) => return Err(e.translated()),
            };

            if need_cli_fallback {
                let src_remote = format!("{}/{rel_item}", spec.history_root);
                let subcmd = if item.is_dir { "purge" } else { "deletefile" };
                let mut ctrl_pair = job_ctrl.as_ref().zip(cancel_rx.as_mut());
                run_rclone_op_with_cancel(
                    &rclone_exe,
                    &spec.envs,
                    &[
                        "--config",
                        NULL_CONFIG,
                        subcmd,
                        &src_remote,
                        "--contimeout",
                        "15s",
                        "--timeout",
                        "60s",
                        "--retries",
                        "2",
                    ],
                    "彻底删除回收站项目失败",
                    ctrl_pair.as_mut().map(|(jc, rx)| (*jc, &mut **rx)),
                )
                .await?;
            }

            deleted += 1;
            let done_pct = 12.0 + (deleted as f64 / total as f64) * 80.0;
            emit(
                done_pct,
                deleted,
                format!("已彻底删除 ({deleted}/{total}): {clean_name}"),
            );
        }

        emit(100.0, deleted, format!("已完成：已彻底删除 {deleted} 项"));
        Ok(deleted)
    }
    .await;

    if let Some(jc) = job_ctrl.as_ref() {
        jc.clear().await;
    }

    if deleted > 0 {
        // 若用户删除了顶层 history/storage 或 history/sync，失效目录缓存以便下次自动重建。
        if clean_base.is_empty() {
            forget_target_ensured_dirs(&target.id);
        } else if let Ok(info) = parse_history_restore_target(&clean_base, "_probe") {
            let exe_bg = rclone_exe.clone();
            let cfg_bg = cfg.clone();
            let target_bg = target.clone();
            let start_rel_bg = clean_base.clone();
            let stop_rel_bg = info.stamp_root_rel;
            tokio::spawn(async move {
                cleanup_empty_history_ancestors(exe_bg, cfg_bg, target_bg, start_rel_bg, stop_rel_bg)
                    .await;
            });
        }
    }

    match res {
        Err(e) if e == "CANCELLED" => Err(if deleted > 0 {
            format!("已取消删除（此前已彻底删除 {deleted} / {total} 项）")
        } else {
            "已取消删除操作".to_string()
        }),
        other => other,
    }
}

pub async fn list_remote_files(
    cfg: &AppConfig,
    target: &CloudTarget,
    remote_subdir: &str,
) -> Result<Vec<RemoteFileItem>, String> {
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, remote_subdir)?;

    ensure_target_dirs(&rclone_exe, &spec, target, false).await?;

    let mut cmd = Command::new(&rclone_exe);
    cmd.args([
        "--config",
        NULL_CONFIG,
        "lsjson",
        &spec.live_remote,
        "--recursive",
        "--no-mimetype",
        "--contimeout",
        "15s",
        "--timeout",
        "30s",
        "--retries",
        "2",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);

    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }

    let out = cmd
        .output()
        .await
        .map_err(|e| format!("读取远端文件列表失败: {e}"))?;

    if !out.status.success() {
        let err_raw = String::from_utf8_lossy(&out.stderr).to_string();
        return Err(translate_error(&err_raw));
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct RawEntry {
        path: String,
        name: String,
        size: i64,
        mod_time: String,
        is_dir: bool,
    }

    let raw_items: Vec<RawEntry> = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("解析远端文件清单失败: {e}"))?;

    Ok(raw_items
        .into_iter()
        .map(|item| RemoteFileItem {
            path: item.path,
            name: item.name,
            size: item.size,
            mod_time: item.mod_time,
            is_dir: item.is_dir,
        })
        .collect())
}

/// 从任意云端区域下载勾选的文件/文件夹（未勾选则下载当前整个目录）。
pub async fn download_cloud_items_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    area: CloudArea,
    base_rel_path: &str,
    selected_items: &[CloudItemRef],
    target_dir: &str,
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let id = Local::now().format("%Y%m%d%H%M%S%3f").to_string();
    let trigger = format!("云端下载 · {}", area.label());
    let mode_label = "解密下载";

    if let Err(e) = check_crypt_ready(cfg) {
        return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
    }
    let clean_dest = target_dir.trim();
    if clean_dest.is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            0,
            "未选择本地下载目录".to_string(),
            None,
        );
    }
    if let Err(e) = std::fs::create_dir_all(clean_dest) {
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            0,
            format!("无法创建本地下载目录: {e}"),
            None,
        );
    }

    let clean_base = match sanitize_cloud_rel_path(base_rel_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, "") {
        Ok(s) => s,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    let base_remote = join_area_remote(&spec, area, &clean_base);

    // 构建单步或多步下载清单：勾选文件合并走 --files-from-raw，勾选文件夹逐个保持目录名复制。
    let mut steps: Vec<(String, String, Option<Vec<String>>)> = Vec::new();
    if selected_items.is_empty() {
        steps.push((base_remote, clean_dest.to_string(), None));
    } else {
        let mut file_names = Vec::new();
        let mut dir_names = Vec::new();
        for item in selected_items {
            let name = match validate_single_cloud_name(&item.name) {
                Ok(n) => n,
                Err(e) => {
                    return make_error_record(
                        id,
                        timestamp,
                        &target.name,
                        &trigger,
                        mode_label,
                        0,
                        e,
                        None,
                    );
                }
            };
            if item.is_dir {
                dir_names.push(name);
            } else {
                file_names.push(name);
            }
        }
        if !file_names.is_empty() {
            steps.push((base_remote.clone(), clean_dest.to_string(), Some(file_names)));
        }
        for dir in dir_names {
            let dst = Path::new(clean_dest)
                .join(&dir)
                .to_string_lossy()
                .into_owned();
            steps.push((format!("{base_remote}/{dir}"), dst, None));
        }
    }

    let mut total_transferred = 0u64;
    let mut total_checked = 0u64;
    let mut total_bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();

    for (src_remote, dst_local, files_list) in steps {
        let _tmp_guard = match files_list {
            Some(lines) => match write_temp_lines_file("dl", &lines) {
                Ok(g) => Some(g),
                Err(e) => {
                    return make_error_record(
                        id,
                        timestamp,
                        &target.name,
                        &trigger,
                        mode_label,
                        started.elapsed().as_millis() as u64,
                        e,
                        None,
                    );
                }
            },
            None => None,
        };

        let mut args = vec![
            "--config".to_string(),
            NULL_CONFIG.to_string(),
            "copy".to_string(),
            src_remote,
            dst_local,
        ];
        if let Some(ref guard) = _tmp_guard {
            args.push("--files-from-raw".to_string());
            args.push(guard.0.to_string_lossy().into_owned());
        }
        args.extend(transfer_flags_for_target(target));

        let cancel_rx = job_ctrl.begin().await;
        let rec = execute_rclone_transfer(
            &rclone_exe,
            &spec.envs,
            &args,
            &target.name,
            &trigger,
            mode_label,
            true,
            started,
            id.clone(),
            timestamp.clone(),
            job_ctrl.clone(),
            cancel_rx,
            &on_progress,
        )
        .await;

        total_transferred += rec.transferred_files;
        total_checked += rec.checked_files;
        total_bytes += rec.transferred_bytes;

        if rec.status == "cancelled" {
            return make_cancelled_record(
                id,
                timestamp,
                &target.name,
                &trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
            );
        }
        if rec.status != "success" {
            errors.push(rec.summary);
        }
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    if errors.is_empty() {
        SyncRecord {
            id,
            timestamp,
            target_name: target.name.clone(),
            trigger,
            mode: mode_label.to_string(),
            status: "success".to_string(),
            transferred_files: total_transferred,
            deleted_or_archived: 0,
            checked_files: total_checked,
            transferred_bytes: total_bytes,
            duration_ms,
            summary: if total_transferred > 0 {
                format!("已解密下载 {total_transferred} 个文件")
            } else {
                "本地已有相同文件，无需重复下载".to_string()
            },
            error_detail: None,
        }
    } else {
        let joined = errors.join("；");
        SyncRecord {
            id,
            timestamp,
            target_name: target.name.clone(),
            trigger,
            mode: mode_label.to_string(),
            status: if total_transferred > 0 {
                "warning".to_string()
            } else {
                "error".to_string()
            },
            transferred_files: total_transferred,
            deleted_or_archived: 0,
            checked_files: total_checked,
            transferred_bytes: total_bytes,
            duration_ms,
            summary: joined.clone(),
            error_detail: Some(joined),
        }
    }
}

/// 将任意本机文件或文件夹加密上传到当前目标的独立仓库（storage/）。
pub async fn upload_to_storage_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    dest_rel_path: &str,
    local_paths: &[String],
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let id = Local::now().format("%Y%m%d%H%M%S%3f").to_string();
    let trigger = "仓库上传".to_string();
    let mode_label = "加密上传";

    if let Err(e) = check_crypt_ready(cfg) {
        return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
    }
    if local_paths.is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            0,
            "未选择要上传的本地文件或文件夹".to_string(),
            None,
        );
    }

    let clean_dest_rel = match sanitize_cloud_rel_path(dest_rel_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, "") {
        Ok(s) => s,
        Err(e) => {
            return make_error_record(id, timestamp, &target.name, &trigger, mode_label, 0, e, None);
        }
    };

    // 将本机路径分为按父目录归组的普通文件，以及单独复制的文件夹。
    let mut files_by_parent: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    let mut dirs_to_upload: Vec<(PathBuf, String)> = Vec::new();
    for raw in local_paths {
        let p = PathBuf::from(raw.trim());
        let Ok(meta) = std::fs::metadata(&p) else {
            continue;
        };
        let Some(name_os) = p.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().to_string();
        if meta.is_dir() {
            dirs_to_upload.push((p, name));
        } else if meta.is_file() {
            if let Some(parent) = p.parent() {
                files_by_parent
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push(name);
            }
        }
    }

    if files_by_parent.is_empty() && dirs_to_upload.is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            0,
            "选中的本地文件或文件夹不存在".to_string(),
            None,
        );
    }

    on_progress(SyncProgressEvent {
        phase: "preparing".to_string(),
        target_name: target.name.clone(),
        trigger: trigger.clone(),
        current_file: format!("正在准备上传到 [{}] 独立仓库...", target.name),
        bytes: 0,
        total_bytes: 0,
        transfers: 0,
        total_transfers: 0,
        checks: 0,
        total_checks: 0,
        deleted_or_archived: 0,
        speed: 0.0,
        eta: None,
        percent: 0.0,
        is_restore: false,
    });

    let mut init_cancel = job_ctrl.begin().await;
    if let Err(err) = ensure_base_remote_dirs(
        &rclone_exe,
        &spec,
        target,
        Some((&job_ctrl, &mut init_cancel)),
    )
    .await
    {
        job_ctrl.clear().await;
        if err == "CANCELLED" {
            return make_cancelled_record(
                id,
                timestamp,
                &target.name,
                &trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
            );
        }
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            started.elapsed().as_millis() as u64,
            format!("初始化仓库目录失败：{err}"),
            Some(err),
        );
    }
    if let Err(err) = ensure_remote_subpath_cached(
        cfg,
        target,
        &rclone_exe,
        &spec.envs,
        &spec.storage_root,
        &clean_dest_rel,
        Some((&job_ctrl, &mut init_cancel)),
    )
    .await
    {
        job_ctrl.clear().await;
        if err == "CANCELLED" {
            return make_cancelled_record(
                id,
                timestamp,
                &target.name,
                &trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
            );
        }
        return make_error_record(
            id,
            timestamp,
            &target.name,
            &trigger,
            mode_label,
            started.elapsed().as_millis() as u64,
            format!("创建仓库子目录失败：{err}"),
            Some(err),
        );
    }
    if target.history_enabled {
        let _ = ensure_remote_subpath_cached(
            cfg,
            target,
            &rclone_exe,
            &spec.envs,
            &spec.history_root,
            "storage",
            Some((&job_ctrl, &mut init_cancel)),
        )
        .await;
    }
    job_ctrl.clear().await;

    let dest_remote = join_area_remote(&spec, CloudArea::Storage, &clean_dest_rel);
    let stamp = Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let hist_base = if clean_dest_rel.is_empty() {
        format!("{}/{stamp}", spec.history_storage_root)
    } else {
        format!("{}/{stamp}/{clean_dest_rel}", spec.history_storage_root)
    };

    let mut total_transferred = 0u64;
    let mut total_archived = 0u64;
    let mut total_checked = 0u64;
    let mut total_bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();

    for (parent_dir, names) in files_by_parent {
        let tmp_guard = match write_temp_lines_file("up", &names) {
            Ok(g) => g,
            Err(e) => {
                return make_error_record(
                    id,
                    timestamp,
                    &target.name,
                    &trigger,
                    mode_label,
                    started.elapsed().as_millis() as u64,
                    e,
                    None,
                );
            }
        };
        let mut args = vec![
            "--config".to_string(),
            NULL_CONFIG.to_string(),
            "copy".to_string(),
            parent_dir.to_string_lossy().into_owned(),
            dest_remote.clone(),
            "--files-from-raw".to_string(),
            tmp_guard.0.to_string_lossy().into_owned(),
        ];
        if target.history_enabled {
            args.push("--backup-dir".to_string());
            args.push(hist_base.clone());
        }
        args.extend(transfer_flags_for_target(target));

        let cancel_rx = job_ctrl.begin().await;
        let rec = execute_rclone_transfer(
            &rclone_exe,
            &spec.envs,
            &args,
            &target.name,
            &trigger,
            mode_label,
            false,
            started,
            id.clone(),
            timestamp.clone(),
            job_ctrl.clone(),
            cancel_rx,
            &on_progress,
        )
        .await;

        total_transferred += rec.transferred_files;
        total_archived += rec.deleted_or_archived;
        total_checked += rec.checked_files;
        total_bytes += rec.transferred_bytes;
        if rec.status == "cancelled" {
            return make_cancelled_record(
                id,
                timestamp,
                &target.name,
                &trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
            );
        }
        if rec.status != "success" {
            errors.push(rec.summary);
        }
    }

    for (dir_path, dir_name) in dirs_to_upload {
        let dir_remote = format!("{dest_remote}/{dir_name}");
        let mut args = vec![
            "--config".to_string(),
            NULL_CONFIG.to_string(),
            "copy".to_string(),
            dir_path.to_string_lossy().into_owned(),
            dir_remote,
        ];
        if target.history_enabled {
            args.push("--backup-dir".to_string());
            args.push(format!("{hist_base}/{dir_name}"));
        }
        args.extend(transfer_flags_for_target(target));

        let cancel_rx = job_ctrl.begin().await;
        let rec = execute_rclone_transfer(
            &rclone_exe,
            &spec.envs,
            &args,
            &target.name,
            &trigger,
            mode_label,
            false,
            started,
            id.clone(),
            timestamp.clone(),
            job_ctrl.clone(),
            cancel_rx,
            &on_progress,
        )
        .await;

        total_transferred += rec.transferred_files;
        total_archived += rec.deleted_or_archived;
        total_checked += rec.checked_files;
        total_bytes += rec.transferred_bytes;
        if rec.status == "cancelled" {
            return make_cancelled_record(
                id,
                timestamp,
                &target.name,
                &trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
            );
        }
        if rec.status != "success" {
            errors.push(rec.summary);
        }
    }

    if errors.is_empty() && target.history_enabled && total_archived > 0 {
        let retention_days = target.clamped_retention_days();
        let max_versions = target.clamped_max_versions();
        if retention_days > 0 || max_versions > 0 {
            let _ = prune_history_remote(
                &rclone_exe,
                &spec.envs,
                &spec.history_storage_root,
                retention_days,
                max_versions,
                Local::now().naive_local(),
            )
            .await;
        }
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    if errors.is_empty() {
        SyncRecord {
            id,
            timestamp,
            target_name: target.name.clone(),
            trigger,
            mode: mode_label.to_string(),
            status: "success".to_string(),
            transferred_files: total_transferred,
            deleted_or_archived: total_archived,
            checked_files: total_checked,
            transferred_bytes: total_bytes,
            duration_ms,
            summary: if total_transferred > 0 {
                format!("已上传 {total_transferred} 个文件到独立仓库")
            } else {
                "云端仓库已存在相同文件，无需重复上传".to_string()
            },
            error_detail: None,
        }
    } else {
        let joined = errors.join("；");
        SyncRecord {
            id,
            timestamp,
            target_name: target.name.clone(),
            trigger,
            mode: mode_label.to_string(),
            status: if total_transferred > 0 {
                "warning".to_string()
            } else {
                "error".to_string()
            },
            transferred_files: total_transferred,
            deleted_or_archived: total_archived,
            checked_files: total_checked,
            transferred_bytes: total_bytes,
            duration_ms,
            summary: joined.clone(),
            error_detail: Some(joined),
        }
    }
}

pub async fn restore_from_remote_with_progress<F>(
    cfg: &AppConfig,
    target: &CloudTarget,
    remote_subdir: &str,
    target_dir: &str,
    job_ctrl: Arc<ActiveJobControl>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    download_cloud_items_with_progress(
        cfg,
        target,
        CloudArea::Sync,
        remote_subdir,
        &[],
        target_dir,
        job_ctrl,
        on_progress,
    )
    .await
}

pub fn transfer_flags_for_target(target: &CloudTarget) -> Vec<String> {
    let transfers = target.clamped_transfers().to_string();
    let checkers = target.clamped_checkers().to_string();
    [
        "--create-empty-src-dirs",
        "--use-json-log",
        "--stats",
        "350ms",
        "--stats-log-level",
        "NOTICE",
        "-v",
        "--transfers",
        &transfers,
        "--checkers",
        &checkers,
        // 保留 rclone 默认 10 次底层重试与 3 秒外层退避，让自带 pacer 在遇到 429/503 限流时
        // 平稳跨过 1 秒以上服务端窗口，避免提前报错触发整目录盲目重传与连环撞墙。
        "--retries",
        "2",
        "--retries-sleep",
        "3s",
        "--low-level-retries",
        "10",
        "--contimeout",
        "15s",
        "--timeout",
        "60s",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn make_cancelled_record(
    id: String,
    timestamp: String,
    target_name: &str,
    trigger: &str,
    mode_label: &str,
    duration_ms: u64,
) -> SyncRecord {
    SyncRecord {
        id,
        timestamp,
        target_name: target_name.to_string(),
        trigger: trigger.to_string(),
        mode: mode_label.to_string(),
        status: "cancelled".to_string(),
        transferred_files: 0,
        deleted_or_archived: 0,
        checked_files: 0,
        transferred_bytes: 0,
        duration_ms,
        summary: "同步已被手动取消".to_string(),
        error_detail: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_rclone_transfer<F>(
    rclone_exe: &Path,
    envs: &[(String, String)],
    args: &[String],
    target_name: &str,
    trigger: &str,
    mode_label: &str,
    is_restore: bool,
    started: Instant,
    id: String,
    timestamp: String,
    job_ctrl: Arc<ActiveJobControl>,
    mut cancel_rx: watch::Receiver<bool>,
    on_progress: F,
) -> SyncRecord
where
    F: Fn(SyncProgressEvent),
{
    if *cancel_rx.borrow() {
        job_ctrl.clear().await;
        return make_cancelled_record(
            id,
            timestamp,
            target_name,
            trigger,
            mode_label,
            started.elapsed().as_millis() as u64,
        );
    }

    let mut cmd = Command::new(rclone_exe);
    cmd.args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_tokio_cmd(&mut cmd);

    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            job_ctrl.clear().await;
            return make_error_record(
                id,
                timestamp,
                target_name,
                trigger,
                mode_label,
                started.elapsed().as_millis() as u64,
                format!("启动 rclone 内核失败: {e}"),
                None,
            );
        }
    };

    job_ctrl.set_pid(child.id()).await;

    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill().await;
        job_ctrl.clear().await;
        return make_error_record(
            id,
            timestamp,
            target_name,
            trigger,
            mode_label,
            started.elapsed().as_millis() as u64,
            "无法读取内核状态输出流".to_string(),
            None,
        );
    };

    let mut reader = BufReader::new(stderr).lines();

    let mut bytes: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut transfers: u64 = 0;
    let mut total_transfers: u64 = 0;
    let mut checks: u64 = 0;
    let mut total_checks: u64 = 0;
    let mut deleted_or_archived: u64 = 0;
    let mut error_count: u64 = 0;
    let mut current_file = String::from("正在对比文件差异...");
    let mut error_lines: Vec<String> = Vec::new();
    let mut was_cancelled = false;

    loop {
        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    was_cancelled = true;
                    if let Some(pid) = child.id() {
                        kill_process_tree(pid);
                    }
                    let _ = child.kill().await;
                    break;
                }
            }
            line_res = reader.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                            let level = val.get("level").and_then(|v| v.as_str()).unwrap_or("");
                            let msg = val.get("msg").and_then(|v| v.as_str()).unwrap_or("");
                            let object = val.get("object").and_then(|v| v.as_str()).unwrap_or("");

                            if !object.is_empty() {
                                if msg.contains("Copied") {
                                    current_file = if is_restore {
                                        format!("已解密下载: {object}")
                                    } else {
                                        format!("已同步传输: {object}")
                                    };
                                } else if msg.contains("Moved (server side)") {
                                    current_file = format!("已归档旧版本: {object}");
                                } else if msg.contains("Deleted") {
                                    current_file = format!("已清理多余文件: {object}");
                                } else if level == "info" && !msg.contains("Unchanged") {
                                    current_file = object.to_string();
                                }
                            }

                            if level == "error"
                                || level == "critical"
                                || (level == "notice" && msg.starts_with("Failed to "))
                            {
                                let formatted = if object.is_empty() {
                                    msg.to_string()
                                } else {
                                    format!("{object}: {msg}")
                                };
                                if error_lines.len() < 12 && !formatted.is_empty() {
                                    error_lines.push(formatted);
                                }
                            }

                            if let Some(stats) = val.get("stats") {
                                bytes = stats.get("bytes").and_then(|v| v.as_u64()).unwrap_or(bytes);
                                total_bytes = stats.get("totalBytes").and_then(|v| v.as_u64()).unwrap_or(total_bytes);
                                transfers = stats.get("transfers").and_then(|v| v.as_u64()).unwrap_or(transfers);
                                total_transfers = stats.get("totalTransfers").and_then(|v| v.as_u64()).unwrap_or(total_transfers);
                                checks = stats.get("checks").and_then(|v| v.as_u64()).unwrap_or(checks);
                                total_checks = stats.get("totalChecks").and_then(|v| v.as_u64()).unwrap_or(total_checks);
                                let deletes = stats.get("deletes").and_then(|v| v.as_u64()).unwrap_or(0);
                                let moves = stats.get("serverSideMoves").and_then(|v| v.as_u64()).unwrap_or(0);
                                deleted_or_archived = moves.max(deletes);
                                error_count = stats.get("errors").and_then(|v| v.as_u64()).unwrap_or(error_count);
                                let speed = stats.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let eta = stats.get("eta").and_then(|v| v.as_f64());

                                let percent = if total_bytes > 0 {
                                    ((bytes as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0)
                                } else if total_transfers > 0 {
                                    ((transfers as f64 / total_transfers as f64) * 100.0).clamp(0.0, 100.0)
                                } else {
                                    0.0
                                };

                                on_progress(SyncProgressEvent {
                                    phase: "transferring".to_string(),
                                    target_name: target_name.to_string(),
                                    trigger: trigger.to_string(),
                                    current_file: current_file.clone(),
                                    bytes,
                                    total_bytes,
                                    transfers,
                                    total_transfers,
                                    checks,
                                    total_checks,
                                    deleted_or_archived,
                                    speed,
                                    eta,
                                    percent,
                                    is_restore,
                                });
                            }
                        } else if !line.trim().is_empty() && error_lines.len() < 12 {
                            error_lines.push(line);
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
        }
    }

    let status_res = child.wait().await;
    job_ctrl.clear().await;
    let duration_ms = started.elapsed().as_millis() as u64;

    if was_cancelled {
        return SyncRecord {
            id,
            timestamp,
            target_name: target_name.to_string(),
            trigger: trigger.to_string(),
            mode: mode_label.to_string(),
            status: "cancelled".to_string(),
            transferred_files: transfers,
            deleted_or_archived,
            checked_files: checks,
            transferred_bytes: bytes,
            duration_ms,
            summary: "同步已被手动取消".to_string(),
            error_detail: None,
        };
    }

    let exit_ok = status_res.map(|s| s.success()).unwrap_or(false) && error_count == 0;
    let raw_err = if error_lines.is_empty() {
        None
    } else {
        Some(error_lines.join("\n"))
    };

    if exit_ok {
        let summary = if transfers == 0 && deleted_or_archived == 0 {
            format!("所有文件已是最新状态（共校验 {checks} 项，无需传输）")
        } else if is_restore {
            format!("还原完成：下载 {transfers} 个文件")
        } else if deleted_or_archived > 0 {
            format!("同步完成：传输 {transfers} 个，归档/移除 {deleted_or_archived} 个，校验 {checks} 项")
        } else {
            format!("同步完成：传输 {transfers} 个文件，校验 {checks} 项")
        };

        SyncRecord {
            id,
            timestamp,
            target_name: target_name.to_string(),
            trigger: trigger.to_string(),
            mode: mode_label.to_string(),
            status: "success".to_string(),
            transferred_files: transfers,
            deleted_or_archived,
            checked_files: checks,
            transferred_bytes: bytes,
            duration_ms,
            summary,
            error_detail: None,
        }
    } else {
        let friendly = raw_err
            .as_deref()
            .map(translate_error)
            .unwrap_or_else(|| "同步过程发生未知错误".to_string());
        let status = if transfers > 0 { "warning" } else { "error" };
        SyncRecord {
            id,
            timestamp,
            target_name: target_name.to_string(),
            trigger: trigger.to_string(),
            mode: mode_label.to_string(),
            status: status.to_string(),
            transferred_files: transfers,
            deleted_or_archived,
            checked_files: checks,
            transferred_bytes: bytes,
            duration_ms,
            summary: if transfers > 0 {
                format!("部分文件完成（传输 {transfers} 个），但存在异常：{friendly}")
            } else {
                friendly
            },
            error_detail: raw_err,
        }
    }
}

pub fn translate_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("401") || lower.contains("unauthorized") || lower.contains("authentication failed") {
        "账号、密码或访问密钥未授权（401），请核对配置凭据".to_string()
    } else if lower.contains("403") || lower.contains("forbidden") || lower.contains("accessdenied") {
        "服务器拒绝访问（403），请确认目录权限、Bucket 名称或账户状态".to_string()
    } else if lower.contains("507") || lower.contains("insufficient storage") || lower.contains("quota") {
        "云端存储空间或本月流量配额已达上限".to_string()
    } else if lower.contains("429") || lower.contains("too many requests") || lower.contains("503") {
        "云端请求频率受限或服务暂时繁忙（429/503），请稍后再试".to_string()
    } else if lower.contains("404") || lower.contains("not found") || lower.contains("nosuchbucket") {
        "远端路径或存储桶不存在（404），请检查服务器地址与远端目录名称".to_string()
    } else if lower.contains("timeout") || lower.contains("deadline exceeded") {
        "连接远端服务器超时，请检查网络连接或服务器地址".to_string()
    } else if lower.contains("no such host") || lower.contains("dial tcp") || lower.contains("connection refused") {
        "无法连接目标服务器，请核对服务器地址、端口与网络是否通畅".to_string()
    } else if lower.contains("the process cannot access the file") || lower.contains("being used by another process") {
        "有文件正被其他程序独占锁定（例如未关闭的文档），请保存关闭相关软件后重试".to_string()
    } else {
        raw.lines().last().unwrap_or("操作失败").trim().to_string()
    }
}
