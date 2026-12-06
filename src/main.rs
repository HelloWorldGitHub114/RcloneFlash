#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

fn main() {
    if rclone_flash_lib::cli::should_run_cli_from_args(std::env::args()) {
        std::process::exit(rclone_flash_lib::cli::run_cli_main());
    }
    rclone_flash_lib::run();
}

#[cfg(test)]
mod tests {
    use rclone_flash_lib::backup::{
        build_backup_payload, build_import_preview, build_imported_config, export_config_to_file,
        open_backup_bytes, probe_directory, read_and_open_backup_file, seal_backup_payload,
        ApplyImportRequest, DirProbeStatus, ExportRequest, ImportFolderChoice, ImportMode,
        ImportTargetChoice, TargetScope, MAX_PACKAGE_BYTES,
    };
    use rclone_flash_lib::build_webview_browser_args;
    use rclone_flash_lib::config::{
        append_history, load_config, normalize_config, save_config, trim_history, AppConfig,
        CloudTarget, FolderFilterMode, FolderSyncDirection, SyncFolder, SyncRecord,
    };
    use rclone_flash_lib::ipc::{start_ipc_server, try_call_running_instance};
    use rclone_flash_lib::validate_allowed_external_url;
    #[cfg(windows)]
    use rclone_flash_lib::dpapi::{protect_bytes, unprotect_bytes};
    use rclone_flash_lib::rclone::{
        browse_cloud_dir, create_storage_dir, delete_history_items, delete_storage_items,
        download_cloud_items_with_progress, find_rclone_exe, import_rclone_conf_file,
        list_remote_files, load_rclone_providers, parse_history_restore_target, probe_rclone_info,
        prune_target_history_at, restore_from_remote_with_progress, restore_history_items,
        run_bisync_with_progress, run_sync_with_progress, run_sync_with_progress_filtered,
        select_expired_history_paths, test_target_connection, transfer_flags_for_target,
        translate_error, upload_to_storage_with_progress, ActiveJobControl, CloudArea, CloudItemRef,
    };
    use rclone_flash_lib::single_instance::{acquire_or_signal, AcquireResult};
    use rclone_flash_lib::sync_engine::{
        build_sync_queue, compute_periodic_backoff_secs, is_periodic_sync_due, now_epoch_secs,
        EngineEvent, SyncCoordinator,
    };
    use rclone_flash_lib::watcher::{FolderChangeBatch, WatchedFolder, WatcherController};
    use tokio::sync::mpsc;
    use std::collections::BTreeMap;
    use std::fs;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const NULL_CONFIG: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

    struct CleanupGuard {
        children: Vec<std::process::Child>,
        root: PathBuf,
    }

    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            for c in &mut self.children {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn wait_port(addr: &str) {
        for _ in 0..40 {
            if std::net::TcpStream::connect(addr).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("timeout waiting for local test server at {addr}");
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("_test_{}_{}", tag, std::process::id()))
    }

    fn spawn_rclone_server(rclone_exe: &Path, args: &[&str]) -> std::process::Child {
        let mut cmd = std::process::Command::new(rclone_exe);
        cmd.args(["--config", NULL_CONFIG, "serve"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().expect("启动本地 rclone 服务")
    }

    fn collect_all_paths_and_bytes(
        dir: &Path,
        out_names: &mut Vec<String>,
        out_blobs: &mut Vec<Vec<u8>>,
    ) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                out_names.push(entry.file_name().to_string_lossy().to_string());
                if p.is_dir() {
                    collect_all_paths_and_bytes(&p, out_names, out_blobs);
                } else if let Ok(data) = fs::read(&p) {
                    out_blobs.push(data);
                }
            }
        }
    }

    fn assert_encrypted_dir_has_no_plaintext(
        dir: &Path,
        forbidden_names: &[&str],
        forbidden_text: &[&str],
    ) {
        let mut names = Vec::new();
        let mut blobs = Vec::new();
        collect_all_paths_and_bytes(dir, &mut names, &mut blobs);
        assert!(
            !blobs.is_empty(),
            "expected encrypted files in {}",
            dir.display()
        );
        for n in &names {
            for fnm in forbidden_names {
                assert!(!n.contains(fnm), "found plaintext name {fnm} in {n}");
            }
        }
        for b in &blobs {
            let txt = String::from_utf8_lossy(b);
            for ft in forbidden_text {
                assert!(
                    !txt.contains(ft),
                    "found plaintext content {ft} on server disk"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip() {
        let sample = br#"{"secret":"rclone-flash-test-123!"}"#;
        let encrypted = protect_bytes(sample).expect("protect failed");
        assert_ne!(encrypted, sample);
        let decrypted = unprotect_bytes(&encrypted).expect("unprotect failed");
        assert_eq!(decrypted, sample);
    }

    #[test]
    fn single_instance_blocks_second_and_wakes_primary() {
        let root = scratch_dir("single");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let woken = Arc::new(AtomicBool::new(false));
        let woken_cb = woken.clone();
        let primary = match acquire_or_signal(&root, move || {
            woken_cb.store(true, Ordering::SeqCst);
        }) {
            AcquireResult::Primary(g) => g,
            AcquireResult::SecondaryNotified => panic!("first instance must become primary"),
        };

        std::thread::sleep(std::time::Duration::from_millis(80));
        match acquire_or_signal(&root, || {}) {
            AcquireResult::SecondaryNotified => {}
            AcquireResult::Primary(_) => panic!("second instance must not become primary"),
        }

        for _ in 0..30 {
            if woken.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert!(woken.load(Ordering::SeqCst), "primary was not woken by second launch");
        drop(primary);
    }

    #[test]
    fn config_history_limit_and_import_conf() {
        let root = scratch_dir("cfg");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let mut target = CloudTarget {
            id: "t1".into(),
            name: "LocalDisk".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: r"E:\Backup\MyVault\".into(),
            sync_deletions: true,
            history_enabled: true,
            history_retention_days: 14,
            history_max_versions: 5,
            options: BTreeMap::new(),
            ..CloudTarget::default()
        };
        assert_eq!(target.sanitized_remote_dir(), "E:/Backup/MyVault");
        target.protocol = "s3".into();
        target.remote_dir = "/my-bucket/Sub\\Dir/".into();
        assert_eq!(target.sanitized_remote_dir(), "my-bucket/Sub/Dir");

        // 允许先保存托盘和默认下载目录等设置，再补齐文件夹和存储目标。
        let minimal_tray_cfg = AppConfig {
            minimize_to_tray: true,
            download_dir: r"D:\Downloads".into(),
            ..AppConfig::default()
        };
        assert!(!minimal_tray_cfg.is_ready());
        save_config(&root, &minimal_tray_cfg).unwrap();
        let reloaded_min = load_config(&root).unwrap();
        assert!(reloaded_min.minimize_to_tray);
        assert_eq!(reloaded_min.download_dir, r"D:\Downloads");

        let mut cfg = AppConfig {
            folders: vec![SyncFolder {
                id: "folder_1".into(),
                name: "测试目录".into(),
                local_dir: root.to_string_lossy().to_string(),
                remote_subdir: "test_dir".into(),
                ..Default::default()
            }],
            crypt_enabled: true,
            crypt_password: "MasterPassword#2026".into(),
            crypt_salt: "Salt#2026".into(),
            targets: vec![target],
            bisync_enabled: true,
            bisync_target_id: Some("t1".into()),
            bisync_auto: true,
            max_history_records: 2,
            debounce_seconds: 1,
            ..AppConfig::default()
        };
        assert!(cfg.is_ready());
        assert_eq!(cfg.clamped_debounce_seconds(), 3);
        save_config(&root, &cfg).unwrap();

        let loaded = load_config(&root).unwrap();
        assert_eq!(loaded.crypt_password, "MasterPassword#2026");
        assert_eq!(loaded.max_history_records, 2);

        for i in 0..4 {
            let rec = SyncRecord {
                id: format!("id_{i}"),
                summary: format!("sum_{i}"),
                ..SyncRecord::default()
            };
            let list = append_history(&root, rec, 2).unwrap();
            assert!(list.len() <= 2);
        }
        let trimmed = trim_history(&root, 1);
        assert_eq!(trimmed.len(), 1);
        assert_eq!(trimmed[0].id, "id_3");

        cfg.max_history_records = 0;
        assert_eq!(cfg.clamped_max_history(), 0);
        cfg.targets[0].history_retention_days = 0;
        assert_eq!(cfg.targets[0].clamped_retention_days(), 0);
        cfg.targets[0].history_retention_days = 9999;
        assert_eq!(cfg.targets[0].clamped_retention_days(), 3650);
        cfg.targets[0].history_max_versions = 999;
        assert_eq!(cfg.targets[0].clamped_max_versions(), 500);

        let rclone_exe = find_rclone_exe().unwrap();
        let obs = String::from_utf8(
            std::process::Command::new(&rclone_exe)
                .args(["--config", NULL_CONFIG, "obscure", "my_webdav_pw"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let conf_path = root.join("sample.conf");
        fs::write(
            &conf_path,
            format!(
                "[my_dav]\ntype = webdav\nurl = http://127.0.0.1:9999/\nuser = alice\npass = {obs}\n\n[dash_dav]\ntype = webdav\nurl = http://127.0.0.1:9998/\nuser = bob\npass = -VxoaY-8EUQY50Dunc8LzxxYE_x4QQeuMljIpA\n\n[skip_crypt]\ntype = crypt\nremote = my_dav:secret\n"
            ),
        )
        .unwrap();
        let imported = import_rclone_conf_file(&conf_path).unwrap();
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0].name, "my_dav");
        assert_eq!(imported[0].protocol, "webdav");
        assert!(imported[0].sync_deletions);
        assert!(!imported[0].history_enabled);
        assert_eq!(imported[0].opt("pass"), "my_webdav_pw");
        assert_eq!(imported[1].name, "dash_dav");
        assert_eq!(imported[1].opt("pass"), "my_webdav_pw");
    }

    #[test]
    fn providers_and_error_translation_work() {
        let providers = load_rclone_providers().expect("load_rclone_providers");
        assert!(providers.len() > 50, "expected full provider list");
        assert!(providers.iter().any(|p| p.name == "webdav"));
        assert!(providers.iter().any(|p| p.name == "s3"));
        assert!(providers.iter().any(|p| p.name == "sftp"));
        assert!(providers.iter().any(|p| p.name == "onedrive" && p.has_oauth));
        assert!(!providers.iter().any(|p| p.name == "crypt"));

        assert!(translate_error("HTTP 401 Unauthorized").contains("401"));
        assert!(translate_error("507 Insufficient Storage").contains("配额"));
        assert!(translate_error("NoSuchBucket").contains("404"));
        assert!(translate_error("dial tcp: connection refused").contains("无法连接"));
    }

    #[tokio::test]
    async fn e2e_multi_protocol_webdav_s3_sftp_local_and_bisync() {
        let rclone_exe = find_rclone_exe().expect("rclone binary must exist");
        let root = scratch_dir("multi_e2e");
        let _ = fs::remove_dir_all(&root);

        let local_src = root.join("local_src");
        let data_dir = root.join("data");
        let dav_srv_dir = root.join("srv_webdav");
        let s3_srv_dir = root.join("srv_s3");
        let sftp_srv_dir = root.join("srv_sftp");
        let local_bak_dir = root.join("dst_local");
        let restore_dir = root.join("restored");

        for d in [
            &local_src,
            &data_dir,
            &dav_srv_dir,
            &s3_srv_dir,
            &sftp_srv_dir,
            &local_bak_dir,
            &restore_dir,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(s3_srv_dir.join("testbucket")).unwrap();

        let dav_port = free_port();
        let s3_port = free_port();
        let sftp_port = free_port();
        let dav_addr = format!("127.0.0.1:{dav_port}");
        let s3_addr = format!("127.0.0.1:{s3_port}");
        let sftp_addr = format!("127.0.0.1:{sftp_port}");

        let spawn_srv = |args: Vec<String>| {
            let mut cmd = std::process::Command::new(&rclone_exe);
            cmd.args(args).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.spawn().expect("spawn rclone serve")
        };

        let dav_srv = spawn_srv(vec![
            "--config".into(),
            NULL_CONFIG.into(),
            "serve".into(),
            "webdav".into(),
            dav_srv_dir.to_string_lossy().to_string(),
            "--addr".into(),
            dav_addr.clone(),
            "--user".into(),
            "u_dav".into(),
            "--pass".into(),
            "p_dav".into(),
        ]);
        let s3_srv = spawn_srv(vec![
            "--config".into(),
            NULL_CONFIG.into(),
            "serve".into(),
            "s3".into(),
            s3_srv_dir.to_string_lossy().to_string(),
            "--addr".into(),
            s3_addr.clone(),
            "--auth-key".into(),
            "ak_test_123,sk_secret_456".into(),
        ]);
        let sftp_srv = spawn_srv(vec![
            "--config".into(),
            NULL_CONFIG.into(),
            "serve".into(),
            "sftp".into(),
            sftp_srv_dir.to_string_lossy().to_string(),
            "--addr".into(),
            sftp_addr.clone(),
            "--user".into(),
            "u_sftp".into(),
            "--pass".into(),
            "p_sftp".into(),
            "--cache-dir".into(),
            root.join("rclone-cache").to_string_lossy().into_owned(),
        ]);

        let _guard = CleanupGuard {
            children: vec![dav_srv, s3_srv, sftp_srv],
            root: root.clone(),
        };

        wait_port(&dav_addr);
        wait_port(&s3_addr);
        wait_port(&sftp_addr);

        let dav_target = CloudTarget {
            id: "dav1".into(),
            name: "WebDAV主盘".into(),
            enabled: true,
            protocol: "webdav".into(),
            remote_dir: "FlashVault".into(),
            sync_deletions: true,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 0,
            options: BTreeMap::from([
                ("url".into(), format!("http://{dav_addr}/")),
                ("vendor".into(), "other".into()),
                ("user".into(), "u_dav".into()),
                ("pass".into(), "p_dav".into()),
            ]),
            ..CloudTarget::default()
        };

        let s3_target = CloudTarget {
            id: "s3_1".into(),
            name: "S3对象存储".into(),
            enabled: true,
            protocol: "s3".into(),
            remote_dir: "testbucket/FlashVault".into(),
            sync_deletions: true,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 0,
            options: BTreeMap::from([
                ("provider".into(), "Other".into()),
                ("endpoint".into(), format!("http://{s3_addr}")),
                ("access_key_id".into(), "ak_test_123".into()),
                ("secret_access_key".into(), "sk_secret_456".into()),
            ]),
            ..CloudTarget::default()
        };

        let sftp_target = CloudTarget {
            id: "sftp1".into(),
            name: "SFTP备份".into(),
            enabled: true,
            protocol: "sftp".into(),
            remote_dir: "FlashVault".into(),
            sync_deletions: false,
            history_enabled: false,
            history_retention_days: 0,
            history_max_versions: 0,
            options: BTreeMap::from([
                ("host".into(), "127.0.0.1".into()),
                ("port".into(), sftp_port.to_string()),
                ("user".into(), "u_sftp".into()),
                ("pass".into(), "p_sftp".into()),
            ]),
            ..CloudTarget::default()
        };

        let local_target = CloudTarget {
            id: "loc1".into(),
            name: "本地备份盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: local_bak_dir.to_string_lossy().to_string(),
            sync_deletions: true,
            history_enabled: true,
            history_retention_days: 1,
            history_max_versions: 0,
            options: BTreeMap::new(),
            ..CloudTarget::default()
        };

        let cfg = AppConfig {
            folders: vec![SyncFolder {
                id: "folder_1".into(),
                name: "主目录".into(),
                local_dir: local_src.to_string_lossy().to_string(),
                remote_subdir: "main".into(),
                ..Default::default()
            }],
            crypt_enabled: true,
            crypt_password: "FlashMasterKey#2026".into(),
            crypt_salt: "FlashSalt#2026".into(),
            targets: vec![
                dav_target.clone(),
                s3_target.clone(),
                sftp_target.clone(),
                local_target.clone(),
            ],
            bisync_enabled: true,
            bisync_target_id: Some("dav1".into()),
            bisync_auto: true,
            ..AppConfig::default()
        };

        for tgt in &cfg.targets {
            let res = test_target_connection(&cfg, tgt).await;
            assert!(res.ok, "connection failed for {}: {:?}", tgt.name, res);
        }

        let secret_a = "SECRET_ACCOUNT_ALPHA_111";
        let secret_b = "SECRET_TOTP_BETA_222";
        fs::create_dir_all(local_src.join("子目录")).unwrap();
        fs::write(local_src.join("账户密码.txt"), secret_a).unwrap();
        fs::write(local_src.join("子目录").join("totp.json"), secret_b).unwrap();

        let job_ctrl = Arc::new(ActiveJobControl::default());
        let folder = cfg.folders[0].clone();

        for tgt in &cfg.targets {
            let rec = run_sync_with_progress(&cfg, &folder, tgt, "多协议实测", job_ctrl.clone(), |_| {}).await;
            assert_eq!(rec.status, "success", "{} sync failed: {:?}", tgt.name, rec);
            assert_eq!(rec.transferred_files, 2);
        }

        for srv_dir in [&dav_srv_dir, &s3_srv_dir, &sftp_srv_dir, &local_bak_dir] {
            assert_encrypted_dir_has_no_plaintext(
                srv_dir,
                &["账户密码", "totp", "子目录", "main"],
                &[secret_a, secret_b],
            );
        }

        let s3_list = list_remote_files(&cfg, &s3_target, "main").await.unwrap();
        let mut s3_paths: Vec<String> = s3_list
            .into_iter()
            .filter(|i| !i.is_dir)
            .map(|i| i.path)
            .collect();
        s3_paths.sort();
        assert_eq!(s3_paths, vec!["子目录/totp.json", "账户密码.txt"]);

        let s3_restore = restore_from_remote_with_progress(
            &cfg,
            &s3_target,
            "main",
            restore_dir.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(s3_restore.status, "success", "s3 restore failed: {:?}", s3_restore);
        assert_eq!(fs::read_to_string(restore_dir.join("账户密码.txt")).unwrap(), secret_a);
        assert_eq!(
            fs::read_to_string(restore_dir.join("子目录").join("totp.json")).unwrap(),
            secret_b
        );

        let remote_device_dir = root.join("remote_device");
        fs::create_dir_all(&remote_device_dir).unwrap();
        fs::write(remote_device_dir.join("其他电脑新增.txt"), "FROM_REMOTE_PC_777").unwrap();
        let remote_push_folder = SyncFolder {
            id: "remote_1".into(),
            name: "异地目录".into(),
            local_dir: remote_device_dir.to_string_lossy().to_string(),
            remote_subdir: "main".into(),
            ..Default::default()
        };
        let remote_push_cfg = AppConfig {
            folders: vec![remote_push_folder.clone()],
            ..cfg.clone()
        };
        let dav_copy_only = CloudTarget {
            sync_deletions: false,
            history_enabled: false,
            ..dav_target.clone()
        };
        let push_rec = run_sync_with_progress(
            &remote_push_cfg,
            &remote_push_folder,
            &dav_copy_only,
            "模拟异地写入",
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(push_rec.status, "success");

        let bi_1 = run_bisync_with_progress(
            &cfg,
            &folder,
            &dav_target,
            &data_dir,
            "首次双向对齐",
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(bi_1.status, "success", "first bisync failed: {:?}", bi_1);
        assert_eq!(
            fs::read_to_string(local_src.join("其他电脑新增.txt")).unwrap(),
            "FROM_REMOTE_PC_777"
        );
        assert!(data_dir.join("bisync").join("dav1_folder_1").is_dir());

        fs::write(local_src.join("本机新文件.txt"), "LOCAL_SECOND_ADD_888").unwrap();
        let bi_2 = run_bisync_with_progress(
            &cfg,
            &folder,
            &dav_target,
            &data_dir,
            "增量双向对齐",
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(bi_2.status, "success", "second bisync failed: {:?}", bi_2);
        let dav_listed = list_remote_files(&cfg, &dav_target, "main").await.unwrap();
        let dav_paths: Vec<String> = dav_listed
            .into_iter()
            .filter(|i| !i.is_dir)
            .map(|i| i.path)
            .collect();
        assert!(dav_paths.contains(&"本机新文件.txt".to_string()));
        assert!(dav_paths.contains(&"其他电脑新增.txt".to_string()));

        fs::remove_file(local_src.join("账户密码.txt")).unwrap();
        let arch_sync = run_sync_with_progress(&cfg, &folder, &local_target, "归档测试", job_ctrl, |_| {}).await;
        assert_eq!(arch_sync.status, "success", "archive sync failed: {:?}", arch_sync);
        let mut names_before = Vec::new();
        let mut blobs_before = Vec::new();
        collect_all_paths_and_bytes(&local_bak_dir, &mut names_before, &mut blobs_before);
        let count_before = blobs_before.len();
        assert!(count_before >= 4, "expected 3 live + 1 archived file, got {}", count_before);

        let future_now = chrono::Local::now().naive_local() + chrono::Duration::days(2);
        let pruned = prune_target_history_at(&cfg, &local_target, "main", future_now)
            .await
            .expect("prune_target_history_at failed");
        assert!(pruned >= 1, "expected at least 1 expired archive file pruned");

        let mut names_after = Vec::new();
        let mut blobs_after = Vec::new();
        collect_all_paths_and_bytes(&local_bak_dir, &mut names_after, &mut blobs_after);
        assert!(
            blobs_after.len() < count_before,
            "expected expired archive files removed: before={}, after={}",
            count_before,
            blobs_after.len()
        );
    }

    #[tokio::test]
    async fn tauri_backend_autosave_rclone_override_periodic_and_webview_args_work() {
        let root = scratch_dir("ui_state");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        // 低内存模式只追加必要的 WebView2 参数。
        let normal_args = build_webview_browser_args(false);
        assert!(normal_args.contains("msWebOOUI"));
        assert!(!normal_args.contains("--disable-gpu"));
        let low_args = build_webview_browser_args(true);
        assert!(low_args.contains("msWebOOUI"));
        assert!(low_args.contains("--disable-gpu"));
        assert!(low_args.contains("--disable-gpu-compositing"));

        // 内核探测支持随程序分发的内核，并提示错误的自定义路径。
        let found_info = probe_rclone_info("");
        assert!(found_info.found, "bundled rclone should be discovered: {:?}", found_info);
        assert!(found_info.version.is_some());
        assert!(found_info.meets_recommended);
        let missing_info = probe_rclone_info("E:\\__nonexistent_rclone_dir__\\rclone.exe");
        assert!(!missing_info.found);
        assert!(missing_info.warning.is_some());

        // 检查周期关闭、到期补漏以及失败退避策略。
        assert!(!is_periodic_sync_due(10_000, 0, 0));
        assert!(!is_periodic_sync_due(1_000, 950, 1));
        assert!(is_periodic_sync_due(1_000, 900, 1));
        assert_eq!(compute_periodic_backoff_secs(1, true), 600);
        assert_eq!(compute_periodic_backoff_secs(2, true), 1200);
        assert_eq!(compute_periodic_backoff_secs(5, true), 1800);
        assert_eq!(compute_periodic_backoff_secs(1, false), 120);
        assert_eq!(compute_periodic_backoff_secs(4, false), 1800);

        // 尚未选择文件夹和目标也可以自动保存设置。
        let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
        let coord = SyncCoordinator::new(root.clone(), AppConfig::default(), tx);
        let mut partial = AppConfig::default();
        partial.minimize_to_tray = true;
        partial.webview_low_memory = true;
        partial.sync_interval_minutes = 45;
        partial.theme = "dark".into();
        let (saved_cfg, _) = coord.persist_settings(partial).await.unwrap();
        assert!(saved_cfg.minimize_to_tray);
        assert!(saved_cfg.webview_low_memory);
        assert_eq!(saved_cfg.sync_interval_minutes, 45);
        assert!(saved_cfg.last_sync_epoch_secs > 0);
        let reloaded = load_config(&root).unwrap();
        assert!(reloaded.minimize_to_tray);
        assert!(reloaded.webview_low_memory);
        assert_eq!(reloaded.theme, "dark");

        // 验证同步历史的追加和清空。
        let _ = append_history(
            &root,
            SyncRecord {
                id: "h1".into(),
                timestamp: "2026-11-18 01:00:00".into(),
                target_name: "Demo".into(),
                trigger: "测试".into(),
                mode: "镜像".into(),
                status: "success".into(),
                summary: "ok".into(),
                ..Default::default()
            },
            50,
        )
        .unwrap();
        assert_eq!(coord.load_initial_sync().1.len(), 1);
        let cleared = coord.clear_sync_history().unwrap();
        assert!(cleared.is_empty());
        assert!(coord.load_initial_sync().1.is_empty());

        // 无可执行的同步任务时，仍需通知界面退出等待状态。
        let mut ready_cfg = saved_cfg;
        ready_cfg.folders = vec![SyncFolder {
            id: "folder_ready".into(),
            name: "Ready".into(),
            local_dir: root.to_string_lossy().to_string(),
            remote_subdir: "ready".into(),
            ..Default::default()
        }];
        ready_cfg.crypt_enabled = false;
        ready_cfg.targets.push(CloudTarget {
            id: "loc1".into(),
            name: "Local".into(),
            enabled: false,
            protocol: "local".into(),
            remote_dir: root.to_string_lossy().to_string(),
            options: BTreeMap::new(),
            ..CloudTarget::default()
        });
        ready_cfg.bisync_target_id = Some("loc1".into());
        ready_cfg.bisync_enabled = true;
        ready_cfg.bisync_auto = false;
        ready_cfg.last_sync_epoch_secs = now_epoch_secs();
        let _ = coord.persist_settings(ready_cfg).await.unwrap();
        coord.spawn_batch_sync("手动测试".into(), None, None, false);
        let mut saw_idle = false;
        while let Some(ev) = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .ok()
            .flatten()
        {
            if matches!(ev, EngineEvent::SyncIdle) {
                saw_idle = true;
                break;
            }
        }
        assert!(saw_idle, "SyncIdle must fire when no enabled target is queued");
        coord.flush_and_shutdown_blocking(None);
    }

    #[test]
    fn normalization_isolates_all_folder_remotes() {
        let root = scratch_dir("normalize_folders");
        let single = normalize_config(AppConfig {
            crypt_enabled: false,
            targets: vec![CloudTarget {
                id: "kept".into(),
                protocol: "local".into(),
                remote_dir: root.join("bak").display().to_string(),
                ..Default::default()
            }],
            folders: vec![SyncFolder {
                local_dir: root.join("Obsidian").display().to_string(),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(single.folders.len(), 1);
        assert_eq!(single.folders[0].id, "folder_1");
        assert_eq!(single.folders[0].name, "Obsidian");
        assert_eq!(single.folders[0].remote_subdir, "Obsidian");
        assert!(single.is_ready());

        let cfg = normalize_config(AppConfig {
            targets: vec![CloudTarget { id: "kept".into(), ..Default::default() }],
            folders: vec![
                SyncFolder { id: "shared".into(), name: "Notes".into(), local_dir: root.join("notes").display().to_string(), ..Default::default() },
                SyncFolder { id: "shared".into(), remote_subdir: " .No/tes. ".into(), target_ids: vec!["kept".into(), "missing".into(), "kept".into()], ..Default::default() },
                SyncFolder { remote_subdir: "NOTES".into(), ..Default::default() },
                SyncFolder { remote_subdir: "Notes-2".into(), ..Default::default() },
                SyncFolder { id: "fallback".into(), name: "**".into(), local_dir: root.join("Apps").display().to_string(), remote_subdir: "..".into(), target_ids: vec!["removed".into()], ..Default::default() },
            ],
            ..Default::default()
        });
        let names: Vec<_> = cfg.folders.iter().map(|folder| folder.remote_subdir.as_str()).collect();
        assert_eq!(names, ["Notes-3", "Notes", "NOTES-4", "Notes-2", "Apps"]);
        assert_ne!(cfg.folders[0].id, cfg.folders[1].id);
        assert_eq!(cfg.folders[1].target_ids, ["kept"]);
        assert!(!cfg.folders[4].enabled);
        assert_eq!(normalize_config(cfg.clone()).folders, cfg.folders);
    }

    #[tokio::test]
    async fn encrypted_webdav_folders_are_isolated_routed_and_restorable() {
        let rclone_exe = find_rclone_exe().unwrap();
        let root = scratch_dir("webdav_folders");
        let mut guard = CleanupGuard { root: root.clone(), children: vec![] };
        let remote = root.join("webdav");
        let notes = root.join("notes");
        let app = root.join("app");
        let restore = root.join("restored");
        for dir in [&remote, &notes, &app, &restore] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(notes.join("notes.txt"), "FIRST_FOLDER_PLAINTEXT").unwrap();
        fs::write(app.join("app.txt"), "SECOND_FOLDER_PLAINTEXT").unwrap();
        let address = format!("127.0.0.1:{}", free_port());
        guard.children.push(spawn_rclone_server(&rclone_exe, &[
            "webdav", remote.to_str().unwrap(), "--addr", &address,
        ]));
        wait_port(&address);
        let primary = CloudTarget {
            id: "primary".into(),
            name: "主备份".into(),
            remote_dir: "primary".into(),
            options: BTreeMap::from([("url".into(), format!("http://{address}"))]),
            ..Default::default()
        };
        let secondary = CloudTarget {
            id: "secondary".into(),
            name: "副备份".into(),
            remote_dir: "secondary".into(),
            ..primary.clone()
        };
        let cfg = normalize_config(AppConfig {
            crypt_password: "local-test-key-one".into(),
            watch_enabled: false,
            folders: vec![
                SyncFolder { name: "笔记".into(), local_dir: notes.display().to_string(), remote_subdir: "Notes".into(), ..Default::default() },
                SyncFolder { name: "应用".into(), local_dir: app.display().to_string(), remote_subdir: "App".into(), target_ids: vec![primary.id.clone()], ..Default::default() },
            ],
            targets: vec![primary.clone(), secondary.clone()],
            ..Default::default()
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let coord = SyncCoordinator::new(root.join("data"), cfg.clone(), tx);
        coord.spawn_batch_sync("多目录实测".into(), None, None, false);
        let records = tokio::time::timeout(std::time::Duration::from_secs(90), async {
            let mut records = Vec::new();
            loop {
                match rx.recv().await.unwrap() {
                    EngineEvent::SyncFinished { record, all_done, .. } => {
                        records.push(record);
                        if all_done { break records; }
                    }
                    EngineEvent::SyncIdle => panic!("多目录同步没有任务"),
                    _ => {}
                }
            }
        }).await.unwrap();
        coord.shutdown();
        assert_eq!(records.iter().map(|record| record.target_name.as_str()).collect::<Vec<_>>(),
            ["笔记 → 主备份", "笔记 → 副备份", "应用 → 主备份"]);
        assert!(records.iter().all(|record| record.status == "success"), "{records:#?}");
        assert_encrypted_dir_has_no_plaintext(&remote, &["notes.txt", "app.txt", "Notes", "App"],
            &["FIRST_FOLDER_PLAINTEXT", "SECOND_FOLDER_PLAINTEXT"]);

        for (target, subdir, expected) in [
            (&primary, "", vec!["App/app.txt", "Notes/notes.txt"]),
            (&primary, "App", vec!["app.txt"]),
            (&secondary, "", vec!["Notes/notes.txt"]),
        ] {
            let items = list_remote_files(&cfg, target, subdir).await.unwrap();
            let mut files: Vec<_> = items.iter().filter(|item| !item.is_dir).map(|item| item.path.as_str()).collect();
            files.sort_unstable();
            assert_eq!(files, expected);
        }
        let record = restore_from_remote_with_progress(&cfg, &primary, "App", restore.to_str().unwrap(),
            Arc::new(ActiveJobControl::default()), |_| {}).await;
        assert_eq!(record.status, "success", "{record:?}");
        assert_eq!(fs::read_to_string(restore.join("app.txt")).unwrap(), "SECOND_FOLDER_PLAINTEXT");
        assert_eq!(fs::read_dir(&restore).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn watcher_reports_only_changed_nested_folder_with_partial_failure() {
        let root = scratch_dir("multi_watch");
        let outer = root.join("a");
        let inner = outer.join("b");
        fs::create_dir_all(&inner).unwrap();
        let _guard = CleanupGuard { root: root.clone(), children: vec![] };
        let (state_tx, mut state_rx) = mpsc::unbounded_channel();
        let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel();
        let watcher = WatcherController::start(move |event| { let _ = state_tx.send(event); },
            move |ids| { let _ = trigger_tx.send(ids); });
        watcher.update_config([
            ("a", "A", outer),
            ("b", "B", inner.clone()),
            ("missing", "缺失", root.join("missing")),
        ].into_iter().map(|(id, name, dir)| WatchedFolder {
            id: id.into(),
            name: name.into(),
            local_dir: dir.display().to_string(),
            filter_mode: FolderFilterMode::All,
            filter_rules: vec![],
        }).collect(), true, 3);
        let timeout = std::time::Duration::from_secs(10);
        let initial = tokio::time::timeout(timeout, state_rx.recv()).await.unwrap().unwrap();
        assert_eq!(initial.status, "idle");
        assert!(initial.error.unwrap().contains("missing"));
        fs::write(inner.join("changed.txt"), "B").unwrap();
        let counting = tokio::time::timeout(timeout, state_rx.recv()).await.unwrap().unwrap();
        assert_eq!(counting.status, "counting");
        assert_eq!(counting.last_file.as_deref(), Some("[B] changed.txt"));
        assert_eq!(tokio::time::timeout(timeout, trigger_rx.recv()).await.unwrap().unwrap(), ["b"]);
        watcher.shutdown();
    }

    #[test]
    fn backup_package_crypto_roundtrip_and_tamper_rejection() {
        let root = scratch_dir("pkg_crypto");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let cfg = AppConfig {
            rclone_path: r"C:\OldMachine\rclone.exe".into(),
            last_sync_epoch_secs: 1_700_000_000,
            crypt_enabled: true,
            crypt_password: "CloudMasterPassword#1".into(),
            crypt_salt: "CloudSalt#1".into(),
            targets: vec![
                CloudTarget {
                    id: "t1".into(),
                    name: "CloudWebDAV".into(),
                    enabled: true,
                    protocol: "webdav".into(),
                    remote_dir: "RcloneFlash".into(),
                    sync_deletions: true,
                    history_enabled: true,
                    history_retention_days: 15,
                    history_max_versions: 3,
                    options: BTreeMap::from([
                        ("url".into(), "https://dav.example.com/dav/".into()),
                        ("user".into(), "alice".into()),
                        ("pass".into(), "app-secret".into()),
                    ]),
                    ..CloudTarget::default()
                },
                CloudTarget {
                    id: "t2".into(),
                    name: "USBDrive".into(),
                    enabled: true,
                    protocol: "local".into(),
                    remote_dir: r"F:\OldDrive\Backup".into(),
                    sync_deletions: false,
                    history_enabled: false,
                    history_retention_days: 0,
                    history_max_versions: 0,
                    options: BTreeMap::new(),
                    ..CloudTarget::default()
                },
            ],
            folders: vec![
                SyncFolder {
                    id: "folder_1".into(),
                    name: "Notes".into(),
                    local_dir: r"D:\OldPC\Notes".into(),
                    remote_subdir: "Notes".into(),
                    enabled: true,
                    target_ids: vec!["t1".into()],
                    ..SyncFolder::default()
                },
                SyncFolder {
                    id: "folder_2".into(),
                    name: "Photos".into(),
                    local_dir: r"D:\OldPC\Photos".into(),
                    remote_subdir: "Photos".into(),
                    enabled: true,
                    target_ids: vec![],
                    ..SyncFolder::default()
                },
            ],
            bisync_enabled: true,
            bisync_target_id: Some("t1".into()),
            bisync_auto: true,
            debounce_seconds: 15,
            sync_interval_minutes: 30,
            theme: "dark".into(),
            ..AppConfig::default()
        };

        // 1. 弱口令与非法口令拦截（下限 6 位：5 位拒绝，6 位允许）
        let weak_req = ExportRequest {
            path: root.join("weak.rfcfg").display().to_string(),
            passphrase: "12345".into(),
            include_crypt: true,
            target_ids: vec!["t1".into()],
            folder_ids: vec![],
            include_preferences: false,
            include_bisync: false,
            include_local_paths: true,
        };
        assert!(export_config_to_file(&cfg, &weak_req).is_err());

        let six_char_path = root.join("six.rfcfg");
        let six_req = ExportRequest {
            path: six_char_path.display().to_string(),
            passphrase: "abc123".into(),
            ..weak_req.clone()
        };
        assert!(export_config_to_file(&cfg, &six_req).is_ok());
        assert!(read_and_open_backup_file(&six_char_path, "abc123").is_ok());

        let blank_req = ExportRequest {
            passphrase: "        ".into(),
            ..weak_req.clone()
        };
        assert!(export_config_to_file(&cfg, &blank_req).is_err());

        let ctrl_req = ExportRequest {
            passphrase: "validpass\n123".into(),
            ..weak_req.clone()
        };
        assert!(export_config_to_file(&cfg, &ctrl_req).is_err());

        // 2. 选择性导出 + 不保留本地路径 + 保留首尾空格的精确口令
        let pkg_path = root.join("selective.rfcfg");
        let passphrase = "  My Transfer Passphrase 2026!  ";
        let req = ExportRequest {
            path: pkg_path.display().to_string(),
            passphrase: passphrase.into(),
            include_crypt: true,
            target_ids: vec!["t1".into(), "t2".into()],
            folder_ids: vec!["folder_1".into()],
            include_preferences: true,
            include_bisync: true,
            include_local_paths: false,
        };
        let summary = export_config_to_file(&cfg, &req).expect("export failed");
        assert_eq!(summary.target_count, 2);
        assert_eq!(summary.folder_count, 1);
        assert!(summary.included_crypt);
        assert!(summary.included_preferences);
        assert!(summary.included_bisync);

        // 校验文件里不含明文密码或路径
        let raw_bytes = fs::read(&pkg_path).unwrap();
        let raw_text = String::from_utf8_lossy(&raw_bytes);
        assert!(!raw_text.contains("CloudMasterPassword"));
        assert!(!raw_text.contains("app-secret"));
        assert!(!raw_text.contains("OldMachine"));

        // 3. 正确口令解包，验证选择性过滤和去路径效果
        let opened = read_and_open_backup_file(&pkg_path, passphrase).expect("decrypt failed");
        assert!(opened.source_crypt_enabled);
        assert!(!opened.include_local_paths);
        assert_eq!(opened.crypt.as_ref().unwrap().password, "CloudMasterPassword#1");
        let targets = opened.targets.as_ref().unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets.iter().find(|t| t.id == "t2").unwrap().remote_dir, "");
        let folders = opened.folders.as_ref().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].local_dir, "");
        assert_eq!(folders[0].target_scope, TargetScope::Selected(vec!["t1".into()]));
        assert_eq!(opened.bisync.as_ref().unwrap().target_id.as_deref(), Some("t1"));

        // 4. 去掉首尾空格的口令必须失败，防止静默 trim
        let err_trim = read_and_open_backup_file(&pkg_path, passphrase.trim()).unwrap_err();
        assert_eq!(err_trim, "口令错误或配置包已损坏");

        // 5. 篡改密文与篡改头部 AAD（nonce_b64）必须失败
        let mut env_json: serde_json::Value = serde_json::from_slice(&raw_bytes).unwrap();
        let ct = env_json["ciphertext_b64"].as_str().unwrap().to_string();
        let mut ct_chars: Vec<char> = ct.chars().collect();
        ct_chars[4] = if ct_chars[4] == 'A' { 'B' } else { 'A' };
        env_json["ciphertext_b64"] = serde_json::Value::String(ct_chars.into_iter().collect());
        let tampered_ct = serde_json::to_vec(&env_json).unwrap();
        assert_eq!(
            open_backup_bytes(&tampered_ct, passphrase).unwrap_err(),
            "口令错误或配置包已损坏"
        );

        let mut env_json2: serde_json::Value = serde_json::from_slice(&raw_bytes).unwrap();
        let nonce_b64 = env_json2["nonce_b64"].as_str().unwrap().to_string();
        let mut n_chars: Vec<char> = nonce_b64.chars().collect();
        n_chars[2] = if n_chars[2] == 'A' { 'B' } else { 'A' };
        env_json2["nonce_b64"] = serde_json::Value::String(n_chars.into_iter().collect());
        let tampered_aad = serde_json::to_vec(&env_json2).unwrap();
        assert!(open_backup_bytes(&tampered_aad, passphrase).is_err());

        // 6. 超过 2 MiB 的恶意大文件必须直接拒绝
        let huge = vec![b' '; MAX_PACKAGE_BYTES + 16];
        assert!(open_backup_bytes(&huge, passphrase).unwrap_err().contains("2 MB"));

        // 7. 确认 build_backup_payload + seal_backup_payload 一致性
        let p = build_backup_payload(&cfg, &req).unwrap();
        let sealed = seal_backup_payload(&p, passphrase).unwrap();
        assert!(open_backup_bytes(&sealed, passphrase).is_ok());
    }

    #[test]
    fn backup_import_merge_overwrite_and_safety_rules() {
        let root = scratch_dir("pkg_merge");
        let _ = fs::remove_dir_all(&root);
        let host_dir = root.join("host_notes");
        let empty_dir = root.join("new_empty");
        let nonempty_dir = root.join("new_nonempty");
        let local_tgt_dir = root.join("local_backup_target");
        let file_not_dir = root.join("plain.txt");
        fs::create_dir_all(&host_dir).unwrap();
        fs::create_dir_all(&empty_dir).unwrap();
        fs::create_dir_all(&nonempty_dir).unwrap();
        fs::create_dir_all(&local_tgt_dir).unwrap();
        fs::write(host_dir.join("h.txt"), "host").unwrap();
        fs::write(nonempty_dir.join("n.txt"), "nonempty").unwrap();
        fs::write(&file_not_dir, "not a dir").unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        // 1. 目录探测状态全覆盖（含 UNC 不自动探测 & 设备路径拒绝）
        assert_eq!(probe_directory("", false).status, DirProbeStatus::Unset);
        assert_eq!(probe_directory(r"\\evil-server\share", false).status, DirProbeStatus::NeedsConfirm);
        assert_eq!(probe_directory(r"\\.\C:\Windows", true).status, DirProbeStatus::Invalid);
        assert_eq!(probe_directory("relative/dir", true).status, DirProbeStatus::Invalid);
        assert_eq!(probe_directory(&root.join("missing").display().to_string(), true).status, DirProbeStatus::NotFound);
        assert_eq!(probe_directory(&file_not_dir.display().to_string(), true).status, DirProbeStatus::NotDirectory);
        assert_eq!(probe_directory(&empty_dir.display().to_string(), true).status, DirProbeStatus::Empty);
        assert_eq!(probe_directory(&nonempty_dir.display().to_string(), true).status, DirProbeStatus::NonEmpty);

        // 准备当前本机配置（含 t1 和 Notes，与包内故意撞 ID 和 subdir）
        let current = AppConfig {
            rclone_path: r"E:\Custom\rclone.exe".into(),
            download_dir: r"D:\MyDownloads".into(),
            last_sync_epoch_secs: 1_700_000_123,
            crypt_enabled: true,
            crypt_password: "HostPassword#1".into(),
            crypt_salt: "HostSalt#1".into(),
            targets: vec![CloudTarget {
                id: "t1".into(),
                name: "HostWebDAV".into(),
                enabled: true,
                protocol: "webdav".into(),
                remote_dir: "HostRoot".into(),
                options: BTreeMap::from([("url".into(), "https://host.example/dav".into())]),
                ..CloudTarget::default()
            }],
            folders: vec![SyncFolder {
                id: "folder_1".into(),
                name: "本机笔记".into(),
                local_dir: host_dir.display().to_string(),
                remote_subdir: "Notes".into(),
                enabled: true,
                target_ids: vec![],
                ..SyncFolder::default()
            }],
            bisync_enabled: true,
            bisync_target_id: Some("t1".into()),
            bisync_auto: true,
            ..AppConfig::default()
        };

        // 准备导出包源配置
        let source_cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "PkgPassword#2".into(),
            crypt_salt: "PkgSalt#2".into(),
            targets: vec![
                CloudTarget {
                    id: "t1".into(),
                    name: "PkgWebDAV".into(),
                    enabled: true,
                    protocol: "webdav".into(),
                    remote_dir: "PkgRoot".into(),
                    options: BTreeMap::from([("url".into(), "https://pkg.example/dav".into())]),
                    ..CloudTarget::default()
                },
                CloudTarget {
                    id: "t_local".into(),
                    name: "PkgUSB".into(),
                    enabled: true,
                    protocol: "local".into(),
                    remote_dir: local_tgt_dir.display().to_string(),
                    sync_deletions: false,
                    options: BTreeMap::new(),
                    ..CloudTarget::default()
                },
            ],
            folders: vec![
                SyncFolder {
                    id: "folder_1".into(),
                    name: "包内笔记".into(),
                    local_dir: empty_dir.display().to_string(),
                    remote_subdir: "notes".into(), // 大小写不同，与本机 Notes 冲突！
                    enabled: true,
                    target_ids: vec!["t1".into()],
                    ..SyncFolder::default()
                },
                SyncFolder {
                    id: "folder_2".into(),
                    name: "包内全部目录".into(),
                    local_dir: nonempty_dir.display().to_string(),
                    remote_subdir: "AllScope".into(),
                    enabled: true,
                    target_ids: vec![], // TargetScope::All
                    ..SyncFolder::default()
                },
            ],
            bisync_enabled: true,
            bisync_target_id: Some("t1".into()),
            bisync_auto: true,
            theme: "dark".into(),
            ..AppConfig::default()
        };

        let payload = build_backup_payload(
            &source_cfg,
            &ExportRequest {
                path: String::new(),
                passphrase: String::new(),
                include_crypt: true,
                target_ids: vec!["t1".into(), "t_local".into()],
                folder_ids: vec!["folder_1".into(), "folder_2".into()],
                include_preferences: true,
                include_bisync: true,
                include_local_paths: true,
            },
        )
        .unwrap();

        // 预览检测：crypt 差异标记 & subdir 冲突标记
        let preview = build_import_preview("sid1".into(), &payload, &current);
        assert!(preview.crypt.as_ref().unwrap().differs_from_current);
        assert!(preview.crypt.as_ref().unwrap().current_has_targets);
        assert_eq!(preview.folders[0].subdir_conflict_with.as_deref(), Some("本机笔记"));

        // 2. Merge 下 remote_subdir 撞名（大小写不敏感）必须报错阻止
        let dup_subdir_req = ApplyImportRequest {
            session_id: "sid1".into(),
            mode: ImportMode::Merge,
            import_crypt: false,
            targets: vec![ImportTargetChoice {
                id: "t1".into(),
                remote_dir_override: None,
            }],
            folders: vec![ImportFolderChoice {
                id: "folder_1".into(),
                local_dir: empty_dir.display().to_string(),
                remote_subdir: "notes".into(),
            }],
            import_preferences: false,
            import_bisync: false,
            pause_empty_folders: true,
        };
        assert!(build_imported_config(&current, &payload, &dup_subdir_req)
            .err()
            .unwrap()
            .contains("重名"));

        // 3. Selected 文件夹缺少所有指定目标时必须报错，禁止退化成 []
        let missing_target_req = ApplyImportRequest {
            targets: vec![],
            folders: vec![ImportFolderChoice {
                id: "folder_1".into(),
                local_dir: empty_dir.display().to_string(),
                remote_subdir: "Notes-PC2".into(),
            }],
            ..dup_subdir_req.clone()
        };
        assert!(build_imported_config(&current, &payload, &missing_target_req)
            .err()
            .unwrap()
            .contains("存储目标均未勾选"));

        // 4. 源目录与本地目标路径重叠必须报错阻止
        let overlap_req = ApplyImportRequest {
            targets: vec![
                ImportTargetChoice {
                    id: "t1".into(),
                    remote_dir_override: None,
                },
                ImportTargetChoice {
                    id: "t_local".into(),
                    remote_dir_override: Some(nonempty_dir.display().to_string()),
                },
            ],
            folders: vec![ImportFolderChoice {
                id: "folder_2".into(),
                local_dir: nonempty_dir.display().to_string(),
                remote_subdir: "AllScope".into(),
            }],
            ..dup_subdir_req.clone()
        };
        assert!(build_imported_config(&current, &payload, &overlap_req)
            .err()
            .unwrap()
            .contains("重叠"));

        // 5. 正常 Merge：全新 ID + 引用重写 + AllScope 限定到新导入目标 + 空目录暂停 + 本机 bisync 不受影响
        let merge_ok_req = ApplyImportRequest {
            session_id: "sid1".into(),
            mode: ImportMode::Merge,
            import_crypt: false,
            targets: vec![ImportTargetChoice {
                id: "t1".into(),
                remote_dir_override: None,
            }],
            folders: vec![
                ImportFolderChoice {
                    id: "folder_1".into(),
                    local_dir: empty_dir.display().to_string(),
                    remote_subdir: "Notes-PC2".into(),
                },
                ImportFolderChoice {
                    id: "folder_2".into(),
                    local_dir: nonempty_dir.display().to_string(),
                    remote_subdir: "AllScope".into(),
                },
            ],
            import_preferences: false,
            import_bisync: true, // Merge 下忽略，保留本机 bisync
            pause_empty_folders: true,
        };
        let merged = build_imported_config(&current, &payload, &merge_ok_req).expect("merge failed");
        assert_eq!(merged.summary.imported_targets, 1);
        assert_eq!(merged.summary.imported_folders, 2);
        assert_eq!(merged.summary.paused_empty_folders, 1);
        assert_eq!(merged.config.crypt_password, "HostPassword#1");
        assert_eq!(merged.config.targets.len(), 2);
        let new_tgt = merged.config.targets.iter().find(|t| t.name == "PkgWebDAV").unwrap();
        assert_ne!(new_tgt.id, "t1");
        // 本机原全局 bisync 自动迁移到本机文件夹且保持绑定 t1
        let host_f = merged.config.folders.iter().find(|f| f.id == "folder_1").unwrap();
        assert_eq!(host_f.sync_direction, FolderSyncDirection::Bisync);
        assert_eq!(host_f.bisync_target_id.as_deref(), Some("t1"));
        assert!(!merged.config.bisync_enabled);
        // 空目录文件夹被自动暂停且 target_ids 重写为新 ID
        let f_empty = merged.config.folders.iter().find(|f| f.remote_subdir == "Notes-PC2").unwrap();
        assert!(!f_empty.enabled);
        assert_ne!(f_empty.id, "folder_1");
        assert_eq!(f_empty.target_ids, vec![new_tgt.id.clone()]);
        // 非空 AllScope 文件夹保持启用，且在 Merge 下限定到本次新导入目标（不污染本机旧目标）
        let f_all = merged.config.folders.iter().find(|f| f.remote_subdir == "AllScope").unwrap();
        assert!(f_all.enabled);
        assert_eq!(f_all.target_ids, vec![new_tgt.id.clone()]);

        // 6. Overwrite 模式：保留本机 rclone_path、清零 last_sync、全新 ID、bisync 预选但开关关闭
        let overwrite_req = ApplyImportRequest {
            session_id: "sid1".into(),
            mode: ImportMode::Overwrite,
            import_crypt: true,
            targets: vec![ImportTargetChoice {
                id: "t1".into(),
                remote_dir_override: None,
            }],
            folders: vec![ImportFolderChoice {
                id: "folder_2".into(),
                local_dir: nonempty_dir.display().to_string(),
                remote_subdir: "AllScope".into(),
            }],
            import_preferences: true,
            import_bisync: true,
            pause_empty_folders: true,
        };
        let ov = build_imported_config(&current, &payload, &overwrite_req).expect("overwrite failed");
        assert_eq!(ov.config.rclone_path, r"E:\Custom\rclone.exe");
        assert_eq!(ov.config.download_dir, r"D:\MyDownloads");
        assert_eq!(ov.config.last_sync_epoch_secs, 0);
        assert_eq!(ov.config.crypt_password, "PkgPassword#2");
        assert_eq!(ov.config.theme, "dark");
        assert_eq!(ov.config.targets.len(), 1);
        assert_ne!(ov.config.targets[0].id, "t1");
        assert_eq!(ov.config.folders.len(), 1);
        assert!(ov.config.folders[0].target_ids.is_empty());
        assert!(ov.summary.bisync_preselected);
        assert_eq!(ov.config.folders[0].sync_direction, FolderSyncDirection::Bisync);
        assert_eq!(
            ov.config.folders[0].bisync_target_id.as_deref(),
            Some(ov.config.targets[0].id.as_str())
        );
        assert!(!ov.config.folders[0].enabled);
    }

    #[tokio::test]
    async fn backup_import_respects_sync_lock_and_preserves_history() {
        let root = scratch_dir("pkg_coord");
        let _ = fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        let work_dir = root.join("work");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(work_dir.join("a.txt"), "hello").unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        for i in 0..3 {
            let rec = SyncRecord {
                id: format!("rec_{i}"),
                summary: format!("sum_{i}"),
                ..SyncRecord::default()
            };
            append_history(&data_dir, rec, 50).unwrap();
        }

        let (tx, _rx) = mpsc::unbounded_channel();
        let coord = SyncCoordinator::new(data_dir.clone(), AppConfig::default(), tx);
        let src_cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "Pass#12345678".into(),
            max_history_records: 1,
            sync_interval_minutes: 5,
            targets: vec![CloudTarget {
                id: "t1".into(),
                name: "Demo".into(),
                enabled: true,
                protocol: "webdav".into(),
                remote_dir: "RcloneFlash".into(),
                options: BTreeMap::from([("url".into(), "https://demo.example/dav".into())]),
                ..CloudTarget::default()
            }],
            folders: vec![SyncFolder {
                id: "f1".into(),
                name: "Work".into(),
                local_dir: work_dir.display().to_string(),
                remote_subdir: "Work".into(),
                enabled: true,
                target_ids: vec![],
                ..SyncFolder::default()
            }],
            ..AppConfig::default()
        };
        let payload = build_backup_payload(
            &src_cfg,
            &ExportRequest {
                path: String::new(),
                passphrase: String::new(),
                include_crypt: true,
                target_ids: vec!["t1".into()],
                folder_ids: vec!["f1".into()],
                include_preferences: true,
                include_bisync: false,
                include_local_paths: true,
            },
        )
        .unwrap();
        let req = ApplyImportRequest {
            session_id: "s1".into(),
            mode: ImportMode::Overwrite,
            import_crypt: true,
            targets: vec![ImportTargetChoice {
                id: "t1".into(),
                remote_dir_override: None,
            }],
            folders: vec![ImportFolderChoice {
                id: "f1".into(),
                local_dir: work_dir.display().to_string(),
                remote_subdir: "Work".into(),
            }],
            import_preferences: true,
            import_bisync: false,
            pause_empty_folders: true,
        };

        // 1. 持有 sync_lock 时导入必须立即被拦下
        let held = coord.sync_lock.lock().await;
        let busy_err = coord.apply_imported_config(&payload, &req).await.unwrap_err();
        assert!(busy_err.contains("正在执行同步或还原"));
        drop(held);

        // 2. 空闲时导入成功，刷新定时基线、增加配置代次、且不截断已有历史记录
        let gen_before = coord.config_generation.load(Ordering::SeqCst);
        let (saved, summary, hist) = coord.apply_imported_config(&payload, &req).await.unwrap();
        assert_eq!(summary.imported_targets, 1);
        assert_eq!(summary.imported_folders, 1);
        assert_eq!(hist.len(), 3, "导入配置不应截断本机已有历史记录");
        assert!(coord.config_generation.load(Ordering::SeqCst) > gen_before);
        let baseline = coord.periodic_baseline_epoch.load(Ordering::SeqCst);
        assert!(baseline > 0);
        assert!(!is_periodic_sync_due(now_epoch_secs(), saved.last_sync_epoch_secs.max(baseline), 5));

        // 3. 原子保存的配置从磁盘重新加载一致
        let reloaded = load_config(&data_dir).unwrap();
        assert_eq!(reloaded.crypt_password, "Pass#12345678");
        assert_eq!(reloaded.folders.len(), 1);
        coord.shutdown();
    }

    #[test]
    fn history_pruning_by_archive_timestamp_and_max_versions() {
        let now = chrono::NaiveDateTime::parse_from_str("2026-12-02_120000", "%Y-%m-%d_%H%M%S").unwrap();
        let paths = vec![
            "2026-10-01_090000/docs/a.txt".to_string(), // 超过 30 天（按归档时间过期）
            "2026-11-28_100000/docs/a.txt".to_string(), // 未过期，第 3 新
            "2026-11-30_100000/docs/a.txt".to_string(), // 未过期，第 2 新
            "2026-12-02_110000/docs/a.txt".to_string(), // 未过期，最新
            "2026-12-02_110000/docs/b.txt".to_string(), // 仅 1 个版本
        ];

        // 仅按天数（30天）：只删 10-01，保留 11-28 / 11-30 / 12-02
        let by_days = select_expired_history_paths(&paths, now, 30, 0);
        assert_eq!(by_days, vec!["2026-10-01_090000/docs/a.txt"]);

        // 天数（30天）+ 单文件上限（2版）：删 10-01（过期）和 11-28（超第2版），保留 12-02、11-30 以及 b.txt
        let by_both = select_expired_history_paths(&paths, now, 30, 2);
        assert_eq!(
            by_both,
            vec![
                "2026-10-01_090000/docs/a.txt",
                "2026-11-28_100000/docs/a.txt",
            ]
        );

        // 均为 0（无上限）：一个都不删
        assert!(select_expired_history_paths(&paths, now, 0, 0).is_empty());
    }

    #[tokio::test]
    async fn cloud_storage_browser_upload_mkdir_selective_download_and_recycle_delete() {
        let root = scratch_dir("cloud_storage");
        let _ = fs::remove_dir_all(&root);
        let remote_disk = root.join("remote_disk");
        let up_dir = root.join("upload_src");
        let up_sub = up_dir.join("Album");
        let dl_partial = root.join("dl_partial");
        let dl_recycle = root.join("dl_recycle");
        let copy_src = root.join("copy_src");
        for d in [&remote_disk, &up_dir, &up_sub, &dl_partial, &dl_recycle, &copy_src] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        fs::write(up_dir.join("doc1.txt"), "DOC_ONE_V1").unwrap();
        fs::write(up_dir.join("doc2.txt"), "DOC_TWO_KEEP").unwrap();
        fs::write(up_sub.join("pic.txt"), "ALBUM_PIC_SECRET").unwrap();

        // 0 个同步文件夹，纯当加密独立仓库使用
        let target = CloudTarget {
            id: "store1".into(),
            name: "加密本地仓库".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: false,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 2,
            options: BTreeMap::new(),
            ..CloudTarget::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "StorageVaultKey#2026".into(),
            crypt_salt: "StorageSalt#2026".into(),
            targets: vec![target.clone()],
            ..AppConfig::default()
        };

        // 1. 初始仓库为空且不报错
        assert!(browse_cloud_dir(&cfg, &target, CloudArea::Storage, "").await.unwrap().is_empty());

        // 2. 新建文件夹 + 上传 2 个文件和 1 个文件夹
        create_storage_dir(&cfg, &target, "", "Work").await.unwrap();
        let job_ctrl = Arc::new(ActiveJobControl::default());
        let up_rec = upload_to_storage_with_progress(
            &cfg,
            &target,
            "Work",
            &[
                up_dir.join("doc1.txt").display().to_string(),
                up_dir.join("doc2.txt").display().to_string(),
                up_sub.display().to_string(),
            ],
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(up_rec.status, "success", "{up_rec:?}");
        assert_eq!(up_rec.transferred_files, 3);

        // 校验云端底层完全加密无明文
        assert_encrypted_dir_has_no_plaintext(
            &remote_disk,
            &["Work", "Album", "doc1.txt", "doc2.txt", "pic.txt"],
            &["DOC_ONE_V1", "DOC_TWO_KEEP", "ALBUM_PIC_SECRET"],
        );

        // 3. 按层懒加载浏览
        let root_items = browse_cloud_dir(&cfg, &target, CloudArea::Storage, "").await.unwrap();
        assert_eq!(root_items.len(), 1);
        assert_eq!(root_items[0].name, "Work");
        assert!(root_items[0].is_dir);

        let work_items = browse_cloud_dir(&cfg, &target, CloudArea::Storage, "Work").await.unwrap();
        let names: Vec<&str> = work_items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Album", "doc1.txt", "doc2.txt"]);

        // 4. 选择性部分下载：仅下载 doc1.txt 和 Album 文件夹，不下载 doc2.txt
        let dl_rec = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::Storage,
            "Work",
            &[
                CloudItemRef { name: "doc1.txt".into(), is_dir: false },
                CloudItemRef { name: "Album".into(), is_dir: true },
            ],
            dl_partial.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(dl_rec.status, "success", "{dl_rec:?}");
        assert_eq!(fs::read_to_string(dl_partial.join("doc1.txt")).unwrap(), "DOC_ONE_V1");
        assert_eq!(fs::read_to_string(dl_partial.join("Album").join("pic.txt")).unwrap(), "ALBUM_PIC_SECRET");
        assert!(!dl_partial.join("doc2.txt").exists(), "unselected file must not be downloaded");

        // 5. 开启回收站时删除 doc1.txt：应从 storage/Work 消失，并出现在 history/storage/<stamp>/Work/doc1.txt
        let del_cnt = delete_storage_items(
            &cfg,
            &target,
            "Work",
            &[CloudItemRef { name: "doc1.txt".into(), is_dir: false }],
        )
        .await
        .unwrap();
        assert_eq!(del_cnt, 1);

        let after_del = browse_cloud_dir(&cfg, &target, CloudArea::Storage, "Work").await.unwrap();
        assert!(!after_del.iter().any(|i| i.name == "doc1.txt"));

        let hist_stamps = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        assert_eq!(hist_stamps.len(), 1);
        let stamp_dir = format!("storage/{}/Work", hist_stamps[0].name);
        let rec_dl = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::History,
            &stamp_dir,
            &[CloudItemRef { name: "doc1.txt".into(), is_dir: false }],
            dl_recycle.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(rec_dl.status, "success", "{rec_dl:?}");
        assert_eq!(fs::read_to_string(dl_recycle.join("doc1.txt")).unwrap(), "DOC_ONE_V1");

        // 6. 验证「仅上传不删 + 开启回收站」，且同步目录故意叫 storage 时与 history/storage 彻底隔离不冲突
        let copy_folder = SyncFolder {
            id: "f_copy".into(),
            name: "冷存目录".into(),
            local_dir: copy_src.display().to_string(),
            remote_subdir: "storage".into(),
            enabled: true,
            target_ids: vec![],
            ..SyncFolder::default()
        };
        let copy_cfg = AppConfig {
            folders: vec![copy_folder.clone()],
            ..cfg.clone()
        };
        fs::write(copy_src.join("keep.txt"), "KEEP_FOREVER").unwrap();
        fs::write(copy_src.join("ver.txt"), "VERSION_1").unwrap();
        let r1 = run_sync_with_progress(&copy_cfg, &copy_folder, &target, "冷存首传", job_ctrl.clone(), |_| {}).await;
        assert_eq!(r1.status, "success", "{r1:?}");

        // 覆盖 ver.txt 并删除本地 keep.txt
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        fs::write(copy_src.join("ver.txt"), "VERSION_2_LONGER").unwrap();
        fs::remove_file(copy_src.join("keep.txt")).unwrap();
        let r2 = run_sync_with_progress(&copy_cfg, &copy_folder, &target, "冷存更新", job_ctrl.clone(), |_| {}).await;
        assert_eq!(r2.status, "success", "{r2:?}");

        let sync_cold = browse_cloud_dir(&copy_cfg, &target, CloudArea::Sync, "storage").await.unwrap();
        let cold_names: Vec<&str> = sync_cold.iter().map(|i| i.name.as_str()).collect();
        assert!(cold_names.contains(&"keep.txt"), "copy mode must retain deleted file in sync/");
        assert!(cold_names.contains(&"ver.txt"));

        // 同步目录旧版进入 history/sync/storage/，不污染独立仓库的 history/storage/
        let cold_hist = browse_cloud_dir(&copy_cfg, &target, CloudArea::History, "sync/storage").await.unwrap();
        assert_eq!(cold_hist.len(), 1, "overwritten old version must be archived to history/sync/storage");
        let storage_hist_still = browse_cloud_dir(&copy_cfg, &target, CloudArea::History, "storage").await.unwrap();
        assert_eq!(storage_hist_still.len(), 1, "history/storage must remain isolated from sync folder named storage");
    }

    #[tokio::test]
    async fn webdav_storage_overwrite_archive_pruning_and_permanent_delete() {
        let rclone = find_rclone_exe().unwrap();
        let root = scratch_dir("webdav_storage_prune");
        let _ = fs::remove_dir_all(&root);
        let remote_disk = root.join("webdav_root");
        let up_dir = root.join("upload_src");
        let dl_dir = root.join("download_out");
        for d in [&remote_disk, &up_dir, &dl_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let port = free_port();
        let addr = format!("127.0.0.1:{port}");
        let mut guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };
        let child = spawn_rclone_server(
            &rclone,
            &[
                "webdav",
                remote_disk.to_str().unwrap(),
                "--addr",
                &addr,
                "--user",
                "flash",
                "--pass",
                "pass1234",
            ],
        );
        guard.children.push(child);
        wait_port(&addr);

        let mut opts = BTreeMap::new();
        opts.insert("url".into(), format!("http://127.0.0.1:{port}"));
        opts.insert("vendor".into(), "other".into());
        opts.insert("user".into(), "flash".into());
        opts.insert("pass".into(), "pass1234".into());

        let target = CloudTarget {
            id: "wd_store".into(),
            name: "加密WebDAV仓库".into(),
            enabled: true,
            protocol: "webdav".into(),
            remote_dir: "RcloneFlash".into(),
            sync_deletions: false,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 2,
            options: opts,
            ..CloudTarget::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "WebdavVaultPass#2026".into(),
            crypt_salt: "WebdavVaultSalt#2026".into(),
            targets: vec![target.clone()],
            ..AppConfig::default()
        };

        let job_ctrl = Arc::new(ActiveJobControl::default());
        create_storage_dir(&cfg, &target, "", "Notes").await.unwrap();

        // 连续上传 4 个不同版本：产生 3 个旧版本，按 history_max_versions = 2 物理裁剪后应只剩 V2 和 V3
        let note_file = up_dir.join("memo.txt");
        for (idx, body) in ["MEMO_V1_OLDEST", "MEMO_V2_KEEP", "MEMO_V3_KEEP_NEW", "MEMO_V4_LATEST_BODY"]
            .iter()
            .enumerate()
        {
            if idx > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            }
            fs::write(&note_file, body).unwrap();
            let rec = upload_to_storage_with_progress(
                &cfg,
                &target,
                "Notes",
                &[note_file.display().to_string()],
                job_ctrl.clone(),
                |_| {},
            )
            .await;
            assert_eq!(rec.status, "success", "upload v{} failed: {rec:?}", idx + 1);
        }

        // 校验 WebDAV 底层磁盘完全加密无明文
        assert_encrypted_dir_has_no_plaintext(
            &remote_disk,
            &["Notes", "memo.txt"],
            &["MEMO_V1_OLDEST", "MEMO_V2_KEEP", "MEMO_V3_KEEP_NEW", "MEMO_V4_LATEST_BODY"],
        );

        // 校验当前版本为 V4
        let dl_cur = dl_dir.join("current");
        let r_cur = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::Storage,
            "Notes",
            &[CloudItemRef { name: "memo.txt".into(), is_dir: false }],
            dl_cur.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(r_cur.status, "success", "{r_cur:?}");
        assert_eq!(fs::read_to_string(dl_cur.join("memo.txt")).unwrap(), "MEMO_V4_LATEST_BODY");

        // 校验回收站按单文件上限 2 版自动物理裁剪，且留下的正是 V2 和 V3
        let mut hist_stamps = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        hist_stamps.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            hist_stamps.len(),
            2,
            "expected history_max_versions=2 to prune oldest version, got: {:?}",
            hist_stamps.iter().map(|i| &i.name).collect::<Vec<_>>()
        );

        let mut archived_contents = Vec::new();
        for (i, st) in hist_stamps.iter().enumerate() {
            let out_i = dl_dir.join(format!("hist_{i}"));
            let r = download_cloud_items_with_progress(
                &cfg,
                &target,
                CloudArea::History,
                &format!("storage/{}/Notes", st.name),
                &[CloudItemRef { name: "memo.txt".into(), is_dir: false }],
                out_i.to_str().unwrap(),
                job_ctrl.clone(),
                |_| {},
            )
            .await;
            assert_eq!(r.status, "success", "{r:?}");
            archived_contents.push(fs::read_to_string(out_i.join("memo.txt")).unwrap());
        }
        assert_eq!(archived_contents, vec!["MEMO_V2_KEEP", "MEMO_V3_KEEP_NEW"]);

        // 关闭回收站时执行永久删除：storage/Notes 变空且不新增回收站记录
        let mut perm_target = target.clone();
        perm_target.history_enabled = false;
        let del_cnt = delete_storage_items(
            &cfg,
            &perm_target,
            "Notes",
            &[CloudItemRef { name: "memo.txt".into(), is_dir: false }],
        )
        .await
        .unwrap();
        assert_eq!(del_cnt, 1);
        assert!(browse_cloud_dir(&cfg, &perm_target, CloudArea::Storage, "Notes").await.unwrap().is_empty());
        let hist_after_perm = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        assert_eq!(hist_after_perm.len(), 2, "permanent delete must not write to history/storage");
    }

    #[test]
    fn target_concurrency_defaults_clamping_and_flags() {
        // 默认所有网盘统一为 2 传输 / 4 比对（包括 WebDAV）
        let def_dav = CloudTarget {
            protocol: "webdav".into(),
            ..CloudTarget::default()
        };
        assert_eq!(def_dav.clamped_transfers(), 2);
        assert_eq!(def_dav.clamped_checkers(), 4);
        let flags = transfer_flags_for_target(&def_dav);
        let t_pos = flags.iter().position(|f| f == "--transfers").unwrap();
        let c_pos = flags.iter().position(|f| f == "--checkers").unwrap();
        let llr_pos = flags.iter().position(|f| f == "--low-level-retries").unwrap();
        let rs_pos = flags.iter().position(|f| f == "--retries-sleep").unwrap();
        assert_eq!(flags[t_pos + 1], "2");
        assert_eq!(flags[c_pos + 1], "4");
        assert_eq!(flags[llr_pos + 1], "10");
        assert_eq!(flags[rs_pos + 1], "3s");

        // 兼容旧配置 JSON 缺失并发字段时自动采用默认 2 / 4
        let parsed: CloudTarget = serde_json::from_str(r#"{"id":"old","protocol":"webdav"}"#).unwrap();
        assert_eq!(parsed.transfers, 2);
        assert_eq!(parsed.checkers, 4);

        // 支持自定义（如限流调低至 1 / 2 或高速盘调高），并正确钳位越界值
        let low = CloudTarget {
            transfers: 1,
            checkers: 2,
            ..CloudTarget::default()
        };
        let low_flags = transfer_flags_for_target(&low);
        assert_eq!(low_flags[low_flags.iter().position(|f| f == "--transfers").unwrap() + 1], "1");
        assert_eq!(low_flags[low_flags.iter().position(|f| f == "--checkers").unwrap() + 1], "2");

        let zero = CloudTarget {
            transfers: 0,
            checkers: 0,
            ..CloudTarget::default()
        };
        assert_eq!(zero.clamped_transfers(), 2);
        assert_eq!(zero.clamped_checkers(), 4);

        let huge = CloudTarget {
            transfers: 999,
            checkers: 999,
            ..CloudTarget::default()
        };
        assert_eq!(huge.clamped_transfers(), 32);
        assert_eq!(huge.clamped_checkers(), 64);
    }

    #[tokio::test]
    async fn history_restore_path_parsing_and_in_place_server_move() {
        // 1. 纯路径解析规则校验
        assert!(parse_history_restore_target("", "storage").is_err());
        assert!(parse_history_restore_target("storage", "2026-12-03_150000").is_err());
        assert!(parse_history_restore_target("sync/docs", "2026-12-03_150000").is_err());

        let st = parse_history_restore_target("storage/2026-12-03_150000/Work/2026", "plan.md").unwrap();
        assert_eq!(st.dest_area, CloudArea::Storage);
        assert_eq!(st.dest_rel_path, "Work/2026/plan.md");
        assert_eq!(st.dest_parent_rel, "Work/2026");
        assert_eq!(st.backup_history_sub, "storage");

        let sy = parse_history_restore_target("sync/important/2026-12-03_150000/sub", "a.txt").unwrap();
        assert_eq!(sy.dest_area, CloudArea::Sync);
        assert_eq!(sy.dest_rel_path, "important/sub/a.txt");
        assert_eq!(sy.dest_parent_rel, "important/sub");
        assert_eq!(sy.backup_history_sub, "sync/important");

        // 2. 真实加密盘端到端：删除进回收站 -> 原位写入新版 -> 原位还原旧版（同时新版自动保护归档）+ 文件夹还原
        let root = scratch_dir("history_restore");
        let _ = fs::remove_dir_all(&root);
        let remote_disk = root.join("remote_disk");
        let up_dir = root.join("up");
        let up_album = up_dir.join("Album");
        let dl_dir = root.join("dl");
        for d in [&remote_disk, &up_dir, &up_album, &dl_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let target = CloudTarget {
            id: "hr_store".into(),
            name: "加密还原测试盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: false,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 10,
            ..CloudTarget::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "RestoreKey#2026".into(),
            crypt_salt: "RestoreSalt#2026".into(),
            targets: vec![target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());

        let memo = up_dir.join("memo.txt");
        fs::write(&memo, "OLD_V1_CONTENT").unwrap();
        fs::write(up_album.join("p1.txt"), "ALBUM_V1").unwrap();
        let u1 = upload_to_storage_with_progress(
            &cfg,
            &target,
            "Work",
            &[memo.display().to_string(), up_album.display().to_string()],
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(u1.status, "success", "{u1:?}");
        // 在 Album 下创建一个空子目录，验证移入回收站与原位还原均能保留空子目录结构
        create_storage_dir(&cfg, &target, "Work/Album", "empty_nested")
            .await
            .unwrap();

        // 删除 memo.txt 与 Album 进入回收站
        let del_cnt = delete_storage_items(
            &cfg,
            &target,
            "Work",
            &[
                CloudItemRef { name: "memo.txt".into(), is_dir: false },
                CloudItemRef { name: "Album".into(), is_dir: true },
            ],
        )
        .await
        .unwrap();
        assert_eq!(del_cnt, 2);

        // 原位再上传一个同名新版 memo.txt (V2)
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        fs::write(&memo, "CURRENT_V2_LONGER").unwrap();
        let u2 = upload_to_storage_with_progress(
            &cfg,
            &target,
            "Work",
            &[memo.display().to_string()],
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(u2.status, "success", "{u2:?}");

        // 从回收站原位还原旧版 memo.txt 和整个 Album 文件夹
        let stamps = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        assert!(
            rclone_flash_lib::rcd::active_pid() > 0,
            "expected on-demand rclone rcd acceleration engine to be active"
        );
        assert_eq!(stamps.len(), 1);
        let hist_work = format!("storage/{}/Work", stamps[0].name);
        let res_cnt = restore_history_items(
            &cfg,
            &target,
            &hist_work,
            &[
                CloudItemRef { name: "memo.txt".into(), is_dir: false },
                CloudItemRef { name: "Album".into(), is_dir: true },
            ],
        )
        .await
        .unwrap();
        assert_eq!(res_cnt, 2);

        // 校验 storage/Work 下已还原回 OLD_V1_CONTENT 和 Album/p1.txt
        let dl_after = dl_dir.join("after_restore");
        let d_rec = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::Storage,
            "Work",
            &[],
            dl_after.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(d_rec.status, "success", "{d_rec:?}");
        assert_eq!(fs::read_to_string(dl_after.join("memo.txt")).unwrap(), "OLD_V1_CONTENT");
        assert_eq!(fs::read_to_string(dl_after.join("Album").join("p1.txt")).unwrap(), "ALBUM_V1");
        let album_after = browse_cloud_dir(&cfg, &target, CloudArea::Storage, "Work/Album")
            .await
            .unwrap();
        assert!(
            album_after.iter().any(|i| i.is_dir && i.name == "empty_nested"),
            "empty subdirectory must survive recycle and restore: {album_after:?}"
        );

        // 校验被覆盖的现役新版 CURRENT_V2_LONGER 被自动保护归档到了新时间戳中，并逐字节核对内容
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let stamps_after = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        let new_stamp = stamps_after
            .iter()
            .find(|s| s.name != stamps[0].name)
            .expect("overwritten V2 must be safely archived to a new timestamp in history/storage")
            .name
            .clone();
        let dl_archived = dl_dir.join("archived_v2");
        let d_bak = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::History,
            &format!("storage/{new_stamp}/Work"),
            &[],
            dl_archived.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(d_bak.status, "success", "{d_bak:?}");
        assert_eq!(
            fs::read_to_string(dl_archived.join("memo.txt")).unwrap(),
            "CURRENT_V2_LONGER",
            "archived overwritten file must match V2 bytes exactly"
        );

        // 验证回收站手动彻底删除：直接彻底删除该条时间戳快照目录
        let del_hist_cnt = delete_history_items(
            &cfg,
            &target,
            "storage",
            &[CloudItemRef { name: new_stamp.clone(), is_dir: true }],
        )
        .await
        .unwrap();
        assert_eq!(del_hist_cnt, 1);
        let stamps_final = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage").await.unwrap();
        assert!(
            !stamps_final.iter().any(|s| s.name == new_stamp),
            "deleted history snapshot must be permanently removed"
        );
    }

    #[tokio::test]
    async fn targeted_incremental_sync_and_watcher_fallback_on_delete() {
        let root = scratch_dir("targeted_inc_sync");
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        let remote_disk = root.join("remote");
        let dl_dir = root.join("dl");
        for d in [
            src_dir.join("sub1"),
            src_dir.join("sub2"),
            src_dir.join("sub3"),
            remote_disk.clone(),
            dl_dir.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        fs::write(src_dir.join("sub1/a.txt"), "A_V1").unwrap();
        fs::write(src_dir.join("sub2/b.txt"), "B_V1").unwrap();
        fs::write(src_dir.join("sub3/c.txt"), "C_V1").unwrap();

        let target = CloudTarget {
            id: "inc_tgt".into(),
            name: "精准同步测试盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: true,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 10,
            ..CloudTarget::default()
        };
        let folder = SyncFolder {
            id: "inc_f1".into(),
            name: "项目库".into(),
            local_dir: src_dir.display().to_string(),
            remote_subdir: "proj".into(),
            enabled: true,
            target_ids: vec![],
            ..SyncFolder::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "IncPass#2026".into(),
            crypt_salt: "IncSalt#2026".into(),
            folders: vec![folder.clone()],
            targets: vec![target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());

        // 1. 首次全量同步
        let r_init = run_sync_with_progress(&cfg, &folder, &target, "首次全量", job_ctrl.clone(), |_| {}).await;
        assert_eq!(r_init.status, "success", "{r_init:?}");

        // 2. 同时修改 sub1/a.txt 与 sub2/b.txt，但精准增量仅指定 sub2/b.txt
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        fs::write(src_dir.join("sub1/a.txt"), "A_V2_UNSELECTED").unwrap();
        fs::write(src_dir.join("sub2/b.txt"), "B_V2_TARGETED_LONGER").unwrap();
        let targeted = vec!["sub2/b.txt".to_string()];
        let r_inc = run_sync_with_progress_filtered(
            &cfg,
            &folder,
            &target,
            "文件变更自动同步",
            Some(&targeted),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(r_inc.status, "success", "{r_inc:?}");
        assert_eq!(r_inc.transferred_files, 1);

        // 下载核验：云端 sub2/b.txt 已更新为 B_V2，未指定的 sub1/a.txt 仍为 A_V1（证明未全盘扫描）
        let r_dl = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::Sync,
            "proj",
            &[],
            dl_dir.to_str().unwrap(),
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(r_dl.status, "success", "{r_dl:?}");
        assert_eq!(fs::read_to_string(dl_dir.join("sub2/b.txt")).unwrap(), "B_V2_TARGETED_LONGER");
        assert_eq!(fs::read_to_string(dl_dir.join("sub1/a.txt")).unwrap(), "A_V1");

        // 3. 验证 WatcherController::start_detailed：改单文件报精准路径，删文件自动回退 None（全量）
        let (tx_b, mut rx_b) = mpsc::unbounded_channel::<Vec<FolderChangeBatch>>();
        let watcher = WatcherController::start_detailed(
            |_| {},
            move |batches, _| {
                let _ = tx_b.send(batches);
            },
        );
        watcher.update_config(
            vec![WatchedFolder {
                id: "inc_f1".into(),
                name: "项目库".into(),
                local_dir: src_dir.display().to_string(),
                filter_mode: FolderFilterMode::All,
                filter_rules: vec![],
            }],
            true,
            3,
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // 修改普通文件 -> 精准路径
        fs::write(src_dir.join("sub2/b.txt"), "B_V3_WATCHER").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        watcher.skip_pending();
        let batch1 = tokio::time::timeout(std::time::Duration::from_secs(5), rx_b.recv())
            .await
            .expect("watcher file modify trigger timeout")
            .unwrap();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].folder_id, "inc_f1");
        assert_eq!(batch1[0].only_rel_paths, Some(vec!["sub2/b.txt".to_string()]));
        watcher.notify_sync_finished();

        // 在子目录新建普通文件 -> 也必须保持精准路径（不被 Windows 父目录伴随 Modify 误降级为全量）
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        fs::write(src_dir.join("sub2/brand_new.txt"), "NEW_FILE_TARGETED").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        watcher.skip_pending();
        let batch_new = tokio::time::timeout(std::time::Duration::from_secs(5), rx_b.recv())
            .await
            .expect("watcher new file trigger timeout")
            .unwrap();
        assert_eq!(batch_new.len(), 1);
        assert_eq!(batch_new[0].only_rel_paths, Some(vec!["sub2/brand_new.txt".to_string()]));
        watcher.notify_sync_finished();

        // 删除文件 -> 自动回退 None 全量同步，确保绝不漏删
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        fs::remove_file(src_dir.join("sub3/c.txt")).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        watcher.skip_pending();
        let batch2 = tokio::time::timeout(std::time::Duration::from_secs(5), rx_b.recv())
            .await
            .expect("watcher file delete trigger timeout")
            .unwrap();
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].folder_id, "inc_f1");
        assert_eq!(batch2[0].only_rel_paths, None, "file deletion must fall back to full sync");
        watcher.shutdown();
    }

    #[tokio::test]
    async fn rcd_long_alphanumeric_crypt_password_interop_and_exact_name_safety() {
        // 1. 验证云端路径与原名不会静默 trim 空格，且拒绝歧义反斜杠
        let spaced = parse_history_restore_target(
            "storage/2026-12-03_150000/ Work ",
            " report.txt",
        )
        .unwrap();
        assert_eq!(spaced.dest_parent_rel, " Work ");
        assert_eq!(spaced.dest_rel_path, " Work / report.txt");
        assert!(
            rclone_flash_lib::rclone::sanitize_cloud_rel_path("Work\\Sub").is_err(),
            "backslash in cloud rel path must be rejected rather than rewritten"
        );

        // 2. 验证 24 位纯字母数字主密码与盐值在 CLI 上传/下载 与 rcd 浏览/删除/还原 间完全互通
        let root = scratch_dir("alnum_crypt_interop");
        let _ = fs::remove_dir_all(&root);
        let up_dir = root.join("up");
        let remote_disk = root.join("remote");
        let dl_dir = root.join("dl");
        for d in [&up_dir, &remote_disk, &dl_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let target = CloudTarget {
            id: "alnum_tgt".into(),
            name: "长字母数字密钥盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: false,
            history_enabled: true,
            history_retention_days: 30,
            history_max_versions: 10,
            ..CloudTarget::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "AbCdEfGh12345678IjKlMnOp".into(),
            crypt_salt: "ZyXwVuTs98765432QrStUvWx".into(),
            targets: vec![target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());

        let secret = up_dir.join("secret.txt");
        fs::write(&secret, "LONG_ALNUM_KEY_OK").unwrap();

        // CLI 上传
        let u = upload_to_storage_with_progress(
            &cfg,
            &target,
            "Vault",
            &[secret.display().to_string()],
            job_ctrl.clone(),
            |_| {},
        )
        .await;
        assert_eq!(u.status, "success", "{u:?}");

        // rcd 浏览必须正确解密出明文文件名 secret.txt
        let items = browse_cloud_dir(&cfg, &target, CloudArea::Storage, "Vault")
            .await
            .unwrap();
        assert!(
            rclone_flash_lib::rcd::active_pid() > 0,
            "expected rcd to handle browse with 24-char alphanumeric crypt key"
        );
        assert_eq!(items.len(), 1, "expected decrypted file via rcd: {items:?}");
        assert_eq!(items[0].name, "secret.txt");

        // rcd 移入回收站 -> rcd 浏览回收站 -> rcd 原位还原
        let del_cnt = delete_storage_items(
            &cfg,
            &target,
            "Vault",
            &[CloudItemRef {
                name: "secret.txt".into(),
                is_dir: false,
            }],
        )
        .await
        .unwrap();
        assert_eq!(del_cnt, 1);

        let stamps = browse_cloud_dir(&cfg, &target, CloudArea::History, "storage")
            .await
            .unwrap();
        assert_eq!(stamps.len(), 1);
        let hist_vault = format!("storage/{}/Vault", stamps[0].name);
        let res_cnt = restore_history_items(
            &cfg,
            &target,
            &hist_vault,
            &[CloudItemRef {
                name: "secret.txt".into(),
                is_dir: false,
            }],
        )
        .await
        .unwrap();
        assert_eq!(res_cnt, 1);

        // CLI 下载并逐字节验证解密内容完整无损
        let d = download_cloud_items_with_progress(
            &cfg,
            &target,
            CloudArea::Storage,
            "Vault",
            &[],
            dl_dir.to_str().unwrap(),
            job_ctrl,
            |_| {},
        )
        .await;
        assert_eq!(d.status, "success", "{d:?}");
        assert_eq!(
            fs::read_to_string(dl_dir.join("secret.txt")).unwrap(),
            "LONG_ALNUM_KEY_OK"
        );
    }

    #[tokio::test]
    async fn include_subdirs_filters_sync_watcher_and_backup_package() {
        // 1. 过滤规则转义测试
        let lines = rclone_flash_lib::rclone::build_include_subdir_filter_lines(&[
            "accounts".into(),
            "[Backup]*?".into(),
        ]);
        assert_eq!(
            lines,
            vec!["+ /accounts/**", "+ /\\[Backup\\]\\*\\?/**", "- **"]
        );

        let root = scratch_dir("include_subdirs_e2e");
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("data");
        let remote_disk = root.join("remote");
        let dl_dir = root.join("dl");
        for d in [
            src_dir.join("accounts"),
            src_dir.join("backup"),
            src_dir.join("logs"),
            src_dir.join("cache").join("deep"),
            remote_disk.clone(),
            dl_dir.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        fs::write(src_dir.join("root.txt"), "ROOT_SHOULD_SKIP").unwrap();
        fs::write(src_dir.join("accounts/u1.json"), "ACC_1").unwrap();
        fs::write(src_dir.join("backup/b1.json"), "BAK_1").unwrap();
        fs::write(src_dir.join("logs/app.log"), "LOG_SKIP").unwrap();
        fs::write(src_dir.join("cache/deep/c.bin"), "CACHE_SKIP").unwrap();

        let target = CloudTarget {
            id: "sub_tgt".into(),
            name: "白名单测试盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: true,
            history_enabled: true,
            ..CloudTarget::default()
        };
        let folder = SyncFolder {
            id: "sub_f1".into(),
            name: "AppData".into(),
            local_dir: src_dir.display().to_string(),
            remote_subdir: "AppData".into(),
            enabled: true,
            target_ids: vec![],
            include_subdirs: vec!["accounts".into(), "backup".into()],
            ..SyncFolder::default()
        };
        let cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "SubdirKey#2026".into(),
            crypt_salt: "SubdirSalt#2026".into(),
            folders: vec![folder.clone()],
            targets: vec![target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());

        // 2. 加密同步：只应同步 accounts 和 backup，跳过 logs/cache/root.txt
        let rec = run_sync_with_progress(&cfg, &folder, &target, "白名单同步", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec.status, "success", "{rec:?}");
        assert_eq!(rec.transferred_files, 2);

        let top_items = browse_cloud_dir(&cfg, &target, CloudArea::Sync, "AppData")
            .await
            .unwrap();
        let top_names: Vec<&str> = top_items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(top_names, vec!["accounts", "backup"]);

        // 3. 文件监听白名单：改 logs 和根目录文件必须完全静默忽略，改 accounts 触发精准增量
        let (tx_b, mut rx_b) = mpsc::unbounded_channel::<Vec<FolderChangeBatch>>();
        let watcher = WatcherController::start_detailed(
            |_| {},
            move |batches, _| {
                let _ = tx_b.send(batches);
            },
        );
        watcher.update_config(
            vec![WatchedFolder {
                id: "sub_f1".into(),
                name: "AppData".into(),
                local_dir: src_dir.display().to_string(),
                filter_mode: FolderFilterMode::Include,
                filter_rules: vec!["accounts/".into(), "backup/".into()],
            }],
            true,
            3,
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        fs::write(src_dir.join("logs/app.log"), "LOG_MODIFIED").unwrap();
        fs::write(src_dir.join("root.txt"), "ROOT_MODIFIED").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        watcher.skip_pending();
        let ignored = tokio::time::timeout(std::time::Duration::from_millis(500), rx_b.recv()).await;
        assert!(ignored.is_err(), "excluded dir/root edits must not trigger watcher");

        fs::write(src_dir.join("accounts/u1.json"), "ACC_2").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        watcher.skip_pending();
        let batch = tokio::time::timeout(std::time::Duration::from_secs(5), rx_b.recv())
            .await
            .expect("included subdir edit must trigger watcher")
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].only_rel_paths, Some(vec!["accounts/u1.json".to_string()]));
        watcher.shutdown();

        // 4. 配置包导出/预览/导入保留 include_subdirs
        let payload = build_backup_payload(
            &cfg,
            &ExportRequest {
                path: String::new(),
                passphrase: "PassWord123".into(),
                include_crypt: false,
                target_ids: vec![target.id.clone()],
                folder_ids: vec![folder.id.clone()],
                include_preferences: false,
                include_bisync: false,
                include_local_paths: true,
            },
        )
        .unwrap();
        let preview = build_import_preview("sid_sub".into(), &payload, &AppConfig::default());
        assert_eq!(preview.folders[0].filter_mode, FolderFilterMode::Include);
        assert_eq!(preview.folders[0].filter_rules, vec!["accounts/", "backup/"]);
        let imported = build_imported_config(
            &AppConfig::default(),
            &payload,
            &ApplyImportRequest {
                session_id: "sid_sub".into(),
                mode: ImportMode::Merge,
                import_crypt: false,
                targets: vec![ImportTargetChoice {
                    id: target.id.clone(),
                    remote_dir_override: Some(remote_disk.display().to_string()),
                }],
                folders: vec![ImportFolderChoice {
                    id: folder.id.clone(),
                    local_dir: src_dir.display().to_string(),
                    remote_subdir: "AppData".into(),
                }],
                import_preferences: false,
                import_bisync: false,
                pause_empty_folders: false,
            },
        )
        .unwrap();
        assert_eq!(
            imported.config.folders[0].filter_mode,
            FolderFilterMode::Include
        );
        assert_eq!(
            imported.config.folders[0].filter_rules,
            vec!["accounts/", "backup/"]
        );
        assert!(imported.config.folders[0].enabled);

        // 5. 若新电脑根目录仅有未勾选文件（如 README.txt），已勾选子目录均不存在，空目录保护必须将其暂停
        let partial_empty_root = root.join("new_pc_only_readme");
        fs::create_dir_all(&partial_empty_root).unwrap();
        fs::write(partial_empty_root.join("README.txt"), "unselected").unwrap();
        let imported_paused = build_imported_config(
            &AppConfig::default(),
            &payload,
            &ApplyImportRequest {
                session_id: "sid_sub2".into(),
                mode: ImportMode::Merge,
                import_crypt: false,
                targets: vec![ImportTargetChoice {
                    id: target.id.clone(),
                    remote_dir_override: Some(remote_disk.display().to_string()),
                }],
                folders: vec![ImportFolderChoice {
                    id: folder.id.clone(),
                    local_dir: partial_empty_root.display().to_string(),
                    remote_subdir: "AppData".into(),
                }],
                import_preferences: false,
                import_bisync: false,
                pause_empty_folders: true,
            },
        )
        .unwrap();
        assert!(
            !imported_paused.config.folders[0].enabled,
            "folder must be paused when selected include_subdirs are all missing/empty even if root has unselected files"
        );
        assert_eq!(imported_paused.summary.paused_empty_folders, 1);
    }

    #[tokio::test]
    async fn multilevel_whitelist_blacklist_and_legacy_migration() {
        // 1. 旧版 include_subdirs 在 normalize_config 时自动迁移到多层白名单
        let legacy_cfg = normalize_config(AppConfig {
            folders: vec![SyncFolder {
                id: "leg_1".into(),
                name: "Legacy".into(),
                local_dir: scratch_dir("legacy_mig").display().to_string(),
                remote_subdir: "Legacy".into(),
                include_subdirs: vec!["subA".into(), "subB".into()],
                ..SyncFolder::default()
            }],
            ..AppConfig::default()
        });
        assert_eq!(legacy_cfg.folders[0].filter_mode, FolderFilterMode::Include);
        assert_eq!(legacy_cfg.folders[0].filter_rules, vec!["subA/", "subB/"]);
        assert!(legacy_cfg.folders[0].include_subdirs.is_empty());

        // 2. 构建深层目录与根目录文件，实测真实 rclone 多层白名单 + 多层黑名单
        let root = scratch_dir("multilevel_filter_e2e");
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("workspace");
        let remote_wl = root.join("remote_wl");
        let remote_bl = root.join("remote_bl");
        for d in [
            src_dir.join("deep").join("keep"),
            src_dir.join("deep").join("skip"),
            src_dir.join("other"),
            remote_wl.clone(),
            remote_bl.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        fs::write(src_dir.join("root_keep.txt"), "RK").unwrap();
        fs::write(src_dir.join("root_skip.txt"), "RS").unwrap();
        fs::write(src_dir.join("deep/keep/ok.txt"), "DK").unwrap();
        fs::write(src_dir.join("deep/skip/no.txt"), "DS").unwrap();
        fs::write(src_dir.join("other/misc.txt"), "OM").unwrap();

        let wl_target = CloudTarget {
            id: "wl_tgt".into(),
            name: "白名单盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_wl.display().to_string(),
            ..CloudTarget::default()
        };
        let wl_folder = SyncFolder {
            id: "wl_f".into(),
            name: "WorkWL".into(),
            local_dir: src_dir.display().to_string(),
            remote_subdir: "WorkWL".into(),
            enabled: true,
            filter_mode: FolderFilterMode::Include,
            filter_rules: vec!["deep/keep/".into(), "root_keep.txt".into()],
            ..SyncFolder::default()
        };
        let wl_cfg = AppConfig {
            crypt_enabled: false,
            folders: vec![wl_folder.clone()],
            targets: vec![wl_target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());
        let rec_wl = run_sync_with_progress(&wl_cfg, &wl_folder, &wl_target, "多层白名单", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec_wl.status, "success", "{rec_wl:?}");
        let wl_base = remote_wl.join("sync").join("WorkWL");
        assert!(wl_base.join("deep/keep/ok.txt").is_file(), "nested whitelisted dir must sync");
        assert!(wl_base.join("root_keep.txt").is_file(), "whitelisted root file must sync");
        assert!(!wl_base.join("deep/skip/no.txt").exists(), "sibling non-whitelisted dir must NOT sync");
        assert!(!wl_base.join("root_skip.txt").exists(), "non-whitelisted root file must NOT sync");
        assert!(!wl_base.join("other/misc.txt").exists(), "unrelated dir must NOT sync");

        // 3. 黑名单模式：排除 deep/skip/ 与 root_skip.txt，其余全部同步
        let bl_target = CloudTarget {
            id: "bl_tgt".into(),
            name: "黑名单盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_bl.display().to_string(),
            ..CloudTarget::default()
        };
        let bl_folder = SyncFolder {
            id: "bl_f".into(),
            name: "WorkBL".into(),
            local_dir: src_dir.display().to_string(),
            remote_subdir: "WorkBL".into(),
            enabled: true,
            filter_mode: FolderFilterMode::Exclude,
            filter_rules: vec!["deep/skip/".into(), "root_skip.txt".into()],
            ..SyncFolder::default()
        };
        let bl_cfg = AppConfig {
            crypt_enabled: false,
            folders: vec![bl_folder.clone()],
            targets: vec![bl_target.clone()],
            ..AppConfig::default()
        };
        let rec_bl = run_sync_with_progress(&bl_cfg, &bl_folder, &bl_target, "多层黑名单", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec_bl.status, "success", "{rec_bl:?}");
        let bl_base = remote_bl.join("sync").join("WorkBL");
        assert!(bl_base.join("deep/keep/ok.txt").is_file(), "non-excluded nested dir must sync");
        assert!(bl_base.join("root_keep.txt").is_file(), "non-excluded root file must sync");
        assert!(bl_base.join("other/misc.txt").is_file(), "other dir must sync");
        assert!(!bl_base.join("deep/skip/no.txt").exists(), "blacklisted nested dir must NOT sync");
        assert!(!bl_base.join("root_skip.txt").exists(), "blacklisted root file must NOT sync");

        // 4. 统一路径匹配函数校验
        let rules = vec!["deep/skip/".to_string(), "root_skip.txt".to_string()];
        assert!(!SyncFolder::matches_filter_parts(FolderFilterMode::Exclude, &rules, "deep/skip/no.txt", false, false));
        assert!(!SyncFolder::matches_filter_parts(FolderFilterMode::Exclude, &rules, "root_skip.txt", false, false));
        assert!(SyncFolder::matches_filter_parts(FolderFilterMode::Exclude, &rules, "deep/keep/ok.txt", false, false));
        assert!(SyncFolder::matches_filter_parts(FolderFilterMode::Include, &rules, "deep/skip/no.txt", false, false));
        assert!(!SyncFolder::matches_filter_parts(FolderFilterMode::Include, &rules, "deep/keep/ok.txt", false, false));
    }

    #[tokio::test]
    async fn pull_only_download_sync_and_mirror_safety() {
        let root = scratch_dir("pull_only_e2e");
        let _ = fs::remove_dir_all(&root);
        let seed_dir = root.join("seed");
        let remote_disk = root.join("remote");
        let pull_dir = root.join("local_pull");
        for d in [
            seed_dir.join("docs"),
            seed_dir.join("tmp"),
            remote_disk.clone(),
            pull_dir.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        fs::write(seed_dir.join("docs/guide.md"), "CLOUD_V1").unwrap();
        fs::write(seed_dir.join("tmp/skip.log"), "TEMP_LOG").unwrap();

        let target = CloudTarget {
            id: "pull_src".into(),
            name: "源云盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: remote_disk.display().to_string(),
            sync_deletions: true,
            ..CloudTarget::default()
        };
        let upload_seed_folder = SyncFolder {
            id: "seed_f".into(),
            name: "Seed".into(),
            local_dir: seed_dir.display().to_string(),
            remote_subdir: "SharedDocs".into(),
            enabled: true,
            ..SyncFolder::default()
        };
        let mut cfg = AppConfig {
            crypt_enabled: true,
            crypt_password: "PullOnlyKey#2026".into(),
            crypt_salt: "PullOnlySalt#2026".into(),
            folders: vec![upload_seed_folder.clone()],
            targets: vec![target.clone()],
            ..AppConfig::default()
        };
        let job_ctrl = Arc::new(ActiveJobControl::default());

        // 1. 先上传加密内容到云端 sync/SharedDocs
        let rec_seed = run_sync_with_progress(&cfg, &upload_seed_folder, &target, "初始化云端", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec_seed.status, "success", "{rec_seed:?}");

        // 2. 在本地拉取目录放一个本地独有文件，默认 pull_delete_local=false + 黑名单排除 tmp/
        fs::write(pull_dir.join("local_only.txt"), "KEEP_ME").unwrap();
        let mut pull_folder = SyncFolder {
            id: "pull_f".into(),
            name: "只读拉取".into(),
            local_dir: pull_dir.display().to_string(),
            remote_subdir: "SharedDocs".into(),
            enabled: true,
            sync_direction: FolderSyncDirection::Download,
            pull_source_target_id: Some(target.id.clone()),
            pull_delete_local: false,
            filter_mode: FolderFilterMode::Exclude,
            filter_rules: vec!["tmp/".into()],
            ..SyncFolder::default()
        };
        cfg.folders = vec![pull_folder.clone()];

        let rec_safe = run_sync_with_progress(&cfg, &pull_folder, &target, "单向安全拉取", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec_safe.status, "success", "{rec_safe:?}");
        assert_eq!(rec_safe.mode, "仅拉取更新 (云端→本地)");
        assert_eq!(fs::read_to_string(pull_dir.join("docs/guide.md")).unwrap(), "CLOUD_V1");
        assert!(!pull_dir.join("tmp/skip.log").exists(), "blacklisted dir must not be pulled");
        assert_eq!(
            fs::read_to_string(pull_dir.join("local_only.txt")).unwrap(),
            "KEEP_ME",
            "safe pull must preserve local-only files"
        );
        // 云端不应出现 local_only.txt（验证绝不反向写入云端）
        let cloud_items = browse_cloud_dir(&cfg, &target, CloudArea::Sync, "SharedDocs").await.unwrap();
        assert!(
            !cloud_items.iter().any(|i| i.name == "local_only.txt"),
            "pull-only folder must NEVER upload local files to cloud"
        );

        // 3. 开启严格镜像拉取 (pull_delete_local = true)：本地多余文件应被清理
        pull_folder.pull_delete_local = true;
        cfg.folders = vec![pull_folder.clone()];
        let rec_mirror = run_sync_with_progress(&cfg, &pull_folder, &target, "单向镜像拉取", job_ctrl.clone(), |_| {}).await;
        assert_eq!(rec_mirror.status, "success", "{rec_mirror:?}");
        assert_eq!(rec_mirror.mode, "仅拉取镜像 (云端→本地)");
        assert!(pull_dir.join("docs/guide.md").is_file());
        assert!(!pull_dir.join("local_only.txt").exists(), "strict mirror pull must delete local-only files");
    }

    #[tokio::test]
    async fn cli_and_ipc_roundtrip_with_secret_redaction_and_url_guard() {
        // 1. 外部文档链接安全白名单校验
        assert!(validate_allowed_external_url("https://rclone.org/onedrive/").is_ok());
        assert!(validate_allowed_external_url("https://helloworldgithub114.github.io/RcloneFlash/guide/").is_ok());
        assert!(validate_allowed_external_url("https://github.com/HelloWorldGitHub114/RcloneFlash/issues").is_ok());
        assert!(validate_allowed_external_url("http://rclone.org/").is_err());
        assert!(validate_allowed_external_url("file:///C:/Windows/System32/calc.exe").is_err());
        assert!(validate_allowed_external_url("https://evil.example.com/phish").is_err());

        // 2. 启动真实本地回环 IPC 服务 + SyncCoordinator，测试 CLI/IPC 全套读写、密钥脱敏与实盘同步
        let root = scratch_dir("cli_ipc_roundtrip");
        let _ = fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        let local_src = root.join("src");
        let local_dst = root.join("dst");
        for d in [&data_dir, &local_src, &local_dst] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(local_src.join("keep.txt"), "CLI_OK").unwrap();
        fs::write(local_src.join("ignore.tmp"), "CLI_SKIP").unwrap();
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<EngineEvent>();
        let initial_cfg = AppConfig {
            crypt_enabled: false,
            watch_enabled: false,
            ..AppConfig::default()
        };
        let coord = SyncCoordinator::new(data_dir.clone(), initial_cfg, ev_tx);
        let changed_flag = Arc::new(AtomicBool::new(false));
        let flag_clone = changed_flag.clone();
        let ipc_guard = start_ipc_server(coord.clone(), move |_| {
            flag_clone.store(true, Ordering::SeqCst);
        })
        .await
        .expect("ipc server must start");
        assert!(data_dir.join("ipc.json").is_file(), "ipc.json must exist while server is active");

        // status
        let st = try_call_running_instance(&data_dir, "status", serde_json::json!({}))
            .await
            .unwrap()
            .expect("ipc status must connect");
        assert_eq!(st["mode"], serde_json::json!("ipc_running_instance"));

        // target.add (带敏感密码字段) + target.list 检查密码彻底脱敏
        let added_t = try_call_running_instance(
            &data_dir,
            "target.add",
            serde_json::json!({
                "name": "测试本地盘",
                "protocol": "local",
                "remote_dir": local_dst.display().to_string(),
                "options": { "pass": "SUPER_SECRET_PASSWORD_123" }
            }),
        )
        .await
        .unwrap()
        .expect("target.add must succeed");
        let target_id = added_t["target"]["id"].as_str().unwrap().to_string();
        assert!(changed_flag.load(Ordering::SeqCst), "config change callback must fire");

        let list_t = try_call_running_instance(&data_dir, "target.list", serde_json::json!({}))
            .await
            .unwrap()
            .expect("target.list must succeed");
        let dumped = serde_json::to_string(&list_t).unwrap();
        assert!(!dumped.contains("SUPER_SECRET_PASSWORD_123"), "secrets must NEVER leak via CLI/IPC");
        assert_eq!(list_t["targets"][0]["options"]["pass"], serde_json::json!("***"));

        // folder.add + folder.set_filter (黑名单排除 ignore.tmp)
        let added_f = try_call_running_instance(
            &data_dir,
            "folder.add",
            serde_json::json!({
                "name": "CLI目录",
                "local_dir": local_src.display().to_string(),
                "remote_subdir": "CliData",
                "direction": "upload",
                "filter_mode": "exclude",
                "filter_rules": ["ignore.tmp"]
            }),
        )
        .await
        .unwrap()
        .expect("folder.add must succeed");
        let folder_id = added_f["folder"]["id"].as_str().unwrap().to_string();
        assert!(!folder_id.is_empty());

        // sync via IPC
        let sync_res = try_call_running_instance(
            &data_dir,
            "sync",
            serde_json::json!({ "target": target_id }),
        )
        .await
        .unwrap()
        .expect("ipc sync must succeed");
        assert_eq!(sync_res["all_ok"], serde_json::json!(true), "{sync_res:?}");
        assert!(local_dst.join("sync/CliData/keep.txt").is_file());
        assert!(!local_dst.join("sync/CliData/ignore.tmp").exists());

        // 退出销毁 IPC 服务后，ipc.json 应被干净清理
        drop(ipc_guard);
        assert!(!data_dir.join("ipc.json").exists(), "ipc.json must be removed on drop");
        coord.shutdown();
    }

    #[tokio::test]
    async fn unified_bisync_folder_auxiliary_backup_and_legacy_migration() {
        // 1. 旧版全局 bisync_enabled + bisync_target_id 自动平滑迁移到文件夹级三合一方向（含冷备辅助盘）
        let root = scratch_dir("unified_bisync_e2e");
        let _ = fs::remove_dir_all(&root);
        let local_a = root.join("local_a");
        let primary_disk = root.join("primary_disk");
        let cold_disk = root.join("cold_disk");
        let data_dir = root.join("data");
        for d in [&local_a, &primary_disk, &cold_disk, &data_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let _guard = CleanupGuard {
            children: vec![],
            root: root.clone(),
        };

        let legacy_cfg = normalize_config(AppConfig {
            crypt_enabled: false,
            bisync_enabled: true,
            bisync_target_id: Some("t_pri".into()),
            bisync_auto: true,
            targets: vec![
                CloudTarget {
                    id: "t_pri".into(),
                    name: "双向主盘".into(),
                    enabled: true,
                    protocol: "local".into(),
                    remote_dir: primary_disk.display().to_string(),
                    ..CloudTarget::default()
                },
                CloudTarget {
                    id: "t_cold".into(),
                    name: "冷备硬盘".into(),
                    enabled: true,
                    protocol: "local".into(),
                    remote_dir: cold_disk.display().to_string(),
                    ..CloudTarget::default()
                },
            ],
            folders: vec![SyncFolder {
                id: "f_notes".into(),
                name: "工作笔记".into(),
                local_dir: local_a.display().to_string(),
                remote_subdir: "Notes".into(),
                enabled: true,
                target_ids: vec![], // 旧版「全部目标」
                ..SyncFolder::default()
            }],
            ..AppConfig::default()
        });
        assert!(!legacy_cfg.bisync_enabled);
        assert!(legacy_cfg.bisync_target_id.is_none());
        assert_eq!(legacy_cfg.folders[0].sync_direction, FolderSyncDirection::Bisync);
        assert_eq!(legacy_cfg.folders[0].bisync_target_id.as_deref(), Some("t_pri"));
        assert_eq!(legacy_cfg.folders[0].target_ids, vec!["t_cold"]);

        // 2. 校验统一调度队列：先主盘双向 (is_bisync=true)，再辅助盘单向冷备 (is_bisync=false)
        let queue = build_sync_queue(&legacy_cfg, None, None, false);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].1.id, "t_pri");
        assert!(queue[0].2, "primary target must run as bisync");
        assert_eq!(queue[1].1.id, "t_cold");
        assert!(!queue[1].2, "auxiliary target must run as one-way backup");

        // 3. 实盘运行：主盘上有远端文件，本地有本地文件，一次统一同步应完成双向合并 + 完整冷备到第二盘
        fs::create_dir_all(primary_disk.join("sync/Notes")).unwrap();
        fs::write(primary_disk.join("sync/Notes/from_cloud.txt"), "CLOUD_NOTE").unwrap();
        fs::write(local_a.join("from_local.txt"), "LOCAL_NOTE").unwrap();

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<EngineEvent>();
        let coord = SyncCoordinator::new(data_dir.clone(), legacy_cfg, ev_tx);
        let records = coord
            .run_batch_sync_and_wait("统一三合一同步".into(), None, None, false)
            .await
            .expect("unified bisync + cold backup must succeed");
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(records.iter().all(|r| r.status == "success"), "{records:?}");
        assert_eq!(fs::read_to_string(local_a.join("from_cloud.txt")).unwrap(), "CLOUD_NOTE");
        assert_eq!(fs::read_to_string(primary_disk.join("sync/Notes/from_local.txt")).unwrap(), "LOCAL_NOTE");
        assert_eq!(fs::read_to_string(cold_disk.join("sync/Notes/from_local.txt")).unwrap(), "LOCAL_NOTE");
        assert_eq!(fs::read_to_string(cold_disk.join("sync/Notes/from_cloud.txt")).unwrap(), "CLOUD_NOTE");
        coord.shutdown();
    }
}
