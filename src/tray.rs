use std::path::Path;
use tauri::menu::Menu;
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Runtime};

static TRAY_ICON_16: &[u8] = include_bytes!("../icons/tray_16.rgba");
#[cfg(windows)]
static TRAY_ICON_20: &[u8] = include_bytes!("../icons/tray_20.rgba");
#[cfg(windows)]
static TRAY_ICON_24: &[u8] = include_bytes!("../icons/tray_24.rgba");
static TRAY_ICON_32: &[u8] = include_bytes!("../icons/tray_32.rgba");

pub const TRAY_ID: &str = "rcloneflash-tray";

#[cfg(windows)]
fn pick_tray_rgba() -> (&'static [u8], u32) {
    let sm_cx = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows_sys::Win32::UI::WindowsAndMessaging::SM_CXSMICON,
        )
    };
    match sm_cx {
        ..=16 => (TRAY_ICON_16, 16),
        17..=20 => (TRAY_ICON_20, 20),
        21..=24 => (TRAY_ICON_24, 24),
        _ => (TRAY_ICON_32, 32),
    }
}

#[cfg(not(windows))]
fn pick_tray_rgba() -> (&'static [u8], u32) {
    let _ = TRAY_ICON_16;
    (TRAY_ICON_32, 32)
}

pub fn load_tauri_window_icon() -> Option<tauri::image::Image<'static>> {
    let _ = TRAY_ICON_16;
    Some(tauri::image::Image::new(TRAY_ICON_32, 32, 32))
}

pub fn setup_tray<R: Runtime, FShow, FSync, FQuit>(
    app: &AppHandle<R>,
    visible: bool,
    on_show: FShow,
    on_sync: FSync,
    on_quit: FQuit,
) -> tauri::Result<TrayIcon<R>>
where
    FShow: Fn(&AppHandle<R>) + Send + Sync + Clone + 'static,
    FSync: Fn(&AppHandle<R>) + Send + Sync + Clone + 'static,
    FQuit: Fn(&AppHandle<R>) + Send + Sync + Clone + 'static,
{
    use tauri::menu::MenuItem;

    let show_item = MenuItem::with_id(app, "show", "打开 RcloneFlash", true, None::<&str>)?;
    let sync_item = MenuItem::with_id(app, "sync_now", "立即同步", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "彻底退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &sync_item, &quit_item])?;

    let (bytes, size) = pick_tray_rgba();
    let icon = tauri::image::Image::new(bytes, size, size);

    let show_click = on_show.clone();
    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("RcloneFlash")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_click(tray.app_handle());
            }
        })
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => on_show(app),
            "sync_now" => on_sync(app),
            "quit" => on_quit(app),
            _ => {}
        })
        .build(app)?;

    let _ = tray.set_visible(visible);
    Ok(tray)
}

pub fn set_tray_visible<R: Runtime>(app: &AppHandle<R>, visible: bool) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(visible);
    }
}

pub fn apply_sharp_win32_window_icons<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            use windows_sys::Win32::Foundation::HWND;
            use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON,
                LR_SHARED, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_SETICON,
            };

            let raw_hwnd = hwnd.0 as HWND;
            unsafe {
                let hmod = GetModuleHandleW(std::ptr::null());
                let res_id = 32512usize as *const u16;
                let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
                let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);
                let lg_w = GetSystemMetrics(SM_CXICON).max(32);
                let lg_h = GetSystemMetrics(SM_CYICON).max(32);

                let small_icon = LoadImageW(hmod, res_id, IMAGE_ICON, sm_w, sm_h, LR_SHARED);
                if !small_icon.is_null() {
                    SendMessageW(raw_hwnd, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
                }
                let big_icon = LoadImageW(hmod, res_id, IMAGE_ICON, lg_w, lg_h, LR_SHARED);
                if !big_icon.is_null() {
                    SendMessageW(raw_hwnd, WM_SETICON, ICON_BIG as usize, big_icon as isize);
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

pub fn open_folder_in_explorer(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_dir() {
        return Err("目录不存在，无法打开".to_string());
    }
    #[cfg(windows)]
    let prog = "explorer";
    #[cfg(not(windows))]
    let prog = "xdg-open";

    std::process::Command::new(prog)
        .arg(trimmed)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("无法打开文件夹: {e}"))?;
    Ok(())
}
