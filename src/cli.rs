use crate::config::{
    append_history, load_config, load_history, normalize_config, resolve_data_dir, save_config,
    AppConfig, CloudTarget, FolderFilterMode, FolderSyncDirection, SyncFolder, SyncRecord,
};
use crate::ipc::try_call_running_instance;
use crate::rclone::{
    probe_rclone_info, run_bisync_with_progress, run_sync_with_progress_filtered,
    test_target_connection, ActiveJobControl,
};
use crate::sync_engine::{now_epoch_secs, SyncCoordinator};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CLI_HELP_TEXT: &str = r#"RcloneFlash CLI（轻量命令行入口，支持 --json 结构化输出）

用法:
  RcloneFlash.exe cli <命令> [参数] [--json]

说明:
  - 若托盘/主界面正在运行，命令会自动通过本机 IPC 转发给主进程执行并实时刷新界面；
  - 若主界面未运行，CLI 会独立执行并立即退出（0 常驻进程）；
  - 在 Windows PowerShell 直接调用时如需同步等待输出，请在末尾加 `| Out-String`（管道/脚本或 AI 调用会自动同步等待）；
  - 出于安全边界，CLI 不提供读取明文密码、关闭加密或不可逆云端删除命令。

可用命令:
  status
      查看运行状态、数据目录、rclone 版本、目录/目标统计与最近同步状态

  folder list
      列出所有同步文件夹及其方向、过滤模式和规则

  folder add --local <目录绝对路径> [--name <名称>] [--remote <云端子目录>]
             [--direction upload|bisync|download] [--bisync-target <主盘ID或名称>]
             [--pull-source <目标ID或名称>] [--pull-delete-local]
             [--filter-mode all|include|exclude] [--rule <相对路径>]...
             [--target <目标ID或名称>]... [--disabled]
      新增同步文件夹（目录规则以 `/` 结尾如 `logs/`，文件规则如 `config.db`）

  folder set-filter <文件夹ID或名称> --mode all|include|exclude [--rule <相对路径>]...
      设置文件夹同步范围（全部 / 白名单仅同步 / 黑名单排除）

  folder set-direction <文件夹ID或名称> --direction upload|bisync|download
                       [--bisync-target <主盘ID或名称>] [--target <辅助冷备目标>]...
                       [--pull-source <目标ID或名称>] [--pull-delete-local]
      切换同步方向（upload=本地→云端，bisync=主盘双向+可选冷备，download=单盘云端→本地）

  folder enable|disable|remove <文件夹ID或名称>
      启用、停用或移除同步文件夹配置（不删本地与云端文件）

  target list
      列出所有存储目标（自动脱敏隐藏全部密码与 Token）

  target add --name <名称> --protocol <协议> [--remote-dir <远端目录>]
             [--opt KEY=VAL]... [--opt-env KEY=环境变量名]...
             [--sync-deletions true|false] [--history true|false] [--disabled]
      添加存储目标（推荐使用 --opt-env 从环境变量传入敏感密码）

  target test <目标ID或名称>
      测试存储目标连通性

  target enable|disable <目标ID或名称>
      启用或停用存储目标

  sync [--folder <文件夹ID或名称>] [--target <目标ID或名称>] [--bisync]
      立即执行同步并等待完成，输出传输统计与结果

  logs [--limit <条数，默认10>]
      查看最近同步历史记录
"#;

#[cfg(windows)]
fn attach_parent_console_if_needed() {
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetConsoleOutputCP, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || GetFileType(h) == FILE_TYPE_UNKNOWN {
            if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
                SetConsoleOutputCP(65001);
            }
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_needed() {}

pub fn should_run_cli_from_args<I: IntoIterator<Item = String>>(args: I) -> bool {
    let mut it = args.into_iter();
    let _exe = it.next();
    matches!(it.next().as_deref(), Some("cli" | "--cli"))
}

fn is_sensitive_opt_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("pass")
        || k.contains("secret")
        || k.contains("token")
        || k.contains("key")
        || k.contains("auth")
        || k.contains("credential")
}

/// 严格脱敏后的目标视图，确保 CLI 绝不吐出密码、Secret Key 或 OAuth Token。
pub fn redacted_target_json(t: &CloudTarget) -> Value {
    let mut safe_opts = Map::new();
    for (k, v) in &t.options {
        if is_sensitive_opt_key(k) {
            safe_opts.insert(k.clone(), Value::String("***".to_string()));
        } else {
            safe_opts.insert(k.clone(), Value::String(v.clone()));
        }
    }
    json!({
        "id": t.id,
        "name": t.name,
        "enabled": t.enabled,
        "protocol": t.protocol,
        "remote_dir": t.remote_dir,
        "destination": t.formatted_destination(),
        "behavior": t.behavior_label(),
        "sync_deletions": t.sync_deletions,
        "history_enabled": t.history_enabled,
        "history_retention_days": t.clamped_retention_days(),
        "history_max_versions": t.clamped_max_versions(),
        "transfers": t.clamped_transfers(),
        "checkers": t.clamped_checkers(),
        "options": safe_opts,
    })
}

pub fn folder_json(f: &SyncFolder) -> Value {
    let (mode, rules) = f.effective_filter();
    json!({
        "id": f.id,
        "name": f.name,
        "local_dir": f.local_dir,
        "remote_subdir": f.sanitized_remote_subdir(),
        "enabled": f.enabled,
        "sync_direction": f.sync_direction,
        "bisync_target_id": f.bisync_target_id,
        "pull_source_target_id": f.pull_source_target_id,
        "pull_delete_local": f.pull_delete_local,
        "filter_mode": mode,
        "filter_rules": rules,
        "target_ids": f.target_ids,
    })
}

fn allocate_unique_id<'a>(existing: impl Iterator<Item = &'a str>, prefix: &str) -> String {
    let used: std::collections::BTreeSet<String> = existing.map(|s| s.to_ascii_lowercase()).collect();
    let base = format!("{prefix}_{}", now_epoch_secs());
    if !used.contains(&base.to_ascii_lowercase()) {
        return base;
    }
    for n in 2..=100_000 {
        let cand = format!("{base}_{n}");
        if !used.contains(&cand.to_ascii_lowercase()) {
            return cand;
        }
    }
    base
}

fn resolve_target_id(cfg: &AppConfig, needle: &str) -> Result<String, String> {
    let q = needle.trim();
    if let Some(t) = cfg.targets.iter().find(|t| t.id == q) {
        return Ok(t.id.clone());
    }
    let matches: Vec<&CloudTarget> = cfg
        .targets
        .iter()
        .filter(|t| t.name.eq_ignore_ascii_case(q))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id.clone()),
        0 => Err(format!("未找到存储目标「{q}」")),
        _ => Err(format!("存在多个同名目标「{q}」，请改用目标 ID")),
    }
}

fn resolve_folder_index(cfg: &AppConfig, needle: &str) -> Result<usize, String> {
    let q = needle.trim();
    if let Some(idx) = cfg.folders.iter().position(|f| f.id == q) {
        return Ok(idx);
    }
    let matches: Vec<usize> = cfg
        .folders
        .iter()
        .enumerate()
        .filter(|(_, f)| f.name.eq_ignore_ascii_case(q) || f.remote_subdir.eq_ignore_ascii_case(q))
        .map(|(i, _)| i)
        .collect();
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(format!("未找到同步文件夹「{q}」")),
        _ => Err(format!("存在多个同名文件夹「{q}」，请改用文件夹 ID")),
    }
}

fn parse_filter_mode(raw: &str) -> Result<FolderFilterMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(FolderFilterMode::All),
        "include" | "whitelist" => Ok(FolderFilterMode::Include),
        "exclude" | "blacklist" => Ok(FolderFilterMode::Exclude),
        other => Err(format!("不支持的过滤模式「{other}」，可选: all | include | exclude")),
    }
}

fn parse_direction(raw: &str) -> Result<FolderSyncDirection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "upload" | "up" => Ok(FolderSyncDirection::Upload),
        "bisync" | "two-way" | "twoway" | "bi" => Ok(FolderSyncDirection::Bisync),
        "download" | "pull" | "down" => Ok(FolderSyncDirection::Download),
        other => Err(format!("不支持的同步方向「{other}」，可选: upload | bisync | download")),
    }
}

fn build_status_value(cfg: &AppConfig, data_dir: &Path, via_ipc: bool) -> Value {
    let rclone_info = probe_rclone_info(&cfg.rclone_path);
    let history = load_history(data_dir);
    let bisync_folder_count = cfg.folders.iter().filter(|f| f.is_bisync()).count();
    let download_folder_count = cfg.folders.iter().filter(|f| f.is_download_only()).count();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "mode": if via_ipc { "ipc_running_instance" } else { "standalone" },
        "data_dir": data_dir.to_string_lossy(),
        "is_ready": cfg.is_ready(),
        "crypt_enabled": cfg.crypt_enabled,
        "crypt_password_configured": !cfg.crypt_password.is_empty(),
        "watch_enabled": cfg.watch_enabled,
        "debounce_seconds": cfg.clamped_debounce_seconds(),
        "sync_interval_minutes": cfg.clamped_sync_interval_minutes(),
        "bisync_folder_count": bisync_folder_count,
        "download_folder_count": download_folder_count,
        "folder_count": cfg.folders.len(),
        "enabled_folder_count": cfg.folders.iter().filter(|f| f.enabled).count(),
        "target_count": cfg.targets.len(),
        "enabled_target_count": cfg.targets.iter().filter(|t| t.enabled).count(),
        "rclone": {
            "found": rclone_info.found,
            "version": rclone_info.version,
            "resolved_path": rclone_info.resolved_path,
            "warning": rclone_info.warning,
        },
        "last_record": history.first(),
    })
}

fn apply_config_mutation(cfg: &AppConfig, action: &str, params: &Value) -> Result<(AppConfig, Value), String> {
    let mut next = cfg.clone();
    match action {
        "folder.add" => {
            let local_dir = params
                .get("local_dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if local_dir.is_empty() || !Path::new(local_dir).is_absolute() {
                return Err("请通过 --local 提供本地文件夹的绝对路径".to_string());
            }
            let direction = parse_direction(
                params.get("sync_direction").and_then(Value::as_str).unwrap_or("upload"),
            )?;
            let filter_mode = parse_filter_mode(
                params.get("filter_mode").and_then(Value::as_str).unwrap_or("all"),
            )?;
            let raw_rules: Vec<String> = params
                .get("filter_rules")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let norm_rules = SyncFolder::normalize_rule_list(&raw_rules);
            if filter_mode != FolderFilterMode::All && norm_rules.is_empty() {
                return Err("白名单或黑名单模式至少需要提供一条有效的 --rule 路径".to_string());
            }

            let mut bisync_target_id = None;
            let mut pull_source_target_id = None;
            let mut target_ids = Vec::new();
            match direction {
                FolderSyncDirection::Download => {
                    let src_ref = params
                        .get("pull_source")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "单向拉取模式（download）必须通过 --pull-source 指定唯一来源目标".to_string())?;
                    pull_source_target_id = Some(resolve_target_id(&next, src_ref)?);
                }
                FolderSyncDirection::Bisync => {
                    let pri_ref = params
                        .get("bisync_target")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "双向同步模式（bisync）必须通过 --bisync-target 指定唯一双向主盘".to_string())?;
                    let pri_id = resolve_target_id(&next, pri_ref)?;
                    bisync_target_id = Some(pri_id.clone());
                    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
                        for item in arr.iter().filter_map(Value::as_str) {
                            let tid = resolve_target_id(&next, item)?;
                            if tid != pri_id {
                                target_ids.push(tid);
                            }
                        }
                    }
                }
                FolderSyncDirection::Upload => {
                    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
                        for item in arr.iter().filter_map(Value::as_str) {
                            target_ids.push(resolve_target_id(&next, item)?);
                        }
                    }
                }
            }

            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let remote_subdir = params
                .get("remote_subdir")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let enabled = params.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let pull_delete_local = params
                .get("pull_delete_local")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let new_id = allocate_unique_id(next.folders.iter().map(|f| f.id.as_str()), "folder");
            next.folders.push(SyncFolder {
                id: new_id,
                name,
                local_dir: local_dir.to_string(),
                remote_subdir,
                enabled,
                target_ids,
                filter_mode,
                filter_rules: norm_rules,
                sync_direction: direction,
                bisync_target_id,
                pull_source_target_id,
                pull_delete_local,
                include_subdirs: Vec::new(),
            });
            let normalized = normalize_config(next);
            let added = normalized
                .folders
                .last()
                .map(folder_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "folder": added })))
        }
        "folder.set_filter" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少文件夹 ID 或名称".to_string())?;
            let idx = resolve_folder_index(&next, selector)?;
            let mode = parse_filter_mode(
                params
                    .get("mode")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "请通过 --mode 指定 all | include | exclude".to_string())?,
            )?;
            let raw_rules: Vec<String> = params
                .get("rules")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let rules = SyncFolder::normalize_rule_list(&raw_rules);
            if mode != FolderFilterMode::All && rules.is_empty() {
                return Err("白名单或黑名单模式至少需要提供一条有效的 --rule 路径".to_string());
            }
            next.folders[idx].filter_mode = mode;
            next.folders[idx].filter_rules = if mode == FolderFilterMode::All {
                Vec::new()
            } else {
                rules
            };
            next.folders[idx].include_subdirs.clear();
            let fid = next.folders[idx].id.clone();
            let normalized = normalize_config(next);
            let updated = normalized
                .folders
                .iter()
                .find(|f| f.id == fid)
                .map(folder_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "folder": updated })))
        }
        "folder.set_direction" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少文件夹 ID 或名称".to_string())?;
            let idx = resolve_folder_index(&next, selector)?;
            let direction = parse_direction(
                params
                    .get("direction")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "请通过 --direction 指定 upload | bisync | download".to_string())?,
            )?;
            match direction {
                FolderSyncDirection::Download => {
                    let src_ref = params
                        .get("pull_source")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "切换到单向拉取必须提供 --pull-source <目标ID或名称>".to_string())?;
                    let tid = resolve_target_id(&next, src_ref)?;
                    next.folders[idx].sync_direction = FolderSyncDirection::Download;
                    next.folders[idx].bisync_target_id = None;
                    next.folders[idx].pull_source_target_id = Some(tid);
                    next.folders[idx].pull_delete_local = params
                        .get("pull_delete_local")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    next.folders[idx].target_ids.clear();
                }
                FolderSyncDirection::Bisync => {
                    let pri_ref = params
                        .get("bisync_target")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "切换到双向同步必须提供 --bisync-target <主盘ID或名称>".to_string())?;
                    let pri_id = resolve_target_id(&next, pri_ref)?;
                    let mut aux_ids = Vec::new();
                    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
                        for item in arr.iter().filter_map(Value::as_str) {
                            let tid = resolve_target_id(&next, item)?;
                            if tid != pri_id {
                                aux_ids.push(tid);
                            }
                        }
                    }
                    next.folders[idx].sync_direction = FolderSyncDirection::Bisync;
                    next.folders[idx].bisync_target_id = Some(pri_id);
                    next.folders[idx].pull_source_target_id = None;
                    next.folders[idx].pull_delete_local = false;
                    next.folders[idx].target_ids = aux_ids;
                }
                FolderSyncDirection::Upload => {
                    next.folders[idx].sync_direction = FolderSyncDirection::Upload;
                    next.folders[idx].bisync_target_id = None;
                    next.folders[idx].pull_source_target_id = None;
                    next.folders[idx].pull_delete_local = false;
                    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
                        let mut tids = Vec::new();
                        for item in arr.iter().filter_map(Value::as_str) {
                            tids.push(resolve_target_id(&next, item)?);
                        }
                        next.folders[idx].target_ids = tids;
                    }
                }
            }
            let fid = next.folders[idx].id.clone();
            let normalized = normalize_config(next);
            let updated = normalized
                .folders
                .iter()
                .find(|f| f.id == fid)
                .map(folder_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "folder": updated })))
        }
        "folder.set_enabled" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少文件夹 ID 或名称".to_string())?;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "缺少 enabled 状态".to_string())?;
            let idx = resolve_folder_index(&next, selector)?;
            next.folders[idx].enabled = enabled;
            let fid = next.folders[idx].id.clone();
            let normalized = normalize_config(next);
            let updated = normalized
                .folders
                .iter()
                .find(|f| f.id == fid)
                .map(folder_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "folder": updated })))
        }
        "folder.remove" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少文件夹 ID 或名称".to_string())?;
            let idx = resolve_folder_index(&next, selector)?;
            let removed = next.folders.remove(idx);
            let normalized = normalize_config(next);
            Ok((normalized, json!({ "removed": folder_json(&removed) })))
        }
        "target.add" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "请通过 --name 指定存储目标名称".to_string())?
                .to_string();
            let protocol = params
                .get("protocol")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "请通过 --protocol 指定协议（如 webdav / s3 / sftp / local / onedrive）".to_string())?
                .to_ascii_lowercase();
            let remote_dir = params
                .get("remote_dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or(if protocol == "local" { "" } else { "RcloneFlash" })
                .to_string();
            let mut options = BTreeMap::new();
            if let Some(obj) = params.get("options").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        options.insert(k.clone(), s.to_string());
                    }
                }
            }
            if protocol == "webdav" && !options.contains_key("vendor") {
                options.insert("vendor".to_string(), "other".to_string());
            } else if protocol == "s3" && !options.contains_key("provider") {
                options.insert("provider".to_string(), "Other".to_string());
            }
            let target = CloudTarget {
                id: allocate_unique_id(next.targets.iter().map(|t| t.id.as_str()), "tgt"),
                name,
                enabled: params.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                protocol,
                remote_dir,
                sync_deletions: params
                    .get("sync_deletions")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                history_enabled: params
                    .get("history_enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                history_retention_days: 30,
                history_max_versions: 0,
                transfers: 2,
                checkers: 4,
                options,
            };
            if !target.is_valid() {
                return Err("存储目标缺少必填连接参数（例如 WebDAV 需要 url，local/s3 需要 remote-dir，sftp 需要 host）".to_string());
            }
            next.targets.push(target);
            let normalized = normalize_config(next);
            let added = normalized
                .targets
                .last()
                .map(redacted_target_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "target": added })))
        }
        "target.set_enabled" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少目标 ID 或名称".to_string())?;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "缺少 enabled 状态".to_string())?;
            let tid = resolve_target_id(&next, selector)?;
            if let Some(t) = next.targets.iter_mut().find(|t| t.id == tid) {
                t.enabled = enabled;
            }
            let normalized = normalize_config(next);
            let updated = normalized
                .targets
                .iter()
                .find(|t| t.id == tid)
                .map(redacted_target_json)
                .unwrap_or(Value::Null);
            Ok((normalized, json!({ "target": updated })))
        }
        other => Err(format!("不支持的配置变更命令: {other}")),
    }
}

/// 供运行中的主进程 IPC 服务调用，复用 SyncCoordinator 的同一把配置锁与同步锁，并回调刷新 GUI。
pub async fn execute_action_via_coordinator<F>(
    coord: &Arc<SyncCoordinator>,
    action: &str,
    params: Value,
    on_config_changed: F,
) -> Result<Value, String>
where
    F: Fn(AppConfig),
{
    match action {
        "status" => {
            let cfg = coord.config.lock().await.clone();
            Ok(build_status_value(&cfg, &coord.data_dir, true))
        }
        "folder.list" => {
            let cfg = coord.config.lock().await.clone();
            let list: Vec<Value> = cfg.folders.iter().map(folder_json).collect();
            Ok(json!({ "folders": list }))
        }
        "target.list" => {
            let cfg = coord.config.lock().await.clone();
            let list: Vec<Value> = cfg.targets.iter().map(redacted_target_json).collect();
            Ok(json!({ "targets": list }))
        }
        "logs" => {
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .clamp(1, 200) as usize;
            let list: Vec<SyncRecord> = load_history(&coord.data_dir)
                .into_iter()
                .take(limit)
                .collect();
            Ok(json!({ "logs": list }))
        }
        "target.test" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少目标 ID 或名称".to_string())?;
            let cfg = coord.config.lock().await.clone();
            let tid = resolve_target_id(&cfg, selector)?;
            let target = cfg
                .targets
                .iter()
                .find(|t| t.id == tid)
                .cloned()
                .ok_or_else(|| "存储目标不存在".to_string())?;
            let started = std::time::Instant::now();
            let res = test_target_connection(&cfg, &target).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            Ok(json!({
                "target_id": target.id,
                "target_name": target.name,
                "ok": res.ok,
                "message": res.message,
                "detail": res.detail,
                "latency_ms": latency_ms,
            }))
        }
        "sync" => {
            let cfg = coord.config.lock().await.clone();
            let folder_ids = if let Some(sel) = params.get("folder").and_then(Value::as_str) {
                let idx = resolve_folder_index(&cfg, sel)?;
                Some(vec![cfg.folders[idx].id.clone()])
            } else {
                None
            };
            let target_id = if let Some(sel) = params.get("target").and_then(Value::as_str) {
                Some(resolve_target_id(&cfg, sel)?)
            } else {
                None
            };
            let force_bisync = params
                .get("bisync")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let records = coord
                .run_batch_sync_and_wait("CLI 手动同步".to_string(), folder_ids, target_id, force_bisync)
                .await?;
            let all_ok = records.iter().all(|r| r.status == "success");
            Ok(json!({ "all_ok": all_ok, "records": records }))
        }
        "folder.add"
        | "folder.set_filter"
        | "folder.set_direction"
        | "folder.set_enabled"
        | "folder.remove"
        | "target.add"
        | "target.set_enabled" => {
            let current = coord.config.lock().await.clone();
            let (updated_cfg, data) = apply_config_mutation(&current, action, &params)?;
            let (saved_cfg, _history) = coord.persist_settings(updated_cfg).await?;
            on_config_changed(saved_cfg);
            Ok(data)
        }
        other => Err(format!("未知的 IPC 命令: {other}")),
    }
}

/// 当托盘/主界面未运行时，CLI 独立执行并立即退出（0 后台常驻）。
async fn execute_action_standalone(data_dir: &Path, action: &str, params: Value) -> Result<Value, String> {
    let cfg = normalize_config(load_config(data_dir).unwrap_or_default());
    match action {
        "status" => Ok(build_status_value(&cfg, data_dir, false)),
        "folder.list" => {
            let list: Vec<Value> = cfg.folders.iter().map(folder_json).collect();
            Ok(json!({ "folders": list }))
        }
        "target.list" => {
            let list: Vec<Value> = cfg.targets.iter().map(redacted_target_json).collect();
            Ok(json!({ "targets": list }))
        }
        "logs" => {
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .clamp(1, 200) as usize;
            let list: Vec<SyncRecord> = load_history(data_dir).into_iter().take(limit).collect();
            Ok(json!({ "logs": list }))
        }
        "target.test" => {
            let selector = params
                .get("selector")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少目标 ID 或名称".to_string())?;
            let tid = resolve_target_id(&cfg, selector)?;
            let target = cfg
                .targets
                .iter()
                .find(|t| t.id == tid)
                .cloned()
                .ok_or_else(|| "存储目标不存在".to_string())?;
            let started = std::time::Instant::now();
            let res = test_target_connection(&cfg, &target).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            Ok(json!({
                "target_id": target.id,
                "target_name": target.name,
                "ok": res.ok,
                "message": res.message,
                "detail": res.detail,
                "latency_ms": latency_ms,
            }))
        }
        "sync" => {
            if cfg.crypt_enabled && cfg.crypt_password.is_empty() {
                return Err("已开启端到端加密但尚未设置加密主密码，请先在软件设置中配置主密码".to_string());
            }
            let folder_ids = if let Some(sel) = params.get("folder").and_then(Value::as_str) {
                let idx = resolve_folder_index(&cfg, sel)?;
                Some(vec![cfg.folders[idx].id.clone()])
            } else {
                None
            };
            let single_target_id = if let Some(sel) = params.get("target").and_then(Value::as_str) {
                Some(resolve_target_id(&cfg, sel)?)
            } else {
                None
            };
            let force_bisync = params
                .get("bisync")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let queue = crate::sync_engine::build_sync_queue(
                &cfg,
                folder_ids.as_deref(),
                single_target_id.as_deref(),
                force_bisync,
            );
            if queue.is_empty() {
                return Err("没有匹配且已启用的文件夹与存储目标可执行同步".to_string());
            }

            let ctrl = Arc::new(ActiveJobControl::default());
            let max_hist = cfg.clamped_max_history();
            let mut records = Vec::with_capacity(queue.len());
            let mut any_success = false;
            for (folder, target, is_bisync) in queue {
                let rec = if is_bisync {
                    run_bisync_with_progress(
                        &cfg,
                        folder,
                        target,
                        data_dir,
                        "CLI 手动同步",
                        ctrl.clone(),
                        |_| {},
                    )
                    .await
                } else {
                    run_sync_with_progress_filtered(
                        &cfg,
                        folder,
                        target,
                        "CLI 手动同步",
                        None,
                        ctrl.clone(),
                        |_| {},
                    )
                    .await
                };
                any_success |= rec.status == "success";
                let _ = append_history(data_dir, rec.clone(), max_hist);
                records.push(rec);
            }
            if any_success {
                let mut updated = cfg.clone();
                updated.last_sync_epoch_secs = now_epoch_secs();
                let _ = save_config(data_dir, &updated);
            }
            let all_ok = records.iter().all(|r| r.status == "success");
            Ok(json!({ "all_ok": all_ok, "records": records }))
        }
        "folder.add"
        | "folder.set_filter"
        | "folder.set_direction"
        | "folder.set_enabled"
        | "folder.remove"
        | "target.add"
        | "target.set_enabled" => {
            let (updated_cfg, data) = apply_config_mutation(&cfg, action, &params)?;
            save_config(data_dir, &updated_cfg)?;
            Ok(data)
        }
        other => Err(format!("未知的 CLI 命令: {other}")),
    }
}

struct ParsedCli {
    action: String,
    params: Value,
    as_json: bool,
    show_help: bool,
    data_dir_override: Option<PathBuf>,
}

fn parse_bool_flag(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!("无效的布尔值「{other}」，请填 true 或 false")),
    }
}

fn parse_cli_args(args: &[String]) -> Result<ParsedCli, String> {
    let mut as_json = false;
    let mut data_dir_override = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--data-dir" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--data-dir 需要指定目录路径".to_string())?;
                data_dir_override = Some(PathBuf::from(v));
                i += 2;
            }
            _ => {
                rest.push(args[i].clone());
                i += 1;
            }
        }
    }

    if rest.is_empty()
        || matches!(rest[0].as_str(), "-h" | "--help" | "help")
        || rest.iter().any(|a| a == "-h" || a == "--help")
    {
        return Ok(ParsedCli {
            action: "help".to_string(),
            params: Value::Null,
            as_json,
            show_help: true,
            data_dir_override,
        });
    }

    let (action, params) = match rest[0].as_str() {
        "status" => ("status".to_string(), json!({})),
        "logs" => {
            let mut limit: u64 = 10;
            let mut idx = 1;
            while idx < rest.len() {
                match rest[idx].as_str() {
                    "--limit" | "-n" => {
                        let v = rest
                            .get(idx + 1)
                            .ok_or_else(|| "--limit 需要提供数字".to_string())?;
                        limit = v
                            .parse::<u64>()
                            .map_err(|_| format!("无效的 --limit 数值「{v}」"))?;
                        idx += 2;
                    }
                    other => return Err(format!("logs 不支持的参数: {other}")),
                }
            }
            ("logs".to_string(), json!({ "limit": limit }))
        }
        "sync" => {
            let mut folder: Option<String> = None;
            let mut target: Option<String> = None;
            let mut bisync = false;
            let mut idx = 1;
            while idx < rest.len() {
                match rest[idx].as_str() {
                    "--folder" => {
                        folder = Some(
                            rest.get(idx + 1)
                                .ok_or_else(|| "--folder 需要提供文件夹 ID 或名称".to_string())?
                                .clone(),
                        );
                        idx += 2;
                    }
                    "--target" => {
                        target = Some(
                            rest.get(idx + 1)
                                .ok_or_else(|| "--target 需要提供目标 ID 或名称".to_string())?
                                .clone(),
                        );
                        idx += 2;
                    }
                    "--bisync" => {
                        bisync = true;
                        idx += 1;
                    }
                    other => return Err(format!("sync 不支持的参数: {other}")),
                }
            }
            (
                "sync".to_string(),
                json!({ "folder": folder, "target": target, "bisync": bisync }),
            )
        }
        "folder" => {
            let sub = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| "folder 需要子命令: list | add | set-filter | set-direction | enable | disable | remove".to_string())?;
            match sub {
                "list" => ("folder.list".to_string(), json!({})),
                "enable" | "disable" | "remove" => {
                    let sel = rest
                        .get(2)
                        .ok_or_else(|| format!("folder {sub} 需要提供文件夹 ID 或名称"))?
                        .clone();
                    if sub == "remove" {
                        ("folder.remove".to_string(), json!({ "selector": sel }))
                    } else {
                        (
                            "folder.set_enabled".to_string(),
                            json!({ "selector": sel, "enabled": sub == "enable" }),
                        )
                    }
                }
                "set-filter" => {
                    let sel = rest
                        .get(2)
                        .ok_or_else(|| "folder set-filter 需要先指定文件夹 ID 或名称".to_string())?
                        .clone();
                    let mut mode: Option<String> = None;
                    let mut rules: Vec<String> = Vec::new();
                    let mut idx = 3;
                    while idx < rest.len() {
                        match rest[idx].as_str() {
                            "--mode" => {
                                mode = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--mode 需要提供 all | include | exclude".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--rule" => {
                                rules.push(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--rule 需要提供相对路径".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            other => return Err(format!("folder set-filter 不支持的参数: {other}")),
                        }
                    }
                    (
                        "folder.set_filter".to_string(),
                        json!({
                            "selector": sel,
                            "mode": mode.ok_or_else(|| "请通过 --mode 指定 all | include | exclude".to_string())?,
                            "rules": rules,
                        }),
                    )
                }
                "set-direction" => {
                    let sel = rest
                        .get(2)
                        .ok_or_else(|| "folder set-direction 需要先指定文件夹 ID 或名称".to_string())?
                        .clone();
                    let mut direction: Option<String> = None;
                    let mut bisync_target: Option<String> = None;
                    let mut pull_source: Option<String> = None;
                    let mut pull_delete_local = false;
                    let mut targets: Vec<String> = Vec::new();
                    let mut has_targets = false;
                    let mut idx = 3;
                    while idx < rest.len() {
                        match rest[idx].as_str() {
                            "--direction" => {
                                direction = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--direction 需要提供 upload | bisync | download".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--bisync-target" | "--primary-target" => {
                                bisync_target = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--bisync-target 需要提供双向主盘目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--target" => {
                                has_targets = true;
                                targets.push(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--target 需要提供目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--pull-source" => {
                                pull_source = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--pull-source 需要提供目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--pull-delete-local" => {
                                pull_delete_local = true;
                                idx += 1;
                            }
                            other => return Err(format!("folder set-direction 不支持的参数: {other}")),
                        }
                    }
                    let mut obj = Map::new();
                    obj.insert("selector".to_string(), json!(sel));
                    obj.insert(
                        "direction".to_string(),
                        json!(direction.ok_or_else(|| "请通过 --direction 指定 upload | bisync | download".to_string())?),
                    );
                    obj.insert("bisync_target".to_string(), json!(bisync_target));
                    obj.insert("pull_source".to_string(), json!(pull_source));
                    obj.insert("pull_delete_local".to_string(), json!(pull_delete_local));
                    if has_targets {
                        obj.insert("targets".to_string(), json!(targets));
                    }
                    ("folder.set_direction".to_string(), Value::Object(obj))
                }
                "add" => {
                    let mut local_dir = String::new();
                    let mut name = String::new();
                    let mut remote_subdir = String::new();
                    let mut direction = "upload".to_string();
                    let mut bisync_target: Option<String> = None;
                    let mut pull_source: Option<String> = None;
                    let mut pull_delete_local = false;
                    let mut filter_mode = "all".to_string();
                    let mut filter_rules: Vec<String> = Vec::new();
                    let mut targets: Vec<String> = Vec::new();
                    let mut enabled = true;
                    let mut idx = 2;
                    while idx < rest.len() {
                        match rest[idx].as_str() {
                            "--local" | "--local-dir" => {
                                local_dir = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--local 需要提供本地绝对路径".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--name" => {
                                name = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--name 需要提供名称".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--remote" | "--remote-subdir" => {
                                remote_subdir = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--remote 需要提供云端映射名".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--direction" => {
                                direction = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--direction 需要提供 upload | bisync | download".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--bisync-target" | "--primary-target" => {
                                bisync_target = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--bisync-target 需要提供双向主盘目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--pull-source" => {
                                pull_source = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--pull-source 需要提供目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--pull-delete-local" => {
                                pull_delete_local = true;
                                idx += 1;
                            }
                            "--filter-mode" => {
                                filter_mode = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--filter-mode 需要提供 all | include | exclude".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--rule" => {
                                filter_rules.push(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--rule 需要提供相对路径".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--target" => {
                                targets.push(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--target 需要提供目标 ID 或名称".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--disabled" => {
                                enabled = false;
                                idx += 1;
                            }
                            other => return Err(format!("folder add 不支持的参数: {other}")),
                        }
                    }
                    (
                        "folder.add".to_string(),
                        json!({
                            "local_dir": local_dir,
                            "name": name,
                            "remote_subdir": remote_subdir,
                            "sync_direction": direction,
                            "bisync_target": bisync_target,
                            "pull_source": pull_source,
                            "pull_delete_local": pull_delete_local,
                            "filter_mode": filter_mode,
                            "filter_rules": filter_rules,
                            "targets": targets,
                            "enabled": enabled,
                        }),
                    )
                }
                other => return Err(format!("未知的 folder 子命令: {other}")),
            }
        }
        "target" => {
            let sub = rest
                .get(1)
                .map(String::as_str)
                .ok_or_else(|| "target 需要子命令: list | add | test | enable | disable".to_string())?;
            match sub {
                "list" => ("target.list".to_string(), json!({})),
                "test" => {
                    let sel = rest
                        .get(2)
                        .ok_or_else(|| "target test 需要提供目标 ID 或名称".to_string())?
                        .clone();
                    ("target.test".to_string(), json!({ "selector": sel }))
                }
                "enable" | "disable" => {
                    let sel = rest
                        .get(2)
                        .ok_or_else(|| format!("target {sub} 需要提供目标 ID 或名称"))?
                        .clone();
                    (
                        "target.set_enabled".to_string(),
                        json!({ "selector": sel, "enabled": sub == "enable" }),
                    )
                }
                "add" => {
                    let mut name = String::new();
                    let mut protocol = String::new();
                    let mut remote_dir: Option<String> = None;
                    let mut options = Map::new();
                    let mut sync_deletions = true;
                    let mut history_enabled = false;
                    let mut enabled = true;
                    let mut idx = 2;
                    while idx < rest.len() {
                        match rest[idx].as_str() {
                            "--name" => {
                                name = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--name 需要提供名称".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--protocol" => {
                                protocol = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--protocol 需要提供协议名".to_string())?
                                    .clone();
                                idx += 2;
                            }
                            "--remote-dir" => {
                                remote_dir = Some(
                                    rest.get(idx + 1)
                                        .ok_or_else(|| "--remote-dir 需要提供远端目录".to_string())?
                                        .clone(),
                                );
                                idx += 2;
                            }
                            "--opt" => {
                                let pair = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--opt 需要提供 KEY=VALUE".to_string())?;
                                let (k, v) = pair
                                    .split_once('=')
                                    .ok_or_else(|| format!("--opt 格式应为 KEY=VALUE，收到「{pair}」"))?;
                                options.insert(k.trim().to_string(), Value::String(v.to_string()));
                                idx += 2;
                            }
                            "--opt-env" => {
                                let pair = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--opt-env 需要提供 KEY=ENV_VAR".to_string())?;
                                let (k, env_name) = pair
                                    .split_once('=')
                                    .ok_or_else(|| format!("--opt-env 格式应为 KEY=ENV_VAR，收到「{pair}」"))?;
                                let val = std::env::var(env_name.trim())
                                    .map_err(|_| format!("未找到环境变量「{}」", env_name.trim()))?;
                                options.insert(k.trim().to_string(), Value::String(val));
                                idx += 2;
                            }
                            "--sync-deletions" => {
                                let v = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--sync-deletions 需要 true 或 false".to_string())?;
                                sync_deletions = parse_bool_flag(v)?;
                                idx += 2;
                            }
                            "--history" => {
                                let v = rest
                                    .get(idx + 1)
                                    .ok_or_else(|| "--history 需要 true 或 false".to_string())?;
                                history_enabled = parse_bool_flag(v)?;
                                idx += 2;
                            }
                            "--disabled" => {
                                enabled = false;
                                idx += 1;
                            }
                            other => return Err(format!("target add 不支持的参数: {other}")),
                        }
                    }
                    (
                        "target.add".to_string(),
                        json!({
                            "name": name,
                            "protocol": protocol,
                            "remote_dir": remote_dir,
                            "options": options,
                            "sync_deletions": sync_deletions,
                            "history_enabled": history_enabled,
                            "enabled": enabled,
                        }),
                    )
                }
                other => return Err(format!("未知的 target 子命令: {other}")),
            }
        }
        other => return Err(format!("未知命令「{other}」，请运行 `RcloneFlash.exe cli --help` 查看用法")),
    };

    Ok(ParsedCli {
        action,
        params,
        as_json,
        show_help: false,
        data_dir_override,
    })
}

fn format_human_output(action: &str, data: &Value) -> String {
    match action {
        "status" => {
            let mode = data.get("mode").and_then(Value::as_str).unwrap_or("-");
            let ver = data.get("version").and_then(Value::as_str).unwrap_or("-");
            let dir = data.get("data_dir").and_then(Value::as_str).unwrap_or("-");
            let ready = data.get("is_ready").and_then(Value::as_bool).unwrap_or(false);
            let crypt = data.get("crypt_enabled").and_then(Value::as_bool).unwrap_or(false);
            let f_en = data.get("enabled_folder_count").and_then(Value::as_u64).unwrap_or(0);
            let f_all = data.get("folder_count").and_then(Value::as_u64).unwrap_or(0);
            let t_en = data.get("enabled_target_count").and_then(Value::as_u64).unwrap_or(0);
            let t_all = data.get("target_count").and_then(Value::as_u64).unwrap_or(0);
            let rc_ver = data
                .pointer("/rclone/version")
                .and_then(Value::as_str)
                .unwrap_or("未检测到");
            format!(
                "RcloneFlash v{ver} ({mode})\n数据目录: {dir}\n就绪状态: {}\n端到端加密: {}\n同步文件夹: {f_en}/{f_all} 已启用\n存储目标: {t_en}/{t_all} 已启用\nrclone 内核: {rc_ver}",
                if ready { "已就绪" } else { "待完善配置" },
                if crypt { "已开启" } else { "未开启" },
            )
        }
        "folder.list" => {
            let arr = data
                .get("folders")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                return "当前尚未配置同步文件夹。".to_string();
            }
            arr.iter()
                .map(|f| {
                    let id = f.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                    let en = if f.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                        "启用"
                    } else {
                        "停用"
                    };
                    let dir_tag = match f.get("sync_direction").and_then(Value::as_str) {
                        Some("download") => "↓仅拉取",
                        Some("bisync") => "⇄双向同步",
                        _ => "↑上传备份",
                    };
                    let fm = f.get("filter_mode").and_then(Value::as_str).unwrap_or("all");
                    let rules = f
                        .get("filter_rules")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let local = f.get("local_dir").and_then(Value::as_str).unwrap_or("");
                    let sub = f.get("remote_subdir").and_then(Value::as_str).unwrap_or("");
                    format!("[{id}] {name} ({en} · {dir_tag} · 过滤:{fm}/{rules}条)\n  本地: {local}  云端: /{sub}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "target.list" => {
            let arr = data
                .get("targets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                return "当前尚未配置存储目标。".to_string();
            }
            arr.iter()
                .map(|t| {
                    let id = t.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = t.get("name").and_then(Value::as_str).unwrap_or("");
                    let proto = t.get("protocol").and_then(Value::as_str).unwrap_or("");
                    let dest = t.get("destination").and_then(Value::as_str).unwrap_or("");
                    let en = if t.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                        "启用"
                    } else {
                        "停用"
                    };
                    let beh = t.get("behavior").and_then(Value::as_str).unwrap_or("");
                    format!("[{id}] {name} ({proto} · {en} · {beh}) -> {dest}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "target.test" => {
            let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
            let ms = data.get("latency_ms").and_then(Value::as_u64).unwrap_or(0);
            format!("{} ({ms}ms): {msg}", if ok { "连接成功" } else { "连接失败" })
        }
        "sync" => {
            let arr = data
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            arr.iter()
                .map(|r| {
                    let st = r.get("status").and_then(Value::as_str).unwrap_or("");
                    let tn = r.get("target_name").and_then(Value::as_str).unwrap_or("");
                    let mode = r.get("mode").and_then(Value::as_str).unwrap_or("");
                    let sum = r.get("summary").and_then(Value::as_str).unwrap_or("");
                    format!("[{st}] {tn} ({mode}): {sum}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "logs" => {
            let arr = data
                .get("logs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if arr.is_empty() {
                return "暂无同步日志。".to_string();
            }
            arr.iter()
                .map(|r| {
                    let ts = r.get("timestamp").and_then(Value::as_str).unwrap_or("");
                    let st = r.get("status").and_then(Value::as_str).unwrap_or("");
                    let tn = r.get("target_name").and_then(Value::as_str).unwrap_or("");
                    let sum = r.get("summary").and_then(Value::as_str).unwrap_or("");
                    format!("{ts} [{st}] {tn} - {sum}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => serde_json::to_string_pretty(data).unwrap_or_else(|_| "完成".to_string()),
    }
}

/// 供 `main.rs` 入口直接调用：解析 `cli` 参数、优先走托盘 IPC、失败回退独立模式，返回进程退出码。
pub fn run_cli_main() -> i32 {
    attach_parent_console_if_needed();
    let raw_args: Vec<String> = std::env::args().skip(2).collect();
    let parsed = match parse_cli_args(&raw_args) {
        Ok(p) => p,
        Err(err) => {
            if raw_args.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::to_string(&json!({ "ok": false, "error": err })).unwrap_or_default()
                );
            } else {
                eprintln!("错误: {err}");
            }
            return 1;
        }
    };

    if parsed.show_help {
        if parsed.as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "commands": [
                        "status",
                        "folder list",
                        "folder add",
                        "folder set-filter",
                        "folder set-direction",
                        "folder enable|disable|remove",
                        "target list",
                        "target add",
                        "target test",
                        "target enable|disable",
                        "sync",
                        "logs"
                    ],
                    "help": CLI_HELP_TEXT,
                }))
                .unwrap_or_default()
            );
        } else {
            print!("{CLI_HELP_TEXT}");
        }
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        return 0;
    }

    let data_dir = parsed.data_dir_override.unwrap_or_else(resolve_data_dir);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("启动 CLI 运行时失败: {e}");
            return 1;
        }
    };

    let result = rt.block_on(async {
        if let Some(ipc_res) = try_call_running_instance(&data_dir, &parsed.action, parsed.params.clone()).await {
            ipc_res
        } else {
            execute_action_standalone(&data_dir, &parsed.action, parsed.params.clone()).await
        }
    });

    let code = match result {
        Ok(data) => {
            let logical_ok = match parsed.action.as_str() {
                "target.test" => data.get("ok").and_then(Value::as_bool).unwrap_or(true),
                "sync" => data.get("all_ok").and_then(Value::as_bool).unwrap_or(true),
                _ => true,
            };
            if parsed.as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": logical_ok, "data": data }))
                        .unwrap_or_default()
                );
            } else {
                println!("{}", format_human_output(&parsed.action, &data));
            }
            if logical_ok { 0 } else { 1 }
        }
        Err(err) => {
            if parsed.as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": false, "error": err }))
                        .unwrap_or_default()
                );
            } else {
                eprintln!("错误: {err}");
            }
            1
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    code
}
