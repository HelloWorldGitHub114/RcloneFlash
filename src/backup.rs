use crate::config::{
    normalize_config, write_file_atomic, AppConfig, CloudTarget, FolderFilterMode,
    FolderSyncDirection, SyncFolder,
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroizing;

pub const PACKAGE_FORMAT: &str = "rcloneflash-config";
pub const PACKAGE_VERSION: u16 = 1;
pub const KDF_NAME: &str = "argon2id";
pub const KDF_ID: u8 = 1;
pub const CIPHER_NAME: &str = "chacha20-poly1305";
pub const CIPHER_ID: u8 = 1;

// RFC 9106 低内存档（64 MiB、3 轮），单线程避免低配机瞬间占满多核与高内存。
pub const ARGON2_M_COST_KIB: u32 = 65_536;
pub const ARGON2_T_COST: u32 = 3;
pub const ARGON2_P_COST: u32 = 1;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 12;
pub const KEY_LEN: usize = 32;

pub const MAX_PACKAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PLAINTEXT_BYTES: usize = 1024 * 1024;
pub const MIN_EXPORT_PASSPHRASE_CHARS: usize = 6;
pub const MAX_PASSPHRASE_BYTES: usize = 1024;

/// 同一时刻只执行一个 Argon2id 派生，防止连续点击触发多个 64 MiB 内存峰值。
fn kdf_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptedEnvelope {
    format: String,
    version: u16,
    kdf: String,
    cipher: String,
    salt_b64: String,
    nonce_b64: String,
    ciphertext_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "ids", rename_all = "snake_case")]
pub enum TargetScope {
    All,
    Selected(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportedCrypt {
    pub enabled: bool,
    pub password: String,
    pub salt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportedFolder {
    pub id: String,
    pub name: String,
    pub local_dir: String,
    pub remote_subdir: String,
    pub enabled: bool,
    pub target_scope: TargetScope,
    #[serde(default)]
    pub filter_mode: FolderFilterMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_rules: Vec<String>,
    #[serde(default)]
    pub sync_direction: FolderSyncDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bisync_target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_source_target_id: Option<String>,
    #[serde(default)]
    pub pull_delete_local: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_subdirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportedPreferences {
    pub auto_sync_on_launch: bool,
    pub watch_enabled: bool,
    pub debounce_seconds: u64,
    pub sync_interval_minutes: u64,
    pub max_history_records: usize,
    pub minimize_to_tray: bool,
    pub webview_low_memory: bool,
    pub theme: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportedBisync {
    pub enabled: bool,
    pub target_id: Option<String>,
    pub auto: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupPayload {
    pub exported_at: String,
    pub app_version: String,
    pub source_crypt_enabled: bool,
    pub include_local_paths: bool,
    pub crypt: Option<ExportedCrypt>,
    pub targets: Option<Vec<CloudTarget>>,
    pub folders: Option<Vec<ExportedFolder>>,
    pub preferences: Option<ExportedPreferences>,
    pub bisync: Option<ExportedBisync>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportRequest {
    pub path: String,
    pub passphrase: String,
    pub include_crypt: bool,
    pub target_ids: Vec<String>,
    pub folder_ids: Vec<String>,
    pub include_preferences: bool,
    pub include_bisync: bool,
    pub include_local_paths: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportSummary {
    pub path: String,
    pub bytes_written: usize,
    pub target_count: usize,
    pub folder_count: usize,
    pub included_crypt: bool,
    pub included_preferences: bool,
    pub included_bisync: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirProbeStatus {
    Unset,
    NeedsConfirm,
    Invalid,
    NotFound,
    NotDirectory,
    Unreadable,
    Empty,
    NonEmpty,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirProbeResult {
    pub status: DirProbeStatus,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewCrypt {
    pub enabled: bool,
    pub has_password: bool,
    pub has_salt: bool,
    pub differs_from_current: bool,
    pub current_has_targets: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewTarget {
    pub id: String,
    pub name: String,
    pub protocol: String,
    pub destination: String,
    pub remote_dir: String,
    pub sync_deletions: bool,
    pub history_enabled: bool,
    pub history_retention_days: u64,
    pub history_max_versions: u32,
    pub behavior_label: String,
    pub enabled: bool,
    pub is_local: bool,
    pub local_probe: Option<DirProbeResult>,
    pub host_option_warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewFolder {
    pub id: String,
    pub name: String,
    pub local_dir: String,
    pub remote_subdir: String,
    pub enabled: bool,
    pub target_scope_kind: String,
    pub target_ids: Vec<String>,
    pub target_names: Vec<String>,
    pub missing_target_ids: Vec<String>,
    pub dir_probe: DirProbeResult,
    pub subdir_conflict_with: Option<String>,
    pub filter_mode: FolderFilterMode,
    pub filter_rules: Vec<String>,
    pub sync_direction: FolderSyncDirection,
    pub bisync_target_id: Option<String>,
    pub pull_source_target_id: Option<String>,
    pub pull_delete_local: bool,
    pub include_subdirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewBisync {
    pub enabled: bool,
    pub target_id: Option<String>,
    pub target_name: Option<String>,
    pub auto: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CurrentConfigSummary {
    pub target_count: usize,
    pub folder_count: usize,
    pub crypt_enabled: bool,
    pub has_all_scope_folders: bool,
    pub existing_subdirs: Vec<String>,
    pub existing_local_dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportPreview {
    pub session_id: String,
    pub exported_at: String,
    pub app_version: String,
    pub source_crypt_enabled: bool,
    pub include_local_paths: bool,
    pub crypt: Option<PreviewCrypt>,
    pub targets: Vec<PreviewTarget>,
    pub folders: Vec<PreviewFolder>,
    pub preferences: Option<ExportedPreferences>,
    pub bisync: Option<PreviewBisync>,
    pub current: CurrentConfigSummary,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    Merge,
    Overwrite,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportTargetChoice {
    pub id: String,
    pub remote_dir_override: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportFolderChoice {
    pub id: String,
    pub local_dir: String,
    pub remote_subdir: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApplyImportRequest {
    pub session_id: String,
    pub mode: ImportMode,
    pub import_crypt: bool,
    pub targets: Vec<ImportTargetChoice>,
    pub folders: Vec<ImportFolderChoice>,
    pub import_preferences: bool,
    pub import_bisync: bool,
    pub pause_empty_folders: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportApplySummary {
    pub imported_targets: usize,
    pub imported_folders: usize,
    pub paused_empty_folders: usize,
    pub imported_crypt: bool,
    pub imported_preferences: bool,
    pub bisync_preselected: bool,
}

pub struct BuiltImportConfig {
    pub config: AppConfig,
    pub summary: ImportApplySummary,
}

fn build_aad(version: u16, salt: &[u8; SALT_LEN], nonce: &[u8; NONCE_LEN]) -> [u8; 38] {
    let mut aad = [0u8; 38];
    aad[0..6].copy_from_slice(b"rfcfg\0");
    aad[6..8].copy_from_slice(&version.to_be_bytes());
    aad[8] = KDF_ID;
    aad[9] = CIPHER_ID;
    aad[10..26].copy_from_slice(salt);
    aad[26..38].copy_from_slice(nonce);
    aad
}

fn validate_export_passphrase(passphrase: &str) -> Result<(), String> {
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(format!("传输口令过长，最多支持 {MAX_PASSPHRASE_BYTES} 字节"));
    }
    if passphrase.chars().count() < MIN_EXPORT_PASSPHRASE_CHARS {
        return Err(format!(
            "传输口令至少需要 {MIN_EXPORT_PASSPHRASE_CHARS} 个字符（建议使用 12 位以上或随机生成）"
        ));
    }
    if passphrase.trim().is_empty() {
        return Err("传输口令不能全是空白字符".to_string());
    }
    if passphrase.chars().any(|c| c.is_control()) {
        return Err("传输口令不能包含控制字符或换行符".to_string());
    }
    Ok(())
}

fn validate_import_passphrase(passphrase: &str) -> Result<(), String> {
    if passphrase.is_empty() {
        return Err("请输入配置包的传输口令".to_string());
    }
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err("口令错误或配置包已损坏".to_string());
    }
    Ok(())
}

fn derive_key(passphrase: &[u8], salt: &[u8; SALT_LEN]) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    let _guard = kdf_mutex()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let params = Params::new(ARGON2_M_COST_KIB, ARGON2_T_COST, ARGON2_P_COST, Some(KEY_LEN))
        .map_err(|e| format!("初始化密钥派生参数失败: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(passphrase, salt, key.as_mut())
        .map_err(|e| format!("密钥派生失败（可能是内存不足）: {e}"))?;
    Ok(key)
}

/// 生成新的随机传输口令（使用操作系统加密随机源，失败直接报错不回退）。
pub fn generate_transfer_passphrase(len: usize) -> Result<String, String> {
    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_";
    let len = len.clamp(12, 64);
    let mut out = String::with_capacity(len);
    let mut buf = Zeroizing::new(vec![0u8; len * 2]);
    // 使用拒绝采样避免取模偏差。
    let bound = (256usize / CHARSET.len()) * CHARSET.len();
    while out.len() < len {
        getrandom::fill(buf.as_mut()).map_err(|e| format!("系统随机源不可用: {e}"))?;
        for &b in buf.iter() {
            if (b as usize) < bound {
                out.push(CHARSET[(b as usize) % CHARSET.len()] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

pub fn generate_session_id() -> Result<String, String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| format!("生成会话编号失败: {e}"))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// 从当前配置按勾选范围构建导出载荷，自动剥离 rclone_path 与 last_sync_epoch_secs。
pub fn build_backup_payload(cfg: &AppConfig, req: &ExportRequest) -> Result<BackupPayload, String> {
    if !req.include_crypt
        && req.target_ids.is_empty()
        && req.folder_ids.is_empty()
        && !req.include_preferences
        && !req.include_bisync
    {
        return Err("请至少勾选一项要导出的配置内容".to_string());
    }

    let wanted_targets: BTreeSet<&str> = req.target_ids.iter().map(String::as_str).collect();
    let targets = if wanted_targets.is_empty() {
        None
    } else {
        let list: Vec<CloudTarget> = cfg
            .targets
            .iter()
            .filter(|t| wanted_targets.contains(t.id.as_str()))
            .cloned()
            .map(|mut t| {
                if !req.include_local_paths && t.protocol.trim() == "local" {
                    t.remote_dir.clear();
                }
                t
            })
            .collect();
        if list.is_empty() {
            None
        } else {
            Some(list)
        }
    };

    let wanted_folders: BTreeSet<&str> = req.folder_ids.iter().map(String::as_str).collect();
    let folders = if wanted_folders.is_empty() {
        None
    } else {
        let list: Vec<ExportedFolder> = cfg
            .folders
            .iter()
            .filter(|f| wanted_folders.contains(f.id.as_str()))
            .map(|f| ExportedFolder {
                id: f.id.clone(),
                name: f.name.clone(),
                local_dir: if req.include_local_paths {
                    f.local_dir.clone()
                } else {
                    String::new()
                },
                remote_subdir: f.sanitized_remote_subdir(),
                enabled: f.enabled,
                target_scope: if f.sync_direction == FolderSyncDirection::Bisync {
                    TargetScope::Selected(f.target_ids.clone())
                } else if f.target_ids.is_empty() {
                    TargetScope::All
                } else {
                    TargetScope::Selected(f.target_ids.clone())
                },
                filter_mode: f.effective_filter().0,
                filter_rules: f.effective_filter().1,
                sync_direction: f.sync_direction,
                bisync_target_id: f.bisync_target_id.clone(),
                pull_source_target_id: f.pull_source_target_id.clone(),
                pull_delete_local: f.pull_delete_local,
                include_subdirs: Vec::new(),
            })
            .collect();
        if list.is_empty() {
            None
        } else {
            Some(list)
        }
    };

    let crypt = req.include_crypt.then(|| ExportedCrypt {
        enabled: cfg.crypt_enabled,
        password: cfg.crypt_password.clone(),
        salt: cfg.crypt_salt.clone(),
    });

    let preferences = req.include_preferences.then(|| ExportedPreferences {
        auto_sync_on_launch: cfg.auto_sync_on_launch,
        watch_enabled: cfg.watch_enabled,
        debounce_seconds: cfg.clamped_debounce_seconds(),
        sync_interval_minutes: cfg.clamped_sync_interval_minutes(),
        max_history_records: cfg.clamped_max_history(),
        minimize_to_tray: cfg.minimize_to_tray,
        webview_low_memory: cfg.webview_low_memory,
        theme: cfg.theme.clone(),
    });

    let bisync = if req.include_bisync {
        let included_target_ids: BTreeSet<&str> = targets
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        let mapped_tid = cfg
            .bisync_target_id
            .as_ref()
            .filter(|id| included_target_ids.contains(id.as_str()))
            .cloned();
        mapped_tid.map(|tid| ExportedBisync {
            enabled: cfg.bisync_enabled,
            target_id: Some(tid),
            auto: cfg.bisync_auto,
        })
    } else {
        None
    };

    if crypt.is_none()
        && targets.is_none()
        && folders.is_none()
        && preferences.is_none()
        && bisync.is_none()
    {
        return Err("选中的条目在当前配置中均不存在，请重新勾选".to_string());
    }

    Ok(BackupPayload {
        exported_at: chrono::Local::now().to_rfc3339(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        source_crypt_enabled: cfg.crypt_enabled,
        include_local_paths: req.include_local_paths,
        crypt,
        targets,
        folders,
        preferences,
        bisync,
    })
}

pub fn seal_backup_payload(payload: &BackupPayload, passphrase: &str) -> Result<Vec<u8>, String> {
    validate_export_passphrase(passphrase)?;
    let plaintext = Zeroizing::new(
        serde_json::to_vec(payload).map_err(|e| format!("序列化配置包失败: {e}"))?,
    );
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err("配置数据体积超过 1 MB 上限，无法导出".to_string());
    }

    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut salt).map_err(|e| format!("生成加密盐值失败: {e}"))?;
    getrandom::fill(&mut nonce_bytes).map_err(|e| format!("生成加密随机数失败: {e}"))?;

    let key_bytes = derive_key(passphrase.as_bytes(), &salt)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&*key_bytes));
    let aad = build_aad(PACKAGE_VERSION, &salt, &nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext.as_slice(),
                aad: &aad,
            },
        )
        .map_err(|_| "加密配置包失败".to_string())?;

    let envelope = EncryptedEnvelope {
        format: PACKAGE_FORMAT.to_string(),
        version: PACKAGE_VERSION,
        kdf: KDF_NAME.to_string(),
        cipher: CIPHER_NAME.to_string(),
        salt_b64: BASE64.encode(salt),
        nonce_b64: BASE64.encode(nonce_bytes),
        ciphertext_b64: BASE64.encode(ciphertext),
    };
    let out = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| format!("封装配置包头失败: {e}"))?;
    if out.len() > MAX_PACKAGE_BYTES {
        return Err("生成的配置包超过 2 MB 上限".to_string());
    }
    Ok(out)
}

pub fn open_backup_bytes(raw: &[u8], passphrase: &str) -> Result<BackupPayload, String> {
    validate_import_passphrase(passphrase)?;
    if raw.len() > MAX_PACKAGE_BYTES {
        return Err("配置包体积超过 2 MB 上限，拒绝读取".to_string());
    }
    let envelope: EncryptedEnvelope = serde_json::from_slice(raw)
        .map_err(|_| "不是有效的 RcloneFlash 加密配置包 (.rfcfg)".to_string())?;
    if envelope.format != PACKAGE_FORMAT {
        return Err("文件格式标识不匹配，不是有效的 RcloneFlash 配置包".to_string());
    }
    if envelope.version != PACKAGE_VERSION {
        return Err(format!(
            "不支持的配置包版本 v{}，请更新 RcloneFlash 后重试",
            envelope.version
        ));
    }
    if envelope.kdf != KDF_NAME || envelope.cipher != CIPHER_NAME {
        return Err("不支持的配置包加密算法".to_string());
    }

    let salt_vec = BASE64
        .decode(envelope.salt_b64.as_bytes())
        .map_err(|_| "配置包头损坏（盐值编码无效）".to_string())?;
    let nonce_vec = BASE64
        .decode(envelope.nonce_b64.as_bytes())
        .map_err(|_| "配置包头损坏（随机数编码无效）".to_string())?;
    let ciphertext = BASE64
        .decode(envelope.ciphertext_b64.as_bytes())
        .map_err(|_| "配置包密文损坏".to_string())?;

    let salt: [u8; SALT_LEN] = salt_vec
        .try_into()
        .map_err(|_| "配置包头损坏（盐值长度无效）".to_string())?;
    let nonce_bytes: [u8; NONCE_LEN] = nonce_vec
        .try_into()
        .map_err(|_| "配置包头损坏（随机数长度无效）".to_string())?;
    if ciphertext.len() < 16 {
        return Err("配置包密文不完整".to_string());
    }

    let key_bytes = derive_key(passphrase.as_bytes(), &salt)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&*key_bytes));
    let aad = build_aad(envelope.version, &salt, &nonce_bytes);
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: ciphertext.as_slice(),
                    aad: &aad,
                },
            )
            .map_err(|_| "口令错误或配置包已损坏".to_string())?,
    );
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err("配置包明文超过 1 MB 安全上限".to_string());
    }

    let payload: BackupPayload =
        serde_json::from_slice(&plaintext).map_err(|_| "配置包内部数据结构无效".to_string())?;
    validate_payload_integrity(&payload)?;
    Ok(payload)
}

fn validate_payload_integrity(payload: &BackupPayload) -> Result<(), String> {
    let mut target_ids = BTreeSet::new();
    for t in payload.targets.as_deref().unwrap_or(&[]) {
        let id = t.id.trim();
        if id.is_empty() || !target_ids.insert(id.to_string()) {
            return Err("配置包内包含空白或重复的存储目标 ID，已拒绝读取".to_string());
        }
    }
    let mut folder_ids = BTreeSet::new();
    for f in payload.folders.as_deref().unwrap_or(&[]) {
        let id = f.id.trim();
        if id.is_empty() || !folder_ids.insert(id.to_string()) {
            return Err("配置包内包含空白或重复的文件夹 ID，已拒绝读取".to_string());
        }
    }
    Ok(())
}

pub fn export_config_to_file(cfg: &AppConfig, req: &ExportRequest) -> Result<ExportSummary, String> {
    let path_str = req.path.trim();
    if path_str.is_empty() {
        return Err("请选择导出文件的保存位置".to_string());
    }
    let payload = build_backup_payload(cfg, req)?;
    let sealed = seal_backup_payload(&payload, &req.passphrase)?;
    write_file_atomic(Path::new(path_str), &sealed, true)
        .map_err(|e| format!("写入加密配置包失败: {e}"))?;
    Ok(ExportSummary {
        path: path_str.to_string(),
        bytes_written: sealed.len(),
        target_count: payload.targets.as_ref().map_or(0, Vec::len),
        folder_count: payload.folders.as_ref().map_or(0, Vec::len),
        included_crypt: payload.crypt.is_some(),
        included_preferences: payload.preferences.is_some(),
        included_bisync: payload.bisync.is_some(),
    })
}

pub fn read_and_open_backup_file(path: &Path, passphrase: &str) -> Result<BackupPayload, String> {
    let file = fs::File::open(path).map_err(|e| format!("打开配置包失败: {e}"))?;
    let mut buf = Vec::new();
    file.take((MAX_PACKAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取配置包失败: {e}"))?;
    if buf.len() > MAX_PACKAGE_BYTES {
        return Err("配置包体积超过 2 MB 上限，拒绝读取".to_string());
    }
    open_backup_bytes(&buf, passphrase)
}

fn is_windows_device_path(raw: &str) -> bool {
    raw.starts_with(r"\\.\")
        || raw.starts_with(r"\\?\")
        || raw.starts_with("//./")
        || raw.starts_with("//?/")
}

fn is_unc_network_path(raw: &str) -> bool {
    !is_windows_device_path(raw) && (raw.starts_with(r"\\") || raw.starts_with("//"))
}

fn is_absolute_for_host(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_windows_device_path(trimmed) {
        return false;
    }
    #[cfg(windows)]
    {
        let bytes = trimmed.as_bytes();
        let drive_abs = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/');
        drive_abs || is_unc_network_path(trimmed)
    }
    #[cfg(not(windows))]
    {
        trimmed.starts_with('/')
    }
}

/// 探测本机目录状态；对配置包中带入的 UNC 网络路径默认不自动访问，避免触发非预期外连。
pub fn probe_directory(raw: &str, allow_unc_probe: bool) -> DirProbeResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DirProbeResult {
            status: DirProbeStatus::Unset,
            message: "未指定本机路径，请点击「选择目录」".to_string(),
        };
    }
    if is_windows_device_path(trimmed) || !is_absolute_for_host(trimmed) {
        return DirProbeResult {
            status: DirProbeStatus::Invalid,
            message: "路径格式无效（不适配当前系统或为设备路径），请重新选择目录".to_string(),
        };
    }
    if !allow_unc_probe && is_unc_network_path(trimmed) {
        return DirProbeResult {
            status: DirProbeStatus::NeedsConfirm,
            message: "网络共享路径未自动探测，请手动重新选择确认".to_string(),
        };
    }

    let path = Path::new(trimmed);
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return DirProbeResult {
                status: DirProbeStatus::NotFound,
                message: "本机不存在该目录，请重新选择或先新建目录".to_string(),
            };
        }
        Err(_) => {
            return DirProbeResult {
                status: DirProbeStatus::Unreadable,
                message: "无法读取该目录（可能无权限或磁盘未挂载）".to_string(),
            };
        }
    };
    if !meta.is_dir() {
        return DirProbeResult {
            status: DirProbeStatus::NotDirectory,
            message: "该路径指向文件而不是文件夹，请重新选择".to_string(),
        };
    }

    match fs::read_dir(path) {
        Err(_) => DirProbeResult {
            status: DirProbeStatus::Unreadable,
            message: "无法读取目录内容（请检查读写权限）".to_string(),
        },
        Ok(mut rd) => match rd.next() {
            None => DirProbeResult {
                status: DirProbeStatus::Empty,
                message: "目录为空".to_string(),
            },
            Some(Ok(_)) => DirProbeResult {
                status: DirProbeStatus::NonEmpty,
                message: "本机已存在且已有文件".to_string(),
            },
            Some(Err(_)) => DirProbeResult {
                status: DirProbeStatus::Unreadable,
                message: "读取目录项时发生错误（请检查权限）".to_string(),
            },
        },
    }
}

fn exported_folder_effective_filter(f: &ExportedFolder) -> (FolderFilterMode, Vec<String>) {
    if f.filter_mode != FolderFilterMode::All {
        let rules = SyncFolder::normalize_rule_list(&f.filter_rules);
        if rules.is_empty() {
            (FolderFilterMode::All, Vec::new())
        } else {
            (f.filter_mode, rules)
        }
    } else if !f.include_subdirs.is_empty() {
        let rules: Vec<String> = f
            .include_subdirs
            .iter()
            .filter(|s| SyncFolder::is_valid_include_subdir(s))
            .map(|s| format!("{s}/"))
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

/// 检查启用了过滤规则的导入上传文件夹是否有效非空，避免仅存在被跳过文件时漏掉空目录保护。
fn probe_folder_scope(
    local_dir: &str,
    mode: FolderFilterMode,
    rules: &[String],
    direction: FolderSyncDirection,
) -> DirProbeResult {
    let base = probe_directory(local_dir, false);
    if direction == FolderSyncDirection::Download || base.status != DirProbeStatus::NonEmpty {
        return base;
    }
    match mode {
        FolderFilterMode::All => base,
        FolderFilterMode::Include => {
            if rules.is_empty() {
                return base;
            }
            let root = Path::new(local_dir.trim());
            let any_non_empty = rules.iter().any(|rule| {
                if let Some(dir_rel) = rule.strip_suffix('/') {
                    let sub_path = root.join(dir_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                    probe_directory(&sub_path.to_string_lossy(), false).status == DirProbeStatus::NonEmpty
                } else {
                    let file_path = root.join(rule.replace('/', std::path::MAIN_SEPARATOR_STR));
                    file_path.is_file()
                }
            });
            if any_non_empty {
                base
            } else {
                DirProbeResult {
                    status: DirProbeStatus::Empty,
                    message: "白名单中已勾选的路径当前均为空或尚未创建".to_string(),
                }
            }
        }
        FolderFilterMode::Exclude => {
            if rules.is_empty() {
                return base;
            }
            let root = Path::new(local_dir.trim());
            let any_visible = fs::read_dir(root)
                .ok()
                .map(|entries| {
                    entries.flatten().any(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        SyncFolder::matches_filter_parts(mode, rules, &name, is_dir, false)
                    })
                })
                .unwrap_or(true);
            if any_visible {
                base
            } else {
                DirProbeResult {
                    status: DirProbeStatus::Empty,
                    message: "该目录内现有条目均已被黑名单排除".to_string(),
                }
            }
        }
    }
}

fn detect_host_option_warnings(target: &CloudTarget) -> Vec<String> {
    const SUSPICIOUS_KEYS: &[&str] = &[
        "key_file",
        "pubkey_file",
        "known_hosts_file",
        "ssh",
        "proxy",
        "service_account_file",
        "client_cert",
        "client_key",
        "ca_cert",
        "config_file",
    ];
    target
        .options
        .iter()
        .filter(|(k, v)| {
            !v.trim().is_empty()
                && SUSPICIOUS_KEYS
                    .iter()
                    .any(|s| k.eq_ignore_ascii_case(s) || k.to_ascii_lowercase().ends_with("_file"))
        })
        .map(|(k, _)| k.clone())
        .collect()
}

pub fn build_import_preview(
    session_id: String,
    payload: &BackupPayload,
    current: &AppConfig,
) -> ImportPreview {
    let pkg_target_names: HashMap<&str, String> = payload
        .targets
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|t| (t.id.as_str(), t.name.clone()))
        .collect();

    let existing_subdir_map: HashMap<String, String> = current
        .folders
        .iter()
        .map(|f| (f.sanitized_remote_subdir().to_lowercase(), f.name.clone()))
        .collect();

    let crypt = payload.crypt.as_ref().map(|c| {
        let differs = c.enabled != current.crypt_enabled
            || c.password != current.crypt_password
            || c.salt != current.crypt_salt;
        PreviewCrypt {
            enabled: c.enabled,
            has_password: !c.password.is_empty(),
            has_salt: !c.salt.is_empty(),
            differs_from_current: differs,
            current_has_targets: !current.targets.is_empty(),
        }
    });

    let targets: Vec<PreviewTarget> = payload
        .targets
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|t| {
            let is_local = t.protocol.trim() == "local";
            let local_probe = is_local.then(|| probe_directory(&t.remote_dir, false));
            PreviewTarget {
                id: t.id.clone(),
                name: t.name.clone(),
                protocol: t.protocol.clone(),
                destination: t.formatted_destination(),
                remote_dir: t.remote_dir.clone(),
                sync_deletions: t.sync_deletions,
                history_enabled: t.history_enabled,
                history_retention_days: t.clamped_retention_days(),
                history_max_versions: t.clamped_max_versions(),
                behavior_label: t.behavior_label().to_string(),
                enabled: t.enabled,
                is_local,
                local_probe,
                host_option_warnings: detect_host_option_warnings(t),
            }
        })
        .collect();

    let folders: Vec<PreviewFolder> = payload
        .folders
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|f| {
            let subdir = SyncFolder::sanitize_subdir_segment(&f.remote_subdir);
            let (eff_mode, eff_rules) = exported_folder_effective_filter(f);
            let (scope_kind, tids, tnames, missing) = match f.sync_direction {
                FolderSyncDirection::Download => {
                    let mut ids = Vec::new();
                    let mut names = Vec::new();
                    let mut miss = Vec::new();
                    if let Some(pid) = f.pull_source_target_id.as_deref().filter(|s| !s.is_empty()) {
                        ids.push(pid.to_string());
                        if let Some(name) = pkg_target_names.get(pid) {
                            names.push(name.clone());
                        } else {
                            miss.push(pid.to_string());
                        }
                    }
                    ("selected".to_string(), ids, names, miss)
                }
                FolderSyncDirection::Bisync => {
                    let mut ids = Vec::new();
                    let mut names = Vec::new();
                    let mut miss = Vec::new();
                    if let Some(bid) = f.bisync_target_id.as_deref().filter(|s| !s.is_empty()) {
                        ids.push(bid.to_string());
                        if let Some(name) = pkg_target_names.get(bid) {
                            names.push(name.clone());
                        } else {
                            miss.push(bid.to_string());
                        }
                    }
                    if let TargetScope::Selected(aux) = &f.target_scope {
                        for id in aux {
                            if Some(id.as_str()) == f.bisync_target_id.as_deref() {
                                continue;
                            }
                            ids.push(id.clone());
                            if let Some(name) = pkg_target_names.get(id.as_str()) {
                                names.push(name.clone());
                            } else {
                                miss.push(id.clone());
                            }
                        }
                    }
                    ("selected".to_string(), ids, names, miss)
                }
                FolderSyncDirection::Upload => match &f.target_scope {
                    TargetScope::All => ("all".to_string(), Vec::new(), Vec::new(), Vec::new()),
                    TargetScope::Selected(ids) => {
                        let mut names = Vec::new();
                        let mut miss = Vec::new();
                        for id in ids {
                            if let Some(name) = pkg_target_names.get(id.as_str()) {
                                names.push(name.clone());
                            } else {
                                miss.push(id.clone());
                            }
                        }
                        ("selected".to_string(), ids.clone(), names, miss)
                    }
                },
            };
            let subdir_conflict_with = existing_subdir_map.get(&subdir.to_lowercase()).cloned();
            PreviewFolder {
                id: f.id.clone(),
                name: f.name.clone(),
                local_dir: f.local_dir.clone(),
                remote_subdir: subdir,
                enabled: f.enabled,
                target_scope_kind: scope_kind,
                target_ids: tids,
                target_names: tnames,
                missing_target_ids: missing,
                dir_probe: probe_folder_scope(&f.local_dir, eff_mode, &eff_rules, f.sync_direction),
                subdir_conflict_with,
                filter_mode: eff_mode,
                filter_rules: eff_rules,
                sync_direction: f.sync_direction,
                bisync_target_id: f.bisync_target_id.clone(),
                pull_source_target_id: f.pull_source_target_id.clone(),
                pull_delete_local: f.pull_delete_local,
                include_subdirs: f.include_subdirs.clone(),
            }
        })
        .collect();

    let bisync = payload.bisync.as_ref().map(|b| PreviewBisync {
        enabled: b.enabled,
        target_id: b.target_id.clone(),
        target_name: b
            .target_id
            .as_deref()
            .and_then(|id| pkg_target_names.get(id).cloned()),
        auto: b.auto,
    });

    let current_summary = CurrentConfigSummary {
        target_count: current.targets.len(),
        folder_count: current.folders.len(),
        crypt_enabled: current.crypt_enabled,
        has_all_scope_folders: current.folders.iter().any(|f| f.target_ids.is_empty()),
        existing_subdirs: current
            .folders
            .iter()
            .map(|f| f.sanitized_remote_subdir())
            .collect(),
        existing_local_dirs: current.folders.iter().map(|f| f.local_dir.clone()).collect(),
    };

    ImportPreview {
        session_id,
        exported_at: payload.exported_at.clone(),
        app_version: payload.app_version.clone(),
        source_crypt_enabled: payload.source_crypt_enabled,
        include_local_paths: payload.include_local_paths,
        crypt,
        targets,
        folders,
        preferences: payload.preferences.clone(),
        bisync,
        current: current_summary,
    }
}

fn normalize_path_for_compare(raw: &str) -> PathBuf {
    let path = Path::new(raw.trim());
    if let Ok(canon) = fs::canonicalize(path) {
        return strip_win_verbatim_prefix(canon);
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_win_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

fn path_compare_key(p: &Path) -> String {
    let norm = p.to_string_lossy().replace('\\', "/");
    let trimmed = if norm.len() > 1 && !(norm.len() == 3 && norm.as_bytes()[1] == b':') {
        norm.trim_end_matches('/')
    } else {
        norm.as_str()
    };
    #[cfg(windows)]
    {
        trimmed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ka = path_compare_key(a);
    let kb = path_compare_key(b);
    if ka == kb {
        return true;
    }
    let a_prefix = if ka.ends_with('/') { ka.clone() } else { format!("{ka}/") };
    let b_prefix = if kb.ends_with('/') { kb.clone() } else { format!("{kb}/") };
    kb.starts_with(&a_prefix) || ka.starts_with(&b_prefix)
}

fn allocate_fresh_target_id(used: &mut BTreeSet<String>) -> String {
    let mut suffix = [0u8; 4];
    let _ = getrandom::fill(&mut suffix);
    let rand_hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let mut seq = 1usize;
    loop {
        let candidate = format!("tgt_imp_{rand_hex}_{seq}");
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
        seq += 1;
    }
}

fn allocate_fresh_folder_id(used: &mut BTreeSet<String>) -> String {
    let mut seq = 1usize;
    loop {
        let candidate = format!("folder_{seq}");
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
        seq += 1;
    }
}

/// 纯函数构建最终配置：统一处理全新 ID 分配、引用重写、重名阻止、路径重叠与空目录暂停保护。
pub fn build_imported_config(
    current: &AppConfig,
    payload: &BackupPayload,
    req: &ApplyImportRequest,
) -> Result<BuiltImportConfig, String> {
    if !req.import_crypt
        && req.targets.is_empty()
        && req.folders.is_empty()
        && !req.import_preferences
        && !req.import_bisync
    {
        return Err("请至少勾选一项要导入的内容".to_string());
    }

    let mut result = match req.mode {
        ImportMode::Merge => current.clone(),
        ImportMode::Overwrite => AppConfig {
            rclone_path: current.rclone_path.clone(),
            download_dir: current.download_dir.clone(),
            last_sync_epoch_secs: 0,
            crypt_enabled: payload.source_crypt_enabled,
            ..AppConfig::default()
        },
    };

    // 1. 加密配置作为整体原子应用
    let mut imported_crypt = false;
    if req.import_crypt {
        let crypt = payload
            .crypt
            .as_ref()
            .ok_or_else(|| "配置包中不包含加密配置".to_string())?;
        result.crypt_enabled = crypt.enabled;
        result.crypt_password = crypt.password.clone();
        result.crypt_salt = crypt.salt.clone();
        imported_crypt = true;
    }

    // 2. 存储目标：始终分配全新本机 ID，避免复用旧 ID 误撞本机残留 bisync 状态
    let pkg_targets: BTreeMap<&str, &CloudTarget> = payload
        .targets
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();

    let mut used_target_ids: BTreeSet<String> = result
        .targets
        .iter()
        .map(|t| t.id.to_lowercase())
        .collect();
    // 覆盖模式同样避开旧本机与包内原 ID，确保新建路由不撞历史状态目录。
    for t in &current.targets {
        used_target_ids.insert(t.id.to_lowercase());
    }
    for id in pkg_targets.keys() {
        used_target_ids.insert(id.to_lowercase());
    }

    let mut target_id_map: HashMap<String, String> = HashMap::new();
    let mut imported_target_ids_new: Vec<String> = Vec::new();
    let mut seen_req_targets = BTreeSet::new();

    for choice in &req.targets {
        if !seen_req_targets.insert(choice.id.as_str()) {
            return Err("请求中包含重复的存储目标项".to_string());
        }
        let src = pkg_targets
            .get(choice.id.as_str())
            .ok_or_else(|| format!("配置包中未找到存储目标 {}", choice.id))?;
        let mut target = (*src).clone();
        target.id = allocate_fresh_target_id(&mut used_target_ids);
        if target.protocol.trim() == "local" {
            if let Some(ref ov) = choice.remote_dir_override {
                target.remote_dir = ov.trim().to_string();
            }
            let probe = probe_directory(&target.remote_dir, true);
            if !matches!(probe.status, DirProbeStatus::Empty | DirProbeStatus::NonEmpty) {
                return Err(format!(
                    "本地目标「{}」的路径无效：{}",
                    target.name, probe.message
                ));
            }
        }
        target_id_map.insert(choice.id.clone(), target.id.clone());
        imported_target_ids_new.push(target.id.clone());
        result.targets.push(target);
    }

    // 收集所有本地协议目标路径，用于校验同步源（含本机已有与新导入）与本地目标是否重叠。
    let local_target_paths: Vec<(String, PathBuf)> = result
        .targets
        .iter()
        .filter(|t| t.protocol.trim() == "local" && !t.remote_dir.trim().is_empty())
        .map(|t| (t.name.clone(), normalize_path_for_compare(&t.remote_dir)))
        .collect();

    for existing_folder in &result.folders {
        let norm_existing = normalize_path_for_compare(&existing_folder.local_dir);
        for (tgt_name, tgt_path) in &local_target_paths {
            if paths_overlap(&norm_existing, tgt_path) {
                return Err(format!(
                    "本机已有文件夹「{}」与本地存储目标「{tgt_name}」的路径重叠，请修改本地目标路径",
                    existing_folder.name
                ));
            }
        }
    }

    // 3. 同步文件夹：始终分配新 ID，阻止 remote_subdir / local_dir 撞车并重写目标绑定
    let pkg_folders: BTreeMap<&str, &ExportedFolder> = payload
        .folders
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|f| (f.id.as_str(), f))
        .collect();

    let mut used_folder_ids: BTreeSet<String> = result
        .folders
        .iter()
        .map(|f| f.id.to_lowercase())
        .collect();
    for f in &current.folders {
        used_folder_ids.insert(f.id.to_lowercase());
    }
    for id in pkg_folders.keys() {
        used_folder_ids.insert(id.to_lowercase());
    }

    let mut used_subdirs: BTreeSet<String> = result
        .folders
        .iter()
        .map(|f| f.sanitized_remote_subdir().to_lowercase())
        .collect();
    let mut used_local_keys: BTreeSet<String> = result
        .folders
        .iter()
        .map(|f| path_compare_key(&normalize_path_for_compare(&f.local_dir)))
        .collect();

    let mut seen_req_folders = BTreeSet::new();
    let mut paused_empty_folders = 0usize;

    for choice in &req.folders {
        if !seen_req_folders.insert(choice.id.as_str()) {
            return Err("请求中包含重复的文件夹项".to_string());
        }
        let src = pkg_folders
            .get(choice.id.as_str())
            .ok_or_else(|| format!("配置包中未找到文件夹 {}", choice.id))?;

        let local_dir = choice.local_dir.trim().to_string();
        let probe = probe_directory(&local_dir, true);
        if !matches!(probe.status, DirProbeStatus::Empty | DirProbeStatus::NonEmpty) {
            return Err(format!(
                "文件夹「{}」的本地路径无效：{}",
                src.name, probe.message
            ));
        }

        let norm_local = normalize_path_for_compare(&local_dir);
        let local_key = path_compare_key(&norm_local);
        if !used_local_keys.insert(local_key) {
            return Err(format!("文件夹「{}」的本地路径与已有目录重复", src.name));
        }
        for (tgt_name, tgt_path) in &local_target_paths {
            if paths_overlap(&norm_local, tgt_path) {
                return Err(format!(
                    "文件夹「{}」与本地存储目标「{tgt_name}」的路径重叠，无法同步到自身或父子目录",
                    src.name
                ));
            }
        }

        let raw_subdir = choice.remote_subdir.trim();
        let subdir = SyncFolder::sanitize_subdir_segment(raw_subdir);
        if raw_subdir.is_empty() || subdir.is_empty() || raw_subdir != subdir {
            return Err(format!(
                "文件夹「{}」的云端映射名无效，只能是单层合法目录名",
                src.name
            ));
        }
        if !used_subdirs.insert(subdir.to_lowercase()) {
            return Err(format!(
                "云端映射名「{subdir}」与已有文件夹重名，请修改映射名或取消勾选该文件夹"
            ));
        }

        let (eff_mode, eff_rules) = exported_folder_effective_filter(src);
        let (mapped_target_ids, mapped_bisync_target, mapped_pull_source) = match src.sync_direction {
            FolderSyncDirection::Download => {
                let mapped = src
                    .pull_source_target_id
                    .as_deref()
                    .and_then(|old| target_id_map.get(old).cloned());
                if mapped.is_none() {
                    return Err(format!(
                        "单向拉取文件夹「{}」指定的来源目标未勾选导入，请先勾选对应目标或取消导入此文件夹",
                        src.name
                    ));
                }
                (Vec::new(), None, mapped)
            }
            FolderSyncDirection::Bisync => {
                let mapped_primary = src
                    .bisync_target_id
                    .as_deref()
                    .and_then(|old| target_id_map.get(old).cloned());
                if mapped_primary.is_none() {
                    return Err(format!(
                        "双向同步文件夹「{}」指定的双向主盘未勾选导入，请先勾选对应目标或取消导入此文件夹",
                        src.name
                    ));
                }
                let mapped_aux: Vec<String> = match &src.target_scope {
                    TargetScope::Selected(old_ids) => old_ids
                        .iter()
                        .filter_map(|old| target_id_map.get(old).cloned())
                        .filter(|new_id| Some(new_id.as_str()) != mapped_primary.as_deref())
                        .collect(),
                    TargetScope::All => Vec::new(),
                };
                (mapped_aux, mapped_primary, None)
            }
            FolderSyncDirection::Upload => {
                let ids = match &src.target_scope {
                    TargetScope::Selected(old_ids) => {
                        let mapped: Vec<String> = old_ids
                            .iter()
                            .filter_map(|old| target_id_map.get(old).cloned())
                            .collect();
                        if mapped.is_empty() {
                            return Err(format!(
                                "文件夹「{}」指定的存储目标均未勾选导入，请先勾选对应目标或取消导入此文件夹",
                                src.name
                            ));
                        }
                        mapped
                    }
                    TargetScope::All => {
                        // 合并模式且本机已有目标时，原「全部目标」的导入文件夹仅限定到本次导入的目标，防止意外写入旧目标。
                        if req.mode == ImportMode::Merge
                            && !current.targets.is_empty()
                            && !imported_target_ids_new.is_empty()
                        {
                            imported_target_ids_new.clone()
                        } else {
                            Vec::new()
                        }
                    }
                };
                (ids, None, None)
            }
        };

        let mut enabled = src.enabled;
        let effective_probe = probe_folder_scope(&local_dir, eff_mode, &eff_rules, src.sync_direction);
        if src.sync_direction != FolderSyncDirection::Download
            && effective_probe.status == DirProbeStatus::Empty
            && req.pause_empty_folders
        {
            enabled = false;
            paused_empty_folders += 1;
        }

        let new_id = allocate_fresh_folder_id(&mut used_folder_ids);
        result.folders.push(SyncFolder {
            id: new_id,
            name: src.name.clone(),
            local_dir,
            remote_subdir: subdir,
            enabled,
            target_ids: mapped_target_ids,
            filter_mode: eff_mode,
            filter_rules: eff_rules,
            sync_direction: src.sync_direction,
            bisync_target_id: mapped_bisync_target,
            pull_source_target_id: mapped_pull_source,
            pull_delete_local: src.pull_delete_local,
            include_subdirs: Vec::new(),
        });
    }

    // 4. 通用偏好设置（不含 bisync 与本机 rclone_path）
    let mut imported_preferences = false;
    if req.import_preferences {
        let prefs = payload
            .preferences
            .as_ref()
            .ok_or_else(|| "配置包中不包含通用偏好设置".to_string())?;
        result.auto_sync_on_launch = prefs.auto_sync_on_launch;
        result.watch_enabled = prefs.watch_enabled;
        result.debounce_seconds = prefs.debounce_seconds;
        result.sync_interval_minutes = prefs.sync_interval_minutes;
        result.max_history_records = prefs.max_history_records;
        result.minimize_to_tray = prefs.minimize_to_tray;
        result.webview_low_memory = prefs.webview_low_memory;
        if matches!(prefs.theme.as_str(), "system" | "light" | "dark") {
            result.theme = prefs.theme.clone();
        }
        imported_preferences = true;
    }

    // 5. 兼容旧版配置包中的全局双向配置：覆盖导入时转为对应文件夹的暂停态双向配置，防换机误覆盖。
    let mut bisync_preselected = false;
    if req.mode == ImportMode::Overwrite && req.import_bisync {
        if let Some(bi) = &payload.bisync {
            if let Some(old_tid) = &bi.target_id {
                if let Some(new_tid) = target_id_map.get(old_tid) {
                    for folder in &mut result.folders {
                        if folder.sync_direction == FolderSyncDirection::Upload
                            && folder.matches_target(new_tid)
                        {
                            let aux: Vec<String> = if folder.target_ids.is_empty() {
                                imported_target_ids_new
                                    .iter()
                                    .filter(|id| *id != new_tid)
                                    .cloned()
                                    .collect()
                            } else {
                                folder
                                    .target_ids
                                    .iter()
                                    .filter(|id| *id != new_tid)
                                    .cloned()
                                    .collect()
                            };
                            folder.sync_direction = FolderSyncDirection::Bisync;
                            folder.bisync_target_id = Some(new_tid.clone());
                            folder.target_ids = aux;
                            folder.enabled = false;
                        }
                    }
                    bisync_preselected = true;
                }
            }
        }
    }

    let normalized = normalize_config(result);
    Ok(BuiltImportConfig {
        config: normalized,
        summary: ImportApplySummary {
            imported_targets: req.targets.len(),
            imported_folders: req.folders.len(),
            paused_empty_folders,
            imported_crypt,
            imported_preferences,
            bisync_preselected,
        },
    })
}
