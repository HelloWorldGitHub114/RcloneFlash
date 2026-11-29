use crate::config::{AppConfig, CloudTarget, SyncFolder, SyncMode, SyncRecord};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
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

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn reveal_secret(rclone_exe: &Path, obscured: &str) -> String {
    if obscured.is_empty() {
        return String::new();
    }
    let mut cmd = std::process::Command::new(rclone_exe);
    cmd.args(["--config", NULL_CONFIG, "reveal", obscured])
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
            sync_mode: SyncMode::default(),
            options: clean_opts,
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
    pub files_root: String,
    pub history_root: String,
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
    let (files_root, history_root) = if cfg.crypt_enabled {
        ("vault:files".to_string(), "vault:history".to_string())
    } else {
        let base = base_remote.trim_end_matches('/');
        (format!("{base}/files"), format!("{base}/history"))
    };
    let with_subdir = |root: &str| {
        if remote_subdir.is_empty() { root.to_string() } else { format!("{root}/{remote_subdir}") }
    };
    Ok(TargetEnvSpec {
        envs,
        live_remote: with_subdir(&files_root),
        history_remote: with_subdir(&history_root),
        files_root,
        history_root,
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

async fn ensure_target_dirs_impl(
    rclone_exe: &Path,
    spec: &TargetEnvSpec,
    target: &CloudTarget,
    need_history: bool,
    mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
) -> Result<(), String> {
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
    } else {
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

    // WebDAV 要求先建父目录，再建子目录。
    for (root, child) in [(&spec.files_root, &spec.live_remote), (&spec.history_root, &spec.history_remote)]
        .into_iter().take(if need_history { 2 } else { 1 })
    {
        run_mkdir(rclone_exe, &spec.envs, root, ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx))).await?;
        if root != child {
            run_mkdir(rclone_exe, &spec.envs, child, ctrl.as_mut().map(|(jc, rx)| (*jc, &mut **rx))).await?;
        }
    }
    Ok(())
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
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mode_label = target.sync_mode.label().to_string();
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

    if !Path::new(folder.local_dir.trim()).is_dir() {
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
        current_file: format!("正在连接 [{}] 并校验远端目录...", target.name),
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

    if let Err(err) = ensure_target_dirs_impl(
        &rclone_exe,
        &spec,
        target,
        target.sync_mode == SyncMode::SyncArchive,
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
            format!("初始化远端目录失败：{err}"),
            Some(err),
        );
    }

    let command = if target.sync_mode == SyncMode::Copy { "copy" } else { "sync" };
    let mut args = vec!["--config".to_string(), NULL_CONFIG.to_string(), command.to_string(),
        folder.local_dir.trim().to_string(), spec.live_remote.clone()];
    if target.sync_mode == SyncMode::SyncArchive {
        let stamp = Local::now().format("%Y-%m-%d_%H%M%S");
        args.push("--backup-dir".to_string());
        args.push(format!("{}/{stamp}", spec.history_remote));
    }

    args.extend(common_transfer_flags());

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

    let retention_days = cfg.clamped_retention_days();
    if record.status == "success"
        && target.sync_mode == SyncMode::SyncArchive
        && retention_days > 0
    {
        let _ = cleanup_expired_archive(
            &rclone_exe,
            &spec.envs,
            &spec.history_remote,
            &format!("{retention_days}d"),
        )
        .await;
    }

    record
}

pub async fn cleanup_expired_archive(
    rclone_exe: &Path,
    envs: &[(String, String)],
    history_remote: &str,
    min_age_spec: &str,
) -> Result<(), String> {
    let mut del_cmd = Command::new(rclone_exe);
    del_cmd
        .args([
            "--config",
            NULL_CONFIG,
            "delete",
            history_remote,
            "--min-age",
            min_age_spec,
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
        .map_err(|e| format!("清理过期归档失败: {e}"))?;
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
    Ok(())
}

pub async fn cleanup_target_history_with_age(
    cfg: &AppConfig,
    target: &CloudTarget,
    min_age_spec: &str,
) -> Result<(), String> {
    let rclone_exe = find_rclone_exe_with_override(&cfg.rclone_path)?;
    let spec = build_target_envs(&rclone_exe, cfg, target, "")?;
    cleanup_expired_archive(&rclone_exe, &spec.envs, &spec.history_remote, min_age_spec).await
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

    if !Path::new(folder.local_dir.trim()).is_dir() {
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

    let pair_key = format!(
        "{}|{}|{}|{}|{}",
        folder.local_dir.trim(),
        target.protocol.trim(),
        target.sanitized_remote_dir(),
        cfg.crypt_enabled,
        subdir
    );
    let pair_key_path = bisync_workdir.join(".pair_key");
    let prev_key = std::fs::read_to_string(&pair_key_path).unwrap_or_default();
    if !prev_key.is_empty() && prev_key != pair_key {
        if let Ok(entries) = std::fs::read_dir(&bisync_workdir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    if ext == "lst" || ext == "lck" {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }
    let _ = std::fs::write(&pair_key_path, pair_key.as_bytes());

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

    if !has_prior_listing {
        args.push("--resync".to_string());
        args.push("--resync-mode".to_string());
        args.push("newer".to_string());
    }

    args.extend(common_transfer_flags());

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

    let retention_days = cfg.clamped_retention_days();
    if record.status == "success" && retention_days > 0 {
        let _ = cleanup_expired_archive(
            &rclone_exe,
            &spec.envs,
            &spec.history_remote,
            &format!("{retention_days}d"),
        )
        .await;
    }

    record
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
    let started = Instant::now();
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let id = Local::now().format("%Y%m%d%H%M%S%3f").to_string();

    if target_dir.trim().is_empty() {
        return make_error_record(
            id,
            timestamp,
            &target.name,
            "云端解密还原",
            "解密下载",
            0,
            "未选择还原目标目录".to_string(),
            None,
        );
    }

    let rclone_exe = match find_rclone_exe_with_override(&cfg.rclone_path) {
        Ok(p) => p,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target.name,
                "云端解密还原",
                "解密下载",
                0,
                e,
                None,
            );
        }
    };

    let spec = match build_target_envs(&rclone_exe, cfg, target, remote_subdir) {
        Ok(s) => s,
        Err(e) => {
            return make_error_record(
                id,
                timestamp,
                &target.name,
                "云端解密还原",
                "解密下载",
                0,
                e,
                None,
            );
        }
    };

    let mut args = vec![
        "--config".to_string(),
        NULL_CONFIG.to_string(),
        "copy".to_string(),
        spec.live_remote,
        target_dir.trim().to_string(),
    ];
    args.extend(common_transfer_flags());

    let cancel_rx = job_ctrl.begin().await;

    execute_rclone_transfer(
        &rclone_exe,
        &spec.envs,
        &args,
        &target.name,
        "云端解密还原",
        "解密下载",
        true,
        started,
        id,
        timestamp,
        job_ctrl,
        cancel_rx,
        on_progress,
    )
    .await
}

fn common_transfer_flags() -> Vec<String> {
    [
        "--create-empty-src-dirs",
        "--use-json-log",
        "--stats",
        "350ms",
        "--stats-log-level",
        "NOTICE",
        "-v",
        "--transfers",
        "2",
        "--checkers",
        "4",
        "--retries",
        "3",
        "--low-level-retries",
        "5",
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
