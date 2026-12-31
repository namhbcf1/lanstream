//! Sender-only (May 1) system tray + minimize/close-to-tray window manager.
//!
//! The visible UI is reduced to a single ON/OFF button; minimizing or closing the window
//! hides it to the Windows notification area. Clicking the tray icon restores it; its
//! right-click menu can restore or exit the app. All sender functionality keeps running
//! while the window is hidden.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ExtractIconExW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumWindows, GetClassNameW, GetCursorPos, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, LoadIconW, MF_SEPARATOR,
    MF_STRING, MSG, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage,
    IDI_APPLICATION, SW_HIDE, SW_RESTORE, SW_SHOW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_QUIT, WM_RBUTTONUP, WNDCLASSEXW, WS_POPUP,
};

const TRAY_CLASS: &str = "LANStreamTrayHost";
const WM_TRAY_ICON: u32 = WM_APP + 1;
const CMD_SHOW: usize = 1;
const CMD_EXIT: usize = 2;
const CMD_UPDATE: usize = 3;

static STARTED: AtomicBool = AtomicBool::new(false);
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static UPDATE_NOW: AtomicBool = AtomicBool::new(false);
/// Version of the release the tray advertises, or `None` when up to date / unknown.
static UPDATE_VERSION: Mutex<Option<String>> = Mutex::new(None);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn start() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = thread::Builder::new()
        .name("lanstream-tray".to_owned())
        .spawn(|| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                tray_thread();
            }));
        });
}

pub fn quit_requested() -> bool {
    QUIT_REQUESTED.load(Ordering::Acquire)
}

/// True once when the user picked "Cập nhật" in the tray menu.
pub fn take_update_now_request() -> bool {
    UPDATE_NOW.swap(false, Ordering::AcqRel)
}

/// Advertises (or clears, with `None`) an available update in the tray tooltip and menu.
pub fn set_update_available(version: Option<String>) {
    let changed = {
        let mut slot = match UPDATE_VERSION.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *slot == version {
            false
        } else {
            *slot = version;
            true
        }
    };
    if changed {
        update_tray_tip();
    }
}

fn current_update_version() -> Option<String> {
    match UPDATE_VERSION.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn tray_tip_text() -> String {
    match current_update_version() {
        Some(version) => format!("LANStream - có bản cập nhật v{version}"),
        None => "LANStream - Bật/Tắt gửi".to_owned(),
    }
}

fn fill_tip(nid: &mut NOTIFYICONDATAW) {
    for unit in nid.szTip.iter_mut() {
        *unit = 0;
    }
    let tip = wide(&tray_tip_text());
    for (slot, unit) in nid.szTip.iter_mut().take(127).zip(tip.iter()) {
        *slot = *unit;
    }
}

fn update_tray_tip() {
    let raw = TRAY_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    unsafe {
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = HWND(raw as *mut c_void);
        nid.uID = 1;
        nid.uFlags = NIF_TIP;
        fill_tip(&mut nid);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// Hide the main LANStream window to the notification area (keeps sender running).
pub fn hide_main_window() {
    unsafe {
        let hwnd = ensure_main_hwnd();
        if !hwnd.0.is_null() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Restore / focus the main LANStream window from the tray.
pub fn show_main_window() {
    unsafe {
        let hwnd = ensure_main_hwnd();
        if !hwnd.0.is_null() {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

struct FindCtx {
    pid: u32,
    hwnd: isize,
}

unsafe extern "system" fn enum_main_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut FindCtx);
    let mut pid = 0u32;
    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != ctx.pid {
        return BOOL(1);
    }
    let mut class_buf = [0u16; 128];
    let class_len = GetClassNameW(hwnd, &mut class_buf);
    if class_len > 0 {
        let class = String::from_utf16_lossy(&class_buf[..class_len as usize]);
        if class == TRAY_CLASS {
            return BOOL(1);
        }
    }
    let mut title_buf = [0u16; 256];
    let title_len = GetWindowTextW(hwnd, &mut title_buf);
    if title_len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..title_len as usize]);
    if title == "LANStream" || title.starts_with("LANStream [") {
        ctx.hwnd = hwnd.0 as isize;
        return BOOL(0);
    }
    BOOL(1)
}

unsafe fn ensure_main_hwnd() -> HWND {
    let cached = MAIN_HWND.load(Ordering::Acquire);
    if cached != 0 {
        let hwnd = HWND(cached as *mut c_void);
        if IsWindow(hwnd).as_bool() {
            return hwnd;
        }
        MAIN_HWND.store(0, Ordering::Release);
    }
    let mut ctx = FindCtx {
        pid: std::process::id(),
        hwnd: 0,
    };
    let _ = EnumWindows(
        Some(enum_main_window),
        LPARAM(&mut ctx as *mut FindCtx as isize),
    );
    if ctx.hwnd != 0 {
        MAIN_HWND.store(ctx.hwnd, Ordering::Release);
        HWND(ctx.hwnd as *mut c_void)
    } else {
        HWND(null_mut())
    }
}

unsafe fn load_app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    let mut small: windows::Win32::UI::WindowsAndMessaging::HICON = std::mem::zeroed();
    if let Ok(exe) = std::env::current_exe() {
        let path = wide(&exe.to_string_lossy());
        let extracted = ExtractIconExW(PCWSTR(path.as_ptr()), 0, None, Some(&mut small), 1);
        if extracted > 0 && !small.0.is_null() {
            return small;
        }
    }
    LoadIconW(None, IDI_APPLICATION).unwrap_or_else(|_| std::mem::zeroed())
}

unsafe fn show_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let show_label = wide("Hiện LANStream");
    let exit_label = wide("Thoát");
    let update_label = current_update_version().map(|v| wide(&format!("Cập nhật v{v} ngay")));
    let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, PCWSTR(show_label.as_ptr()));
    if let Some(ref label) = update_label {
        let _ = AppendMenuW(menu, MF_STRING, CMD_UPDATE, PCWSTR(label.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR(std::ptr::null()));
    let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, PCWSTR(exit_label.as_ptr()));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    match cmd.0 as usize {
        CMD_SHOW => show_main_window(),
        CMD_UPDATE => on_update_clicked(),
        CMD_EXIT => QUIT_REQUESTED.store(true, Ordering::Release),
        _ => {}
    }
}

fn on_update_clicked() {
    UPDATE_NOW.store(true, Ordering::Release);
    show_main_window();
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                show_main_window();
            } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                CMD_SHOW => show_main_window(),
                CMD_UPDATE => on_update_clicked(),
                CMD_EXIT => QUIT_REQUESTED.store(true, Ordering::Release),
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn tray_thread() {
    let Ok(hmodule) = GetModuleHandleW(None) else {
        return;
    };
    let hinstance = HINSTANCE(hmodule.0);
    let class = wide(TRAY_CLASS);
    let title = wide("LANStream Tray");
    let mut wc = WNDCLASSEXW::default();
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(tray_wnd_proc);
    wc.hInstance = hinstance;
    wc.lpszClassName = PCWSTR(class.as_ptr());
    RegisterClassExW(&wc);

    let hwnd = match CreateWindowExW(
        Default::default(),
        PCWSTR(class.as_ptr()),
        PCWSTR(title.as_ptr()),
        WS_POPUP,
        0,
        0,
        0,
        0,
        None,
        None,
        hinstance,
        None,
    ) {
        Ok(hwnd) => hwnd,
        Err(_) => return,
    };

    TRAY_HWND.store(hwnd.0 as isize, Ordering::Release);
    let hicon = load_app_icon();
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0);
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = hicon;
    fill_tip(&mut nid);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);

    let mut msg: MSG = std::mem::zeroed();
    loop {
        let mut saw_quit = false;
        while PeekMessageW(&mut msg, HWND(null_mut()), 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE)
            .as_bool()
        {
            if msg.message == WM_QUIT {
                saw_quit = true;
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if saw_quit || QUIT_REQUESTED.load(Ordering::Acquire) {
            break;
        }
        // Minimizing the window hides it from the taskbar and leaves only the tray icon.
        let main = ensure_main_hwnd();
        if !main.0.is_null() && IsWindowVisible(main).as_bool() && IsIconic(main).as_bool() {
            let _ = ShowWindow(main, SW_HIDE);
        }
        thread::sleep(Duration::from_millis(50));
    }

    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    TRAY_HWND.store(0, Ordering::Release);
    let _ = DestroyWindow(hwnd);
}
