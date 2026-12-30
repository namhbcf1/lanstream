//! Farm builds render into the shared scene pipeline without a separate taskbar window.
//! Use the compositor flag instead of SW_HIDE, which suspends some event loops.
#[cfg(windows)]
pub fn prepare(prefix: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Ordering::Relaxed) {
        return;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            cb: extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(h: *mut std::ffi::c_void, pid: *mut u32) -> u32;
        fn GetWindowTextW(h: *mut std::ffi::c_void, p: *mut u16, n: i32) -> i32;
        fn GetWindowLongW(h: *mut std::ffi::c_void, field: i32) -> i32;
        fn SetWindowLongW(h: *mut std::ffi::c_void, field: i32, value: i32) -> i32;
    }
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(h: *mut std::ffi::c_void, k: u32, data: *const i32, n: u32)
            -> i32;
    }
    extern "system" fn visit(h: *mut std::ffi::c_void, data: isize) -> i32 {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(h, &mut pid);
        }
        if pid != std::process::id() {
            return 1;
        }
        let mut buf = [0u16; 180];
        let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), 180) };
        let prefix = unsafe { *(data as *const &str) };
        if n <= 0 || !String::from_utf16_lossy(&buf[..n as usize]).starts_with(prefix) {
            return 1;
        }
        unsafe {
            if DwmSetWindowAttribute(h, 13, &1, 4) == 0 {
                let style = GetWindowLongW(h, -20);
                SetWindowLongW(h, -20, (style & !0x40000) | 0x80);
            }
        }
        READY.store(true, Ordering::Relaxed);
        0
    }
    unsafe {
        EnumWindows(visit, (&prefix as *const &str) as isize);
    }
}
#[cfg(not(windows))]
pub fn prepare(_: &str) {}
