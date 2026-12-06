use crate::cli::execute_action_via_coordinator;
use crate::config::{write_file_atomic, AppConfig};
use crate::sync_engine::SyncCoordinator;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const IPC_FILENAME: &str = "ipc.json";
const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcDescriptor {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    token: String,
    action: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub struct IpcServerGuard {
    desc_path: PathBuf,
    pid: u32,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        // 仅当磁盘上的 ipc.json 属于当前进程时清理，避免误删新实例刚写出的文件。
        if let Ok(raw) = fs::read(&self.desc_path) {
            if let Ok(desc) = serde_json::from_slice::<IpcDescriptor>(&raw) {
                if desc.pid == self.pid {
                    let _ = fs::remove_file(&self.desc_path);
                }
            }
        }
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_ipc_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).map_err(|e| format!("生成 IPC 令牌失败: {e}"))?;
    let mut out = String::with_capacity(64);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// 在托盘/主进程内启动本机回环随机端口 IPC，供 `RcloneFlash cli` 复用同步锁并实时刷新界面。
pub async fn start_ipc_server<F>(
    coord: Arc<SyncCoordinator>,
    on_config_changed: F,
) -> Result<IpcServerGuard, String>
where
    F: Fn(AppConfig) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定本机 IPC 端口失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取本机 IPC 端口失败: {e}"))?
        .port();
    let token = generate_ipc_token()?;
    let pid = std::process::id();
    let desc = IpcDescriptor {
        pid,
        port,
        token: token.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let desc_path = coord.data_dir.join(IPC_FILENAME);
    let bytes = serde_json::to_vec_pretty(&desc)
        .map_err(|e| format!("序列化 ipc.json 失败: {e}"))?;
    write_file_atomic(&desc_path, &bytes, true)?;

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let cb = Arc::new(on_config_changed);
    let expected_token = Arc::new(token);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let coord_c = coord.clone();
                    let cb_c = cb.clone();
                    let tok_c = expected_token.clone();
                    tokio::spawn(async move {
                        handle_ipc_conn(stream, coord_c, tok_c, cb_c).await;
                    });
                }
            }
        }
    });

    Ok(IpcServerGuard {
        desc_path,
        pid,
        shutdown_tx: Some(shutdown_tx),
    })
}

async fn handle_ipc_conn<F>(
    stream: TcpStream,
    coord: Arc<SyncCoordinator>,
    expected_token: Arc<String>,
    on_config_changed: Arc<F>,
) where
    F: Fn(AppConfig) + Send + Sync + 'static,
{
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = Vec::new();
    let read_res = tokio::time::timeout(Duration::from_secs(10), async {
        let mut total = 0usize;
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                total += pos + 1;
                if total > MAX_IPC_LINE_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "IPC 请求超过 1 MiB 上限",
                    ));
                }
                line.extend_from_slice(&chunk[..pos]);
                reader.consume(pos + 1);
                break;
            }
            total += chunk.len();
            if total > MAX_IPC_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "IPC 请求超过 1 MiB 上限",
                ));
            }
            line.extend_from_slice(chunk);
            let n = chunk.len();
            reader.consume(n);
        }
        Ok::<(), std::io::Error>(())
    })
    .await;

    let resp = match read_res {
        Ok(Ok(())) => match serde_json::from_slice::<IpcRequest>(&line) {
            Ok(req) => {
                if !constant_time_eq(&req.token, &expected_token) {
                    IpcResponse {
                        ok: false,
                        data: None,
                        error: Some("IPC 令牌校验失败".to_string()),
                    }
                } else if req.action == "ping" {
                    IpcResponse {
                        ok: true,
                        data: Some(serde_json::json!({
                            "pid": std::process::id(),
                            "version": env!("CARGO_PKG_VERSION"),
                        })),
                        error: None,
                    }
                } else {
                    match execute_action_via_coordinator(&coord, &req.action, req.params, |cfg| {
                        on_config_changed(cfg);
                    })
                    .await
                    {
                        Ok(data) => IpcResponse {
                            ok: true,
                            data: Some(data),
                            error: None,
                        },
                        Err(err) => IpcResponse {
                            ok: false,
                            data: None,
                            error: Some(err),
                        },
                    }
                }
            }
            Err(_) => IpcResponse {
                ok: false,
                data: None,
                error: Some("无效的 IPC JSON 请求".to_string()),
            },
        },
        _ => IpcResponse {
            ok: false,
            data: None,
            error: Some("读取 IPC 请求超时或数据过大".to_string()),
        },
    };

    if let Ok(mut out) = serde_json::to_vec(&resp) {
        out.push(b'\n');
        let _ = write_half.write_all(&out).await;
        let _ = write_half.flush().await;
    }
}

/// 尝试将 CLI 指令转发给正在运行的主进程/托盘实例；若未运行则返回 None 并自动清理失效的 ipc.json。
pub async fn try_call_running_instance(
    data_dir: &Path,
    action: &str,
    params: Value,
) -> Option<Result<Value, String>> {
    let desc_path = data_dir.join(IPC_FILENAME);
    let raw = fs::read(&desc_path).ok()?;
    let desc: IpcDescriptor = match serde_json::from_slice(&raw) {
        Ok(d) => d,
        Err(_) => {
            let _ = fs::remove_file(&desc_path);
            return None;
        }
    };

    let mut stream = match tokio::time::timeout(
        Duration::from_millis(800),
        TcpStream::connect(("127.0.0.1", desc.port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        _ => {
            // 残留的失效 ipc.json（例如异常断电退出），清理后回退 CLI 独立模式。
            let _ = fs::remove_file(&desc_path);
            return None;
        }
    };

    let req = IpcRequest {
        token: desc.token,
        action: action.to_string(),
        params,
    };
    let mut payload = match serde_json::to_vec(&req) {
        Ok(v) => v,
        Err(e) => return Some(Err(format!("序列化请求失败: {e}"))),
    };
    payload.push(b'\n');

    if stream.write_all(&payload).await.is_err() || stream.flush().await.is_err() {
        return None;
    }

    let timeout_secs = match action {
        "sync" => 1800,
        "target.test" => 90,
        _ => 20,
    };
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    match tokio::time::timeout(Duration::from_secs(timeout_secs), reader.read_line(&mut resp_line))
        .await
    {
        Ok(Ok(n)) if n > 0 => match serde_json::from_str::<IpcResponse>(&resp_line) {
            Ok(resp) if resp.ok => Some(Ok(resp.data.unwrap_or(Value::Null))),
            Ok(resp) => Some(Err(resp
                .error
                .unwrap_or_else(|| "主进程执行命令失败".to_string()))),
            Err(e) => Some(Err(format!("解析主进程响应失败: {e}"))),
        },
        _ => Some(Err("等待运行中的 RcloneFlash 主进程响应超时".to_string())),
    }
}
