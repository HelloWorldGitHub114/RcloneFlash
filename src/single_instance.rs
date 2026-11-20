use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub enum AcquireResult {
    Primary(SingleInstanceGuard),
    SecondaryNotified,
}

pub struct SingleInstanceGuard {
    #[cfg(windows)]
    mutex_handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    pipe_name_utf16: Vec<u16>,
    #[cfg(unix)]
    sock_path: std::path::PathBuf,
    #[cfg(unix)]
    _lock_file: std::fs::File,
    stopped: Arc<AtomicBool>,
}

#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
            let h = CreateFileW(
                self.pipe_name_utf16.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                CloseHandle(h);
            }
            if !self.mutex_handle.is_null() {
                CloseHandle(self.mutex_handle);
            }
        }
        #[cfg(unix)]
        {
            let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
            let _ = std::fs::remove_file(&self.sock_path);
        }
    }
}

fn fnv1a_scope_hash(data_dir: &Path) -> String {
    let norm = std::fs::canonicalize(data_dir)
        .unwrap_or_else(|_| data_dir.to_path_buf())
        .to_string_lossy()
        .to_ascii_lowercase();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in norm.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn acquire_or_signal<F>(data_dir: &Path, on_wake: F) -> AcquireResult
where
    F: Fn() + Send + Sync + 'static,
{
    #[cfg(windows)]
    {
        acquire_windows(data_dir, on_wake)
    }
    #[cfg(unix)]
    {
        acquire_unix(data_dir, on_wake)
    }
}

#[cfg(windows)]
fn acquire_windows<F>(data_dir: &Path, on_wake: F) -> AcquireResult
where
    F: Fn() + Send + Sync + 'static,
{
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, GENERIC_WRITE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_TYPE_BYTE,
        PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let tag = fnv1a_scope_hash(data_dir);
    let mutex_name = to_wide_null(&format!("Local\\RcloneFlash_Lock_{tag}"));
    let pipe_name = to_wide_null(&format!("\\\\.\\pipe\\RcloneFlash_Pipe_{tag}"));

    let mutex_handle = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    if !mutex_handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(mutex_handle) };
        for _ in 0..12 {
            let h = unsafe {
                CreateFileW(
                    pipe_name.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                let msg = b"SHOW\n";
                let mut written: u32 = 0;
                unsafe {
                    WriteFile(
                        h,
                        msg.as_ptr(),
                        msg.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    CloseHandle(h);
                }
                return AcquireResult::SecondaryNotified;
            }
            unsafe { WaitNamedPipeW(pipe_name.as_ptr(), 80) };
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        return AcquireResult::SecondaryNotified;
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_bg = stopped.clone();
    let pipe_bg = pipe_name.clone();
    std::thread::spawn(move || {
        while !stopped_bg.load(Ordering::SeqCst) {
            let h_pipe = unsafe {
                CreateNamedPipeW(
                    pipe_bg.as_ptr(),
                    PIPE_ACCESS_INBOUND,
                    PIPE_TYPE_BYTE | PIPE_WAIT,
                    8,
                    256,
                    256,
                    0,
                    std::ptr::null(),
                )
            };
            if h_pipe == INVALID_HANDLE_VALUE || h_pipe.is_null() {
                std::thread::sleep(std::time::Duration::from_millis(120));
                continue;
            }

            let connected = unsafe { ConnectNamedPipe(h_pipe, std::ptr::null_mut()) };
            if stopped_bg.load(Ordering::SeqCst) {
                unsafe { CloseHandle(h_pipe) };
                break;
            }
            if connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED {
                let mut buf = [0u8; 64];
                let mut read_len: u32 = 0;
                let ok = unsafe {
                    ReadFile(
                        h_pipe,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut read_len,
                        std::ptr::null_mut(),
                    )
                };
                if ok != 0 && read_len > 0 {
                    let cmd = String::from_utf8_lossy(&buf[..read_len as usize]);
                    if cmd.contains("SHOW") {
                        on_wake();
                    }
                }
                unsafe { DisconnectNamedPipe(h_pipe) };
            }
            unsafe { CloseHandle(h_pipe) };
        }
    });

    AcquireResult::Primary(SingleInstanceGuard {
        mutex_handle,
        pipe_name_utf16: pipe_name,
        stopped,
    })
}

#[cfg(unix)]
fn acquire_unix<F>(data_dir: &Path, on_wake: F) -> AcquireResult
where
    F: Fn() + Send + Sync + 'static,
{
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};

    let _ = std::fs::create_dir_all(data_dir);
    let tag = fnv1a_scope_hash(data_dir);
    let sock_path = std::env::temp_dir().join(format!("rcloneflash_{tag}.sock"));
    let lock_path = std::env::temp_dir().join(format!("rcloneflash_{tag}.lock"));

    let lock_file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(_) => {
            if let Ok(mut stream) = UnixStream::connect(&sock_path) {
                let _ = stream.write_all(b"SHOW\n");
            }
            return AcquireResult::SecondaryNotified;
        }
    };

    let lock_ok = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if !lock_ok {
        for _ in 0..12 {
            if let Ok(mut stream) = UnixStream::connect(&sock_path) {
                let _ = stream.write_all(b"SHOW\n");
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        return AcquireResult::SecondaryNotified;
    }

    let _ = std::fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(_) => return AcquireResult::SecondaryNotified,
    };

    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_bg = stopped.clone();
    std::thread::spawn(move || {
        for stream_res in listener.incoming() {
            if stopped_bg.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(mut stream) = stream_res {
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf) {
                    if n > 0 && String::from_utf8_lossy(&buf[..n]).contains("SHOW") {
                        on_wake();
                    }
                }
            }
        }
    });

    AcquireResult::Primary(SingleInstanceGuard {
        sock_path,
        _lock_file: lock_file,
        stopped,
    })
}
