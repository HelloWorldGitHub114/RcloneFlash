#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

fn main() {
    rclone_flash_lib::run();
}

#[cfg(test)]
mod tests {
    use rclone_flash_lib::build_webview_browser_args;
    use rclone_flash_lib::config::{
        append_history, load_config, normalize_config, save_config, trim_history, AppConfig,
        CloudTarget, SyncFolder, SyncMode, SyncRecord,
    };
    #[cfg(windows)]
    use rclone_flash_lib::dpapi::{protect_bytes, unprotect_bytes};
    use rclone_flash_lib::rclone::{
        cleanup_target_history_with_age, find_rclone_exe, import_rclone_conf_file,
        list_remote_files, load_rclone_providers, probe_rclone_info,
        restore_from_remote_with_progress, run_bisync_with_progress, run_sync_with_progress,
        test_target_connection, translate_error, ActiveJobControl,
    };
    use rclone_flash_lib::single_instance::{acquire_or_signal, AcquireResult};
    use rclone_flash_lib::sync_engine::{
        is_periodic_sync_due, now_epoch_secs, EngineEvent, SyncCoordinator,
    };
    use rclone_flash_lib::watcher::{WatchedFolder, WatcherController};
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
            sync_mode: SyncMode::SyncArchive,
            options: BTreeMap::new(),
        };
        assert_eq!(target.sanitized_remote_dir(), "E:/Backup/MyVault");
        target.protocol = "s3".into();
        target.remote_dir = "/my-bucket/Sub\\Dir/".into();
        assert_eq!(target.sanitized_remote_dir(), "my-bucket/Sub/Dir");

        // 允许先保存托盘等设置，再补齐文件夹和存储目标。
        let minimal_tray_cfg = AppConfig {
            minimize_to_tray: true,
            archive_retention_days: 14,
            ..AppConfig::default()
        };
        assert!(!minimal_tray_cfg.is_ready());
        save_config(&root, &minimal_tray_cfg).unwrap();
        let reloaded_min = load_config(&root).unwrap();
        assert!(reloaded_min.minimize_to_tray);
        assert_eq!(reloaded_min.archive_retention_days, 14);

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
        cfg.archive_retention_days = 0;
        assert_eq!(cfg.clamped_retention_days(), 0);
        cfg.archive_retention_days = 9999;
        assert_eq!(cfg.clamped_retention_days(), 3650);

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
                "[my_dav]\ntype = webdav\nurl = http://127.0.0.1:9999/\nuser = alice\npass = {obs}\n\n[skip_crypt]\ntype = crypt\nremote = my_dav:secret\n"
            ),
        )
        .unwrap();
        let imported = import_rclone_conf_file(&conf_path).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "my_dav");
        assert_eq!(imported[0].protocol, "webdav");
        assert_eq!(imported[0].sync_mode, SyncMode::SyncMirror);
        assert_eq!(imported[0].opt("pass"), "my_webdav_pw");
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
            sync_mode: SyncMode::SyncArchive,
            options: BTreeMap::from([
                ("url".into(), format!("http://{dav_addr}/")),
                ("vendor".into(), "other".into()),
                ("user".into(), "u_dav".into()),
                ("pass".into(), "p_dav".into()),
            ]),
        };

        let s3_target = CloudTarget {
            id: "s3_1".into(),
            name: "S3对象存储".into(),
            enabled: true,
            protocol: "s3".into(),
            remote_dir: "testbucket/FlashVault".into(),
            sync_mode: SyncMode::SyncArchive,
            options: BTreeMap::from([
                ("provider".into(), "Other".into()),
                ("endpoint".into(), format!("http://{s3_addr}")),
                ("access_key_id".into(), "ak_test_123".into()),
                ("secret_access_key".into(), "sk_secret_456".into()),
            ]),
        };

        let sftp_target = CloudTarget {
            id: "sftp1".into(),
            name: "SFTP备份".into(),
            enabled: true,
            protocol: "sftp".into(),
            remote_dir: "FlashVault".into(),
            sync_mode: SyncMode::Copy,
            options: BTreeMap::from([
                ("host".into(), "127.0.0.1".into()),
                ("port".into(), sftp_port.to_string()),
                ("user".into(), "u_sftp".into()),
                ("pass".into(), "p_sftp".into()),
            ]),
        };

        let local_target = CloudTarget {
            id: "loc1".into(),
            name: "本地备份盘".into(),
            enabled: true,
            protocol: "local".into(),
            remote_dir: local_bak_dir.to_string_lossy().to_string(),
            sync_mode: SyncMode::SyncArchive,
            options: BTreeMap::new(),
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
            sync_mode: SyncMode::Copy,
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

        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        cleanup_target_history_with_age(&cfg, &local_target, "1s")
            .await
            .expect("cleanup_target_history_with_age failed");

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

        // 检查周期关闭和到期补漏的时间边界。
        assert!(!is_periodic_sync_due(10_000, 0, 0));
        assert!(!is_periodic_sync_due(1_000, 950, 1));
        assert!(is_periodic_sync_due(1_000, 900, 1));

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
            sync_mode: SyncMode::SyncMirror,
            options: BTreeMap::new(),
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
            id: id.into(), name: name.into(), local_dir: dir.display().to_string(),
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
}
