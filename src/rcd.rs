use crate::config::{AppConfig, CloudTarget};
use crate::rclone::{kill_process_tree, translate_error, ActiveJobControl};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
const NULL_CONFIG: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
/// 空闲 2 分钟自动退出 rclone rcd，确保托盘待机零额外常驻内存。
const IDLE_SHUTDOWN_SECS: u64 = 120;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(90);
const HTTP_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

static RCD_MANAGER: OnceLock<Arc<RcdManager>> = OnceLock::new();
static RCD_ACTIVE_PID: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone)]
pub struct RcdRoots {
    pub sync_root: String,
    pub storage_root: String,
    pub history_root: String,
    pub history_sync_root: String,
    pub history_storage_root: String,
}

#[derive(Debug, Clone)]
pub struct RcdRpcError {
    pub status: u16,
    pub raw: String,
    /// 请求是否已开始发送到 rcd（用于写操作判断是否可安全回退 CLI 重试）。
    pub submitted: bool,
}

impl RcdRpcError {
    pub fn is_not_found(&self) -> bool {
        let lower = self.raw.to_ascii_lowercase();
        self.status == 404
            || lower.contains("directory not found")
            || lower.contains("object not found")
            || lower.contains("not found")
            || lower.contains("doesn't exist")
            || lower.contains("does not exist")
            || lower.contains("no such file")
    }

    pub fn translated(&self) -> String {
        translate_error(&self.raw)
    }
}

struct RcdInstance {
    exe_path: PathBuf,
    port: u16,
    auth_header: String,
    child: Child,
    registered_remotes: HashSet<String>,
}

impl RcdInstance {
    fn terminate(&mut self) {
        if let Some(pid) = self.child.id() {
            kill_process_tree(pid);
        }
        let _ = self.child.start_kill();
        RCD_ACTIVE_PID.store(0, Ordering::SeqCst);
    }
}

impl Drop for RcdInstance {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Clone)]
struct EndpointHandle {
    port: u16,
    auth_header: String,
}

struct InFlightGuard {
    in_flight: Arc<AtomicUsize>,
    last_used_epoch: Arc<AtomicU64>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // 先刷新最后使用时间再减少计数，防止看门狗在刚离开时误判超期。
        self.last_used_epoch.store(now_secs(), Ordering::SeqCst);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct RcdManager {
    state: Mutex<Option<RcdInstance>>,
    /// 串行化单实例上的 remote 注册，避免并发请求对同一指纹重复发 config/create。
    register_lock: Mutex<()>,
    last_used_epoch: Arc<AtomicU64>,
    in_flight: Arc<AtomicUsize>,
    watchdog_started: std::sync::atomic::AtomicBool,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fnv1a_hex(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for b in part.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn random_hex_16() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("生成本地加速凭据失败: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn rcd_manager() -> Arc<RcdManager> {
    RCD_MANAGER
        .get_or_init(|| {
            Arc::new(RcdManager {
                state: Mutex::new(None),
                register_lock: Mutex::new(()),
                last_used_epoch: Arc::new(AtomicU64::new(0)),
                in_flight: Arc::new(AtomicUsize::new(0)),
                watchdog_started: std::sync::atomic::AtomicBool::new(false),
            })
        })
        .clone()
}

/// 返回当前运行中的 rclone rcd 进程 PID（0 表示未启动或已因空闲自动释放）。
pub fn active_pid() -> u32 {
    RCD_ACTIVE_PID.load(Ordering::SeqCst)
}

/// 在 Windows 上为 rcd 子进程绑定 KILL_ON_JOB_CLOSE 作业对象：
/// 即使主程序异常退出或被强杀，系统内核也会自动终止 rcd，绝不残留后台孤儿进程。
#[cfg(windows)]
fn attach_kill_on_close_job(pid: u32) {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    static JOB_HANDLE: OnceLock<isize> = OnceLock::new();
    let job = *JOB_HANDLE.get_or_init(|| unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return 0;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(h);
            return 0;
        }
        h as isize
    });
    if job == 0 || pid == 0 {
        return;
    }
    unsafe {
        let proc_h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if !proc_h.is_null() {
            let _ = AssignProcessToJobObject(job as *mut _, proc_h);
            CloseHandle(proc_h);
        }
    }
}

/// 同步强清 rclone rcd 进程树（软件退出时调用，不留孤儿进程）。
pub fn shutdown_rcd_blocking() {
    let pid = RCD_ACTIVE_PID.swap(0, Ordering::SeqCst);
    if pid > 0 {
        kill_process_tree(pid);
    }
}

impl RcdManager {
    fn touch(&self) {
        self.last_used_epoch.store(now_secs(), Ordering::SeqCst);
    }

    fn ensure_watchdog(self: &Arc<Self>) {
        if self
            .watchdog_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            loop {
                ticker.tick().await;
                if me.in_flight.load(Ordering::SeqCst) > 0 {
                    continue;
                }
                let last = me.last_used_epoch.load(Ordering::SeqCst);
                if last == 0 || now_secs().saturating_sub(last) < IDLE_SHUTDOWN_SECS {
                    continue;
                }
                let mut guard = me.state.lock().await;
                if me.in_flight.load(Ordering::SeqCst) == 0
                    && now_secs().saturating_sub(me.last_used_epoch.load(Ordering::SeqCst))
                        >= IDLE_SHUTDOWN_SECS
                {
                    if let Some(mut inst) = guard.take() {
                        inst.terminate();
                    }
                }
            }
        });
    }

    async fn ensure_running(self: &Arc<Self>, rclone_exe: &Path) -> Result<EndpointHandle, String> {
        self.ensure_watchdog();
        self.touch();

        let mut guard = self.state.lock().await;
        if let Some(inst) = guard.as_mut() {
            let still_alive = inst.exe_path == rclone_exe
                && matches!(inst.child.try_wait(), Ok(None));
            if still_alive {
                return Ok(EndpointHandle {
                    port: inst.port,
                    auth_header: inst.auth_header.clone(),
                });
            }
            if let Some(mut dead) = guard.take() {
                dead.terminate();
            }
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("分配本地加速端口失败: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("获取本地加速端口失败: {e}"))?
            .port();
        drop(listener);

        let user = "rf";
        let pass = random_hex_16()?;
        let auth_header = format!("Basic {}", BASE64.encode(format!("{user}:{pass}")));

        let mut cmd = Command::new(rclone_exe);
        cmd.args([
            "--config",
            NULL_CONFIG,
            "rcd",
            "--rc-addr",
            &format!("127.0.0.1:{port}"),
            "--rc-user",
            user,
            "--rc-pass",
            &pass,
            "--contimeout",
            "15s",
            "--timeout",
            "60s",
            "--retries",
            "2",
            "--retries-sleep",
            "2s",
            "--low-level-retries",
            "10",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 rclone rcd 加速引擎失败: {e}"))?;
        let pid = child.id().unwrap_or(0);
        #[cfg(windows)]
        attach_kill_on_close_job(pid);
        RCD_ACTIVE_PID.store(pid, Ordering::SeqCst);

        // 轮询发送带随机鉴权头的 rc/noop 确认本进程启动的 rcd 已就绪，防止端口误连其他进程。
        let probe_handle = EndpointHandle {
            port,
            auth_header: auth_header.clone(),
        };
        let noop_body = json!({});
        let mut ready = false;
        for _ in 0..40 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            if http_post_json(&probe_handle, "rc/noop", &noop_body)
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        if !ready {
            if pid > 0 {
                kill_process_tree(pid);
            }
            let _ = child.kill().await;
            RCD_ACTIVE_PID.store(0, Ordering::SeqCst);
            return Err("rclone rcd 本地加速服务启动超时".to_string());
        }

        let handle = EndpointHandle {
            port,
            auth_header: auth_header.clone(),
        };
        *guard = Some(RcdInstance {
            exe_path: rclone_exe.to_path_buf(),
            port,
            auth_header,
            child,
            registered_remotes: HashSet::new(),
        });
        Ok(handle)
    }

    async fn invalidate_instance(&self, bad_port: u16) {
        let mut guard = self.state.lock().await;
        let Some(inst) = guard.as_mut() else {
            return;
        };
        if inst.port != bad_port {
            return;
        }
        let exited = !matches!(inst.child.try_wait(), Ok(None));
        // 仅在子进程确实已退出，或当前没有其他在途请求时才销毁实例，避免单次浏览超时打断并发写操作。
        if exited || self.in_flight.load(Ordering::SeqCst) <= 1 {
            if let Some(mut dead) = guard.take() {
                dead.terminate();
            }
        }
    }

    /// 确保目标存储（及加密包装层）已在 rcd 纯内存中注册，返回三区远端前缀。
    async fn prepare_target(
        self: &Arc<Self>,
        rclone_exe: &Path,
        cfg: &AppConfig,
        target: &CloudTarget,
    ) -> Result<(EndpointHandle, RcdRoots), String> {
        let handle = self.ensure_running(rclone_exe).await?;
        let proto = target.protocol.trim();
        if proto.is_empty() {
            return Err("存储协议不能为空".to_string());
        }
        let clean_dir = target.sanitized_remote_dir();

        // 计算底层目标指纹（配置变动自动换名，不复用旧凭据）。
        let mut base_parts: Vec<String> = vec![proto.to_string()];
        for (k, v) in &target.options {
            let tk = k.trim();
            if !tk.is_empty() && !v.is_empty() {
                base_parts.push(format!("{tk}={v}"));
            }
        }
        let base_refs: Vec<&str> = base_parts.iter().map(String::as_str).collect();
        let base_name = format!("b_{}", fnv1a_hex(&base_refs));

        let base_remote = format!("{base_name}:{clean_dir}");
        let vault_name = if cfg.crypt_enabled {
            let vault_hash = fnv1a_hex(&[
                &base_remote,
                &cfg.crypt_password,
                &cfg.crypt_salt,
                "standard",
                "true",
            ]);
            Some(format!("v_{vault_hash}"))
        } else {
            None
        };

        let all_registered = {
            let guard = self.state.lock().await;
            guard.as_ref().is_some_and(|i| {
                i.port == handle.port
                    && i.registered_remotes.contains(&base_name)
                    && vault_name
                        .as_ref()
                        .is_none_or(|vn| i.registered_remotes.contains(vn))
            })
        };

        if !all_registered {
            let _reg_guard = self.register_lock.lock().await;
            let need_register_base = {
                let guard = self.state.lock().await;
                guard
                    .as_ref()
                    .map(|i| i.port != handle.port || !i.registered_remotes.contains(&base_name))
                    .unwrap_or(true)
            };
            if need_register_base {
                let mut params = serde_json::Map::new();
                for (k, v) in &target.options {
                    let tk = k.trim();
                    if !tk.is_empty() && !v.is_empty() {
                        params.insert(tk.to_string(), Value::String(v.clone()));
                    }
                }
                // 显式要求 rclone 对密码类字段执行 obscure，避免长字母数字明文被误判为已混淆。
                let body = json!({
                    "name": base_name,
                    "type": proto,
                    "parameters": params,
                    "opt": { "obscure": true },
                });
                http_post_json(&handle, "config/create", &body)
                    .await
                    .map_err(|e| format!("初始化加速目标配置失败: {}", e.raw))?;
                let mut guard = self.state.lock().await;
                if let Some(inst) = guard.as_mut() {
                    if inst.port == handle.port {
                        inst.registered_remotes.insert(base_name.clone());
                    }
                }
            }

            if let Some(ref vn) = vault_name {
                let need_register_vault = {
                    let guard = self.state.lock().await;
                    guard
                        .as_ref()
                        .map(|i| i.port != handle.port || !i.registered_remotes.contains(vn))
                        .unwrap_or(true)
                };
                if need_register_vault {
                    let mut params = serde_json::Map::new();
                    params.insert("remote".to_string(), Value::String(base_remote.clone()));
                    params.insert(
                        "filename_encryption".to_string(),
                        Value::String("standard".to_string()),
                    );
                    params.insert(
                        "directory_name_encryption".to_string(),
                        Value::String("true".to_string()),
                    );
                    params.insert(
                        "password".to_string(),
                        Value::String(cfg.crypt_password.clone()),
                    );
                    if !cfg.crypt_salt.is_empty() {
                        params.insert(
                            "password2".to_string(),
                            Value::String(cfg.crypt_salt.clone()),
                        );
                    }
                    let body = json!({
                        "name": vn,
                        "type": "crypt",
                        "parameters": params,
                        "opt": { "obscure": true },
                    });
                    http_post_json(&handle, "config/create", &body)
                        .await
                        .map_err(|e| format!("初始化加速加密层失败: {}", e.raw))?;
                    let mut guard = self.state.lock().await;
                    if let Some(inst) = guard.as_mut() {
                        if inst.port == handle.port {
                            inst.registered_remotes.insert(vn.clone());
                        }
                    }
                }
            }
        }

        let roots = if let Some(vn) = vault_name {
            RcdRoots {
                sync_root: format!("{vn}:sync"),
                storage_root: format!("{vn}:storage"),
                history_root: format!("{vn}:history"),
                history_sync_root: format!("{vn}:history/sync"),
                history_storage_root: format!("{vn}:history/storage"),
            }
        } else {
            let trimmed = base_remote.trim_end_matches('/');
            RcdRoots {
                sync_root: format!("{trimmed}/sync"),
                storage_root: format!("{trimmed}/storage"),
                history_root: format!("{trimmed}/history"),
                history_sync_root: format!("{trimmed}/history/sync"),
                history_storage_root: format!("{trimmed}/history/storage"),
            }
        };

        Ok((handle, roots))
    }

    fn begin_in_flight(&self) -> InFlightGuard {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        self.touch();
        InFlightGuard {
            in_flight: self.in_flight.clone(),
            last_used_epoch: self.last_used_epoch.clone(),
        }
    }

    /// 执行同步轻 RPC（用于 list / mkdir / rmdirs）。
    pub async fn call_sync(
        self: &Arc<Self>,
        rclone_exe: &Path,
        cfg: &AppConfig,
        target: &CloudTarget,
        endpoint: &str,
        build_body: impl Fn(&RcdRoots) -> Value,
    ) -> Result<Value, RcdRpcError> {
        let _guard = self.begin_in_flight();

        let (handle, roots) = self
            .prepare_target(rclone_exe, cfg, target)
            .await
            .map_err(|raw| RcdRpcError {
                status: 0,
                raw,
                submitted: false,
            })?;
        let body = build_body(&roots);
        let res = http_post_json(&handle, endpoint, &body).await;
        if let Err(ref e) = res {
            if e.status == 0 {
                // 仅在底层 TCP 连接断开/进程异常退出时重置实例
                self.invalidate_instance(handle.port).await;
            }
        }
        res
    }

    /// 执行支持中途取消的异步 RPC（用于 movefile / sync/move / deletefile / purge）。
    pub async fn call_cancellable(
        self: &Arc<Self>,
        rclone_exe: &Path,
        cfg: &AppConfig,
        target: &CloudTarget,
        endpoint: &str,
        mut ctrl: Option<(&Arc<ActiveJobControl>, &mut watch::Receiver<bool>)>,
        build_body: impl Fn(&RcdRoots) -> Value,
    ) -> Result<Value, RcdRpcError> {
        if let Some((_, rx)) = ctrl.as_ref() {
            if *rx.borrow() {
                return Err(RcdRpcError {
                    status: 499,
                    raw: "CANCELLED".to_string(),
                    submitted: false,
                });
            }
        }
        let _guard = self.begin_in_flight();

        let (handle, roots) = self
            .prepare_target(rclone_exe, cfg, target)
            .await
            .map_err(|raw| RcdRpcError {
                status: 0,
                raw,
                submitted: false,
            })?;
        // 准备凭据期间若用户点了取消，在真正发送写请求前立刻中止。
        if let Some((_, rx)) = ctrl.as_ref() {
            if *rx.borrow() {
                return Err(RcdRpcError {
                    status: 499,
                    raw: "CANCELLED".to_string(),
                    submitted: false,
                });
            }
        }
        let mut body = build_body(&roots);
        if ctrl.is_none() {
            let res = http_post_json(&handle, endpoint, &body).await;
            if let Err(ref e) = res {
                if e.status == 0 {
                    self.invalidate_instance(handle.port).await;
                }
            }
            return res;
        }

        if let Some(obj) = body.as_object_mut() {
            obj.insert("_async".to_string(), Value::Bool(true));
        }
        let start_res = http_post_json(&handle, endpoint, &body).await;
        let start_val = match start_res {
            Ok(v) => v,
            Err(e) => {
                if e.status == 0 {
                    self.invalidate_instance(handle.port).await;
                }
                return Err(e);
            }
        };
        let Some(job_id) = start_val.get("jobid").and_then(Value::as_u64) else {
            return Err(RcdRpcError {
                status: 0,
                raw: "本地加速引擎未返回有效的异步任务编号".to_string(),
                submitted: true,
            });
        };

        let (_, rx) = ctrl.as_mut().unwrap();
        let mut poll = tokio::time::interval(Duration::from_millis(75));
        loop {
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() || *rx.borrow() {
                        let _ = http_post_json(&handle, "job/stop", &json!({ "jobid": job_id })).await;
                        return Err(RcdRpcError {
                            status: 499,
                            raw: "CANCELLED".to_string(),
                            submitted: true,
                        });
                    }
                }
                _ = poll.tick() => {
                    self.touch();
                    let st = http_post_json(&handle, "job/status", &json!({ "jobid": job_id })).await;
                    let st_val = match st {
                        Ok(v) => v,
                        Err(mut e) => {
                            e.submitted = true;
                            if e.status == 0 {
                                self.invalidate_instance(handle.port).await;
                            }
                            return Err(e);
                        }
                    };
                    let Some(finished) = st_val.get("finished").and_then(Value::as_bool) else {
                        return Err(RcdRpcError {
                            status: 0,
                            raw: "本地加速引擎返回的任务状态缺少 finished 字段".to_string(),
                            submitted: true,
                        });
                    };
                    if finished {
                        if st_val.get("success").and_then(Value::as_bool).unwrap_or(false) {
                            return Ok(st_val.get("output").cloned().unwrap_or(Value::Null));
                        }
                        let err_msg = st_val
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("云端操作失败")
                            .to_string();
                        return Err(RcdRpcError {
                            status: 500,
                            raw: err_msg,
                            submitted: true,
                        });
                    }
                }
            }
        }
    }
}

/// 零第三方依赖的极简本机 HTTP/1.1 JSON POST（仅连接 127.0.0.1 rclone rcd）。
async fn http_post_json(
    handle: &EndpointHandle,
    endpoint: &str,
    body: &Value,
) -> Result<Value, RcdRpcError> {
    let payload = serde_json::to_vec(body).map_err(|e| RcdRpcError {
        status: 0,
        raw: format!("序列化请求失败: {e}"),
        submitted: false,
    })?;
    let mut stream = tokio::time::timeout(
        HTTP_CONNECT_TIMEOUT,
        TcpStream::connect(("127.0.0.1", handle.port)),
    )
    .await
    .map_err(|_| RcdRpcError {
        status: 0,
        raw: "连接本地加速引擎超时".to_string(),
        submitted: false,
    })?
    .map_err(|e| RcdRpcError {
        status: 0,
        raw: format!("连接本地加速引擎失败: {e}"),
        submitted: false,
    })?;

    let req = format!(
        "POST /{endpoint} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        handle.port,
        handle.auth_header,
        payload.len()
    );
    tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(&payload).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| RcdRpcError {
        status: 0,
        raw: "发送本地加速请求超时".to_string(),
        submitted: true,
    })?
    .map_err(|e| RcdRpcError {
        status: 0,
        raw: format!("发送本地请求失败: {e}"),
        submitted: true,
    })?;

    let mut raw = Vec::new();
    let mut limited = stream.take((HTTP_MAX_RESPONSE_BYTES + 1) as u64);
    tokio::time::timeout(HTTP_READ_TIMEOUT, limited.read_to_end(&mut raw))
        .await
        .map_err(|_| RcdRpcError {
            status: 0,
            raw: "等待本地加速引擎响应超时".to_string(),
            submitted: true,
        })?
        .map_err(|e| RcdRpcError {
            status: 0,
            raw: format!("读取本地响应失败: {e}"),
            submitted: true,
        })?;
    if raw.len() > HTTP_MAX_RESPONSE_BYTES {
        return Err(RcdRpcError {
            status: 0,
            raw: "本地加速引擎返回响应超过大小上限（16 MiB）".to_string(),
            submitted: true,
        });
    }

    let split_pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RcdRpcError {
            status: 0,
            raw: "本地加速引擎返回了无效 HTTP 响应".to_string(),
            submitted: true,
        })?;
    let head_str = String::from_utf8_lossy(&raw[..split_pos]);
    let status = head_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 0 {
        return Err(RcdRpcError {
            status: 0,
            raw: "本地加速引擎返回了无效 HTTP 状态码".to_string(),
            submitted: true,
        });
    }

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if key == "content-length" {
                content_length = val.parse::<usize>().ok();
            }
        }
    }

    let raw_body = &raw[split_pos + 4..];
    let body_bytes = if is_chunked {
        decode_chunked_body(raw_body).map_err(|msg| RcdRpcError {
            status: 0,
            raw: msg,
            submitted: true,
        })?
    } else if let Some(expected_len) = content_length {
        if raw_body.len() < expected_len {
            return Err(RcdRpcError {
                status: 0,
                raw: "本地加速引擎响应体不完整，连接可能提前中断".to_string(),
                submitted: true,
            });
        }
        raw_body[..expected_len].to_vec()
    } else {
        raw_body.to_vec()
    };

    if (200..300).contains(&status) {
        let trimmed = body_bytes
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .is_some();
        if !trimmed {
            return Ok(Value::Null);
        }
        let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|e| RcdRpcError {
            status: 0,
            raw: format!("解析本地加速引擎 JSON 响应失败: {e}"),
            submitted: true,
        })?;
        return Ok(parsed);
    }

    let parsed_err = serde_json::from_slice::<Value>(&body_bytes).ok();
    let err_msg = parsed_err
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| String::from_utf8_lossy(&body_bytes).trim().to_string());
    Err(RcdRpcError {
        status,
        raw: if err_msg.is_empty() {
            format!("HTTP {status}")
        } else {
            err_msg
        },
        submitted: true,
    })
}

fn decode_chunked_body(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let crlf = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "本地加速引擎 chunked 响应缺少块长度边界".to_string())?;
        let size_hex = String::from_utf8_lossy(&data[..crlf]);
        let clean_hex = size_hex.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(clean_hex, 16)
            .map_err(|_| "本地加速引擎 chunked 响应长度非法".to_string())?;
        data = &data[crlf + 2..];
        if len == 0 {
            if !data.starts_with(b"\r\n") && !data.windows(4).any(|w| w == b"\r\n\r\n") {
                return Err("本地加速引擎 chunked 响应缺少结束边界".to_string());
            }
            return Ok(out);
        }
        let Some(chunk_end) = len.checked_add(2) else {
            return Err("本地加速引擎 chunked 响应长度溢出".to_string());
        };
        if data.len() < chunk_end {
            return Err("本地加速引擎 chunked 响应被截断".to_string());
        }
        out.extend_from_slice(&data[..len]);
        if &data[len..chunk_end] != b"\r\n" {
            return Err("本地加速引擎 chunked 响应块尾格式异常".to_string());
        }
        data = &data[chunk_end..];
    }
}
