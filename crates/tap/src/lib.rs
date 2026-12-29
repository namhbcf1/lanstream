#![allow(non_snake_case, non_camel_case_types, dead_code)]

use lanstream_shm::{
    ShmAudioWriter, ShmPacketWriter, ShmVideoWriter, MAX_COMPRESSED_PACKET_BYTES,
    MAX_VIDEO_HEIGHT, MAX_VIDEO_WIDTH, VIDEO_CODEC_AV1, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC,
};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const DLL_PROCESS_DETACH: u32 = 0;
const DLL_PROCESS_ATTACH: u32 = 1;
const PAGE_READWRITE: u32 = 0x04;

const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D;
const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550;
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B;

const AV_PIX_FMT_YUV420P: i32 = 0;
const AV_PIX_FMT_YUV444P: i32 = 5;
const AV_PIX_FMT_YUVJ420P: i32 = 12;
const AV_PIX_FMT_YUVJ444P: i32 = 14;
const AV_PIX_FMT_NV12: i32 = 23;
const AV_PIX_FMT_YUV420P10LE: i32 = 62;
const AV_PIX_FMT_P010LE: i32 = 158;

const SDL_AUDIO_S16LSB: u16 = 0x8010;
const SDL_AUDIO_F32LSB: u16 = 0x8120;

const GWL_STYLE: i32 = -16;
const GWL_EXSTYLE: i32 = -20;
const WS_CHILD: isize = 0x4000_0000;
const WS_EX_TRANSPARENT: isize = 0x0000_0020;
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
const WS_EX_LAYERED: isize = 0x0008_0000;
const WS_EX_NOACTIVATE: isize = 0x0800_0000;
const LWA_ALPHA: u32 = 0x0000_0002;
const SW_HIDE: i32 = 0;
const SW_SHOWNOACTIVATE: i32 = 4;
const HWND_BOTTOM: isize = 1;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const HWND_MESSAGE_ISIZE: isize = -3;

#[repr(C)]
struct ImageImportDescriptor {
    original_first_thunk: u32,
    time_date_stamp: u32,
    forwarder_chain: u32,
    name: u32,
    first_thunk: u32,
}

#[repr(C)]
struct SdlAudioSpec {
    freq: i32,
    format: u16,
    channels: u8,
    silence: u8,
    samples: u16,
    padding: u16,
    size: u32,
    callback: *const c_void,
    userdata: *mut c_void,
}

#[repr(C)]
struct AVFrameRaw {
    data: [*mut u8; 8],
    linesize: [i32; 8],
    extended_data: *mut *mut u8,
    width: i32,
    height: i32,
    nb_samples: i32,
    format: i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn DisableThreadLibraryCalls(hLibModule: *mut c_void) -> i32;
    fn GetEnvironmentVariableW(lpName: *const u16, lpBuffer: *mut u16, nSize: u32) -> u32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *const c_void;
    fn VirtualProtect(
        lpAddress: *mut c_void,
        dwSize: usize,
        flNewProtect: u32,
        lpflOldProtect: *mut u32,
    ) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentProcess() -> *mut c_void;
    fn SetPriorityClass(hProcess: *mut c_void, dwPriorityClass: u32) -> i32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
}

const HIGH_PRIORITY_CLASS: u32 = 0x0000_0080;
const UDP_SO_RCVBUF_TARGET: i32 = 16 * 1024 * 1024;
const SOL_SOCKET: i32 = 0xFFFF;
const SO_RCVBUF: i32 = 0x1002;

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(lpEnumFunc: extern "system" fn(*mut c_void, isize) -> i32, lParam: isize) -> i32;
    fn GetWindowThreadProcessId(hWnd: *mut c_void, lpdwProcessId: *mut u32) -> u32;
    fn GetWindowLongPtrW(hWnd: *mut c_void, nIndex: i32) -> isize;
    fn SetWindowLongPtrW(hWnd: *mut c_void, nIndex: i32, dwNewLong: isize) -> isize;
    fn SetLayeredWindowAttributes(hwnd: *mut c_void, crKey: u32, bAlpha: u8, dwFlags: u32) -> i32;
    fn IsIconic(hWnd: *mut c_void) -> i32;
    fn SetWindowPos(
        hWnd: *mut c_void,
        hWndInsertAfter: isize,
        X: i32,
        Y: i32,
        cx: i32,
        cy: i32,
        uFlags: u32,
    ) -> i32;
}

static VCAM_MODE_ENABLED: AtomicBool = AtomicBool::new(false);
static CLOAK_WINDOW_ENABLED: AtomicBool = AtomicBool::new(false);
static MUTE_LOCAL_SPEAKERS: AtomicBool = AtomicBool::new(false);
static RUNTIME_HOOKED: AtomicBool = AtomicBool::new(false);
static CLOAKER_STARTED: AtomicBool = AtomicBool::new(false);
static TARGET_FPS: AtomicU32 = AtomicU32::new(60);
static LOGGED_HOOKS_OK: AtomicBool = AtomicBool::new(false);
static LOGGED_FIRST_VIDEO: AtomicBool = AtomicBool::new(false);
static LOGGED_HW_XFER_FAIL: AtomicBool = AtomicBool::new(false);
static LOGGED_UNSUPPORTED_FMT: AtomicBool = AtomicBool::new(false);
static LOGGED_AUDIO_OPEN: AtomicBool = AtomicBool::new(false);
static LOGGED_FIRST_AUDIO_CHUNK: AtomicBool = AtomicBool::new(false);
static LOGGED_FIRST_AUDIO_SIGNAL: AtomicBool = AtomicBool::new(false);
static LOGGED_FIRST_PACKET: AtomicBool = AtomicBool::new(false);
static LOGGED_UDP_RCVBUF_UPGRADED: AtomicBool = AtomicBool::new(false);

fn qpc_now_us() -> u64 {
    unsafe {
        let mut freq = 0i64;
        let mut now = 0i64;
        if QueryPerformanceFrequency(&mut freq) == 0 || freq <= 0 || QueryPerformanceCounter(&mut now) == 0 {
            return lanstream_shm::unix_now_ms().saturating_mul(1000);
        }
        ((now as u128 * 1_000_000u128) / (freq as u128)) as u64
    }
}

fn maybe_log_hooks_installed() {
    if RUNTIME_HOOKED.load(Ordering::Acquire) && !LOGGED_HOOKS_OK.swap(true, Ordering::AcqRel) {
        let cloak = CLOAK_WINDOW_ENABLED.load(Ordering::Acquire);
        let mute_local = MUTE_LOCAL_SPEAKERS.load(Ordering::Acquire);
        let fps = TARGET_FPS.load(Ordering::Relaxed);
        lanstream_shm::append_diag_event(
            "lanstream_tap",
            "INFO",
            "TapHooksInstalled",
            &format!("Moonlight tap hooks active (cloak={cloak} target_fps={fps})"),
            &format!("{{\"cloak\":{cloak},\"mute_local\":{mute_local},\"fps\":{fps}}}"),
        );
    }
}

fn note_first_video_frame(ok: bool, w: u32, h: u32, fps: u32, pix_fmt: i32) {
    maybe_log_hooks_installed();
    if ok && !LOGGED_FIRST_VIDEO.swap(true, Ordering::AcqRel) {
        lanstream_shm::append_diag_event(
            "lanstream_tap",
            "INFO",
            "TapFirstVideoFrame",
            &format!("Moonlight tap streaming {w}x{h} @ {fps} FPS (pix_fmt={pix_fmt}) to SHM"),
            &format!("{{\"width\":{w},\"height\":{h},\"fps\":{fps},\"pix_fmt\":{pix_fmt}}}"),
        );
    }
}

static ORIG_SDL_SET_MAIN_READY: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_INIT_SUBSYSTEM: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_OPEN_AUDIO_DEVICE: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_QUEUE_AUDIO: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_UPDATE_YUV_TEXTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_UPDATE_NV_TEXTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_CONVERT_PIXELS: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_RENDER_CLEAR: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_RENDER_COPY: AtomicUsize = AtomicUsize::new(0);
static ORIG_SDL_RENDER_PRESENT: AtomicUsize = AtomicUsize::new(0);
static ORIG_AVCODEC_RECEIVE_FRAME: AtomicUsize = AtomicUsize::new(0);
static ORIG_AVCODEC_RECEIVE_FRAME_FLAGS: AtomicUsize = AtomicUsize::new(0);
static ORIG_AVCODEC_SEND_PACKET: AtomicUsize = AtomicUsize::new(0);

static ORIG_CREATE_WINDOW_EX_W: AtomicUsize = AtomicUsize::new(0);
static ORIG_SHOW_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_FOREGROUND_WINDOW: AtomicUsize = AtomicUsize::new(0);
static ORIG_CLIP_CURSOR: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_CAPTURE: AtomicUsize = AtomicUsize::new(0);
static ORIG_SET_WINDOW_POS: AtomicUsize = AtomicUsize::new(0);
static ORIG_SETSOCKOPT: AtomicUsize = AtomicUsize::new(0);

static AVUTIL_FRAME_ALLOC: AtomicUsize = AtomicUsize::new(0);
static AVUTIL_FRAME_UNREF: AtomicUsize = AtomicUsize::new(0);
static AVUTIL_HWFRAME_TRANSFER: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static IN_AVCODEC_HOOK: Cell<bool> = const { Cell::new(false) };
    static IN_WINDOW_HOOK: Cell<bool> = const { Cell::new(false) };
}

mod ultra;
struct TapVideoState {
    ultra: ultra::Scaler,
    writer: Option<ShmVideoWriter>,
    sw_frame: *mut AVFrameRaw,
    scratch_y: Vec<u8>,
    scratch_uv: Vec<u8>,
}

unsafe impl Send for TapVideoState {}

struct TapAudioState {
    writer: Option<ShmAudioWriter>,
    dev_id: u32,
    freq: i32,
    format: u16,
    channels: u8,
    pcm_scratch: Vec<i16>,
    silence_buf: Vec<u8>,
}

static VIDEO_STATE: OnceLock<Mutex<TapVideoState>> = OnceLock::new();
static AUDIO_STATE: OnceLock<Mutex<TapAudioState>> = OnceLock::new();
static PACKET_STATE: OnceLock<Mutex<Option<ShmPacketWriter>>> = OnceLock::new();

fn with_packet_writer<F: FnOnce(&ShmPacketWriter)>(f: F) {
    let lock = PACKET_STATE.get_or_init(|| Mutex::new(ShmPacketWriter::open_default().ok()));
    if let Ok(guard) = lock.lock() {
        if let Some(ref writer) = *guard {
            f(writer);
        }
    }
}

fn with_video_state<F: FnOnce(&mut TapVideoState)>(f: F) {
    let lock = VIDEO_STATE.get_or_init(|| {
        Mutex::new(TapVideoState {
            ultra: ultra::Scaler::default(),
            writer: ShmVideoWriter::open_default().ok(),
            sw_frame: null_mut(),
            scratch_y: Vec::new(),
            scratch_uv: Vec::new(),
        })
    });
    if let Ok(mut guard) = lock.lock() {
        f(&mut guard);
    }
}

fn with_audio_state<F: FnOnce(&mut TapAudioState)>(f: F) {
    let lock = AUDIO_STATE.get_or_init(|| {
        Mutex::new(TapAudioState {
            writer: ShmAudioWriter::open_default().ok(),
            dev_id: 0,
            freq: 48_000,
            format: SDL_AUDIO_F32LSB,
            channels: 2,
            pcm_scratch: Vec::new(),
            silence_buf: Vec::new(),
        })
    });
    if let Ok(mut guard) = lock.lock() {
        f(&mut guard);
    }
}

unsafe fn env_equals_one(wide_name: &[u16]) -> bool {
    let mut buf = [0u16; 16];
    let n = GetEnvironmentVariableW(wide_name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
    n == 1 && buf[0] == b'1' as u16
}

unsafe fn read_env_u32(wide_name: &[u16], default: u32) -> u32 {
    let mut buf = [0u16; 16];
    let n = GetEnvironmentVariableW(wide_name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
    if n == 0 || n >= buf.len() as u32 {
        return default;
    }
    let mut val = 0u32;
    for &ch in &buf[..n as usize] {
        if !(b'0' as u16..=b'9' as u16).contains(&ch) {
            return default;
        }
        val = val.saturating_mul(10).saturating_add((ch - b'0' as u16) as u32);
    }
    if val == 0 {
        default
    } else {
        val
    }
}

unsafe fn ascii_eq_ignore_case(ptr: *const u8, target: &[u8]) -> bool {
    if ptr.is_null() {
        return false;
    }
    for (i, &tb) in target.iter().enumerate() {
        let b = *ptr.add(i);
        if b == 0 || !b.eq_ignore_ascii_case(&tb) {
            return false;
        }
    }
    *ptr.add(target.len()) == 0
}

unsafe fn ascii_eq_exact(ptr: *const u8, target: &[u8]) -> bool {
    if ptr.is_null() {
        return false;
    }
    for (i, &tb) in target.iter().enumerate() {
        if *ptr.add(i) != tb {
            return false;
        }
    }
    *ptr.add(target.len()) == 0
}

#[derive(Clone, Copy)]
enum IatTarget<'a> {
    Name(&'a [u8]),
    OrdinalOrAddr(u16, usize),
}

/// Loader-lock-safe PE32+ IAT patcher on an already-mapped module (supports both names and ordinals).
unsafe fn patch_module_iat(
    module_base: *mut c_void,
    dll_name: &[u8],
    target: IatTarget<'_>,
    replacement: usize,
) -> Option<usize> {
    if module_base.is_null() || replacement == 0 {
        return None;
    }
    let base = module_base as *const u8;
    let dos_magic = *(base as *const u16);
    if dos_magic != IMAGE_DOS_SIGNATURE {
        return None;
    }
    let e_lfanew = *(base.add(0x3C) as *const i32);
    if e_lfanew <= 0 || e_lfanew > 0x10_0000 {
        return None;
    }
    let nt_hdr = base.add(e_lfanew as usize);
    if *(nt_hdr as *const u32) != IMAGE_NT_SIGNATURE {
        return None;
    }
    let opt_hdr = nt_hdr.add(24);
    if *(opt_hdr as *const u16) != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return None;
    }

    // PE32+ DataDirectory[1] (Import Table) starts at nt_hdr + 24 + 112 + 8 = nt_hdr + 144.
    let imp_rva = *(nt_hdr.add(144) as *const u32);
    let imp_size = *(nt_hdr.add(148) as *const u32);
    if imp_rva == 0 || imp_size == 0 {
        return None;
    }

    let mut desc = base.add(imp_rva as usize) as *const ImageImportDescriptor;
    let mut first_original: Option<usize> = None;

    while (*desc).name != 0 && (*desc).first_thunk != 0 {
        let mod_name_ptr = base.add((*desc).name as usize);
        if ascii_eq_ignore_case(mod_name_ptr, dll_name) {
            let ilt_rva = if (*desc).original_first_thunk != 0 {
                (*desc).original_first_thunk
            } else {
                (*desc).first_thunk
            };
            let ilt = base.add(ilt_rva as usize) as *const u64;
            let iat = (module_base as *mut u8).add((*desc).first_thunk as usize) as *mut usize;

            let mut idx = 0usize;
            loop {
                let ilt_entry = *ilt.add(idx);
                if ilt_entry == 0 {
                    break;
                }
                let slot = iat.add(idx);
                let orig = *slot;
                let matched = if (ilt_entry & (1u64 << 63)) != 0 {
                    match target {
                        IatTarget::OrdinalOrAddr(ord, addr) => {
                            (ilt_entry & 0xFFFF) as u16 == ord || (addr != 0 && orig == addr)
                        }
                        IatTarget::Name(_) => false,
                    }
                } else {
                    let hint_rva = (ilt_entry & 0x7FFF_FFFF) as usize;
                    let imp_func_ptr = base.add(hint_rva + 2);
                    match target {
                        IatTarget::Name(func_name) => ascii_eq_exact(imp_func_ptr, func_name),
                        IatTarget::OrdinalOrAddr(_, addr) => addr != 0 && orig == addr,
                    }
                };
                if matched {
                    if orig != replacement {
                        let mut old_prot = 0u32;
                        if VirtualProtect(
                            slot as *mut c_void,
                            std::mem::size_of::<usize>(),
                            PAGE_READWRITE,
                            &mut old_prot,
                        ) != 0
                        {
                            *slot = replacement;
                            let _ = VirtualProtect(
                                slot as *mut c_void,
                                std::mem::size_of::<usize>(),
                                old_prot,
                                &mut old_prot,
                            );
                            if first_original.is_none() {
                                first_original = Some(orig);
                            }
                        }
                    } else if first_original.is_none() {
                        first_original = Some(orig);
                    }
                }
                idx += 1;
            }
        }
        desc = desc.add(1);
    }

    first_original
}

unsafe fn patch_and_store_target(
    module_base: *mut c_void,
    dll_name: &[u8],
    target: IatTarget<'_>,
    replacement: usize,
    orig_slot: &AtomicUsize,
) {
    if let Some(orig) = patch_module_iat(module_base, dll_name, target, replacement) {
        if orig != replacement {
            let _ = orig_slot.compare_exchange(0, orig, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

unsafe fn patch_and_store(
    module_base: *mut c_void,
    dll_name: &[u8],
    func_name: &[u8],
    replacement: usize,
    orig_slot: &AtomicUsize,
) {
    patch_and_store_target(
        module_base,
        dll_name,
        IatTarget::Name(func_name),
        replacement,
        orig_slot,
    );
}

unsafe fn cloak_window_hwnd(hwnd: *mut c_void) {
    if hwnd.is_null() {
        return;
    }
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
    if (style & WS_CHILD) != 0 {
        return;
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    let desired = ex | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
    if desired != ex {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
    }
    SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
}

unsafe fn init_avutil_ptrs() {
    if AVUTIL_FRAME_ALLOC.load(Ordering::Acquire) != 0 {
        return;
    }
    const AVUTIL_W: &[u16] = &[
        b'a' as u16, b'v' as u16, b'u' as u16, b't' as u16, b'i' as u16, b'l' as u16, b'-' as u16,
        b'6' as u16, b'1' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];
    let h_avutil = GetModuleHandleW(AVUTIL_W.as_ptr());
    if h_avutil.is_null() {
        return;
    }
    let pix = GetProcAddress(h_avutil, b"av_get_pix_fmt\0".as_ptr());
    if !pix.is_null() {
        let lookup: extern "C" fn(*const u8)->i32=std::mem::transmute(pix);
        ultra::D3D.store(lookup(b"d3d11\0".as_ptr()),Ordering::Release);
    }
    let p_alloc = GetProcAddress(h_avutil, b"av_frame_alloc\0".as_ptr()) as usize;
    let p_unref = GetProcAddress(h_avutil, b"av_frame_unref\0".as_ptr()) as usize;
    let p_xfer = GetProcAddress(h_avutil, b"av_hwframe_transfer_data\0".as_ptr()) as usize;
    if p_alloc != 0 {
        AVUTIL_FRAME_ALLOC.store(p_alloc, Ordering::Release);
    }
    if p_unref != 0 {
        AVUTIL_FRAME_UNREF.store(p_unref, Ordering::Release);
    }
    if p_xfer != 0 {
        AVUTIL_HWFRAME_TRANSFER.store(p_xfer, Ordering::Release);
    }
}

fn spawn_cloaker_thread_once() {
    if CLOAKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    thread::spawn(|| {
        struct Ctx {
            pid: u32,
        }
        extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
            unsafe {
                let ctx = &*(lparam as *const Ctx);
                let mut wpid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut wpid);
                if wpid == ctx.pid {
                    cloak_window_hwnd(hwnd);
                    if IsIconic(hwnd) != 0 {
                        let show_fn_addr = ORIG_SHOW_WINDOW.load(Ordering::Acquire);
                        if show_fn_addr != 0 {
                            let show_fn: extern "system" fn(*mut c_void, i32) -> i32 =
                                std::mem::transmute(show_fn_addr);
                            show_fn(hwnd, SW_SHOWNOACTIVATE);
                        }
                    }
                    let swp_addr = ORIG_SET_WINDOW_POS.load(Ordering::Acquire);
                    if swp_addr != 0 {
                        let swp: extern "system" fn(
                            *mut c_void,
                            isize,
                            i32,
                            i32,
                            i32,
                            i32,
                            u32,
                        ) -> i32 = std::mem::transmute(swp_addr);
                        swp(
                            hwnd,
                            HWND_BOTTOM,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    } else {
                        SetWindowPos(
                            hwnd,
                            HWND_BOTTOM,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                1
            }
        }

        let ctx = Ctx {
            pid: unsafe { GetCurrentProcessId() },
        };
        loop {
            unsafe {
                EnumWindows(enum_cb, &ctx as *const Ctx as isize);
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
}

unsafe fn disable_background_throttling_and_elevate() {
    timeBeginPeriod(1);
    SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);

    const KERNEL32_W: &[u16] = &[
        b'K' as u16, b'E' as u16, b'R' as u16, b'N' as u16, b'E' as u16, b'L' as u16, b'3' as u16,
        b'2' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];
    let h_k32 = GetModuleHandleW(KERNEL32_W.as_ptr());
    if h_k32.is_null() {
        return;
    }
    let fn_ptr = GetProcAddress(h_k32, b"SetProcessInformation\0".as_ptr());
    if !fn_ptr.is_null() {
        #[repr(C)]
        struct ProcessPowerThrottlingState {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }
        let set_proc_info: extern "system" fn(*mut c_void, i32, *const c_void, u32) -> i32 =
            std::mem::transmute(fn_ptr);
        // Disable Windows 11 EcoQoS E-core throttling so cloaked Moonlight decodes on full-speed P-cores.
        let throttling = ProcessPowerThrottlingState {
            version: 1,
            control_mask: 1, // PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            state_mask: 0,
        };
        set_proc_info(
            GetCurrentProcess(),
            4, // ProcessPowerThrottling
            &throttling as *const ProcessPowerThrottlingState as *const c_void,
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        );
    }
}

unsafe extern "system" fn hook_setsockopt(
    s: usize,
    level: i32,
    optname: i32,
    optval: *const i8,
    optlen: i32,
) -> i32 {
    let orig = ORIG_SETSOCKOPT.load(Ordering::Acquire);
    if orig == 0 {
        return -1;
    }
    let f: extern "system" fn(usize, i32, i32, *const i8, i32) -> i32 =
        std::mem::transmute(orig);
    if level == SOL_SOCKET && optname == SO_RCVBUF && optlen == 4 && !optval.is_null() {
        let req = std::ptr::read_unaligned(optval as *const i32);
        if req > 0 && req < UDP_SO_RCVBUF_TARGET {
            let upgraded = UDP_SO_RCVBUF_TARGET;
            let rc = f(s, level, optname, &upgraded as *const i32 as *const i8, 4);
            if rc == 0 {
                if !LOGGED_UDP_RCVBUF_UPGRADED.swap(true, Ordering::AcqRel) {
                    lanstream_shm::append_diag_event(
                        "lanstream_tap",
                        "INFO",
                        "TapUdpRcvBufUpgraded",
                        &format!(
                            "Upgraded Moonlight UDP SO_RCVBUF from {req} to {upgraded} bytes"
                        ),
                        &format!("{{\"old_bytes\":{req},\"new_bytes\":{upgraded}}}"),
                    );
                }
                return 0;
            }
        }
    }
    f(s, level, optname, optval, optlen)
}

fn ensure_runtime_hooks_installed() {
    if !VCAM_MODE_ENABLED.load(Ordering::Acquire) {
        return;
    }
    if RUNTIME_HOOKED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    unsafe {
        disable_background_throttling_and_elevate();
        init_avutil_ptrs();

        if CLOAK_WINDOW_ENABLED.load(Ordering::Acquire) {
            const MOD_NAMES: [&[u16]; 3] = [
                &[
                    b'S' as u16, b'D' as u16, b'L' as u16, b'2' as u16, b'.' as u16, b'd' as u16,
                    b'l' as u16, b'l' as u16, 0,
                ],
                &[
                    b'Q' as u16, b't' as u16, b'6' as u16, b'G' as u16, b'u' as u16, b'i' as u16,
                    b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
                ],
                &[
                    b'Q' as u16, b't' as u16, b'6' as u16, b'Q' as u16, b'u' as u16, b'i' as u16,
                    b'c' as u16, b'k' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
                ],
            ];

            let mut modules = vec![GetModuleHandleW(null())];
            for wname in MOD_NAMES {
                let h = GetModuleHandleW(wname.as_ptr());
                if !h.is_null() {
                    modules.push(h);
                }
            }

            for m in modules {
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"CreateWindowExW",
                    hook_CreateWindowExW as *const () as usize,
                    &ORIG_CREATE_WINDOW_EX_W,
                );
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"ShowWindow",
                    hook_ShowWindow as *const () as usize,
                    &ORIG_SHOW_WINDOW,
                );
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"SetForegroundWindow",
                    hook_SetForegroundWindow as *const () as usize,
                    &ORIG_SET_FOREGROUND_WINDOW,
                );
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"ClipCursor",
                    hook_ClipCursor as *const () as usize,
                    &ORIG_CLIP_CURSOR,
                );
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"SetCapture",
                    hook_SetCapture as *const () as usize,
                    &ORIG_SET_CAPTURE,
                );
                patch_and_store(
                    m,
                    b"USER32.dll",
                    b"SetWindowPos",
                    hook_SetWindowPos as *const () as usize,
                    &ORIG_SET_WINDOW_POS,
                );
            }

            let main_cloak_mod = GetModuleHandleW(null());
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_UpdateYUVTexture",
                hook_SDL_UpdateYUVTexture as *const () as usize,
                &ORIG_SDL_UPDATE_YUV_TEXTURE,
            );
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_UpdateNVTexture",
                hook_SDL_UpdateNVTexture as *const () as usize,
                &ORIG_SDL_UPDATE_NV_TEXTURE,
            );
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_ConvertPixels",
                hook_SDL_ConvertPixels as *const () as usize,
                &ORIG_SDL_CONVERT_PIXELS,
            );
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_RenderClear",
                hook_SDL_RenderClear as *const () as usize,
                &ORIG_SDL_RENDER_CLEAR,
            );
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_RenderCopy",
                hook_SDL_RenderCopy as *const () as usize,
                &ORIG_SDL_RENDER_COPY,
            );
            patch_and_store(
                main_cloak_mod,
                b"SDL2.dll",
                b"SDL_RenderPresent",
                hook_SDL_RenderPresent as *const () as usize,
                &ORIG_SDL_RENDER_PRESENT,
            );
        }

        let main_mod = GetModuleHandleW(null());
        patch_and_store(
            main_mod,
            b"avcodec-63.dll",
            b"avcodec_receive_frame",
            hook_avcodec_receive_frame as *const () as usize,
            &ORIG_AVCODEC_RECEIVE_FRAME,
        );
        patch_and_store(
            main_mod,
            b"avcodec-63.dll",
            b"avcodec_receive_frame_flags",
            hook_avcodec_receive_frame_flags as *const () as usize,
            &ORIG_AVCODEC_RECEIVE_FRAME_FLAGS,
        );
        patch_and_store(
            main_mod,
            b"avcodec-63.dll",
            b"avcodec_send_packet",
            hook_avcodec_send_packet as *const () as usize,
            &ORIG_AVCODEC_SEND_PACKET,
        );
        patch_and_store(
            main_mod,
            b"SDL2.dll",
            b"SDL_OpenAudioDevice",
            hook_SDL_OpenAudioDevice as *const () as usize,
            &ORIG_SDL_OPEN_AUDIO_DEVICE,
        );
        patch_and_store(
            main_mod,
            b"SDL2.dll",
            b"SDL_QueueAudio",
            hook_SDL_QueueAudio as *const () as usize,
            &ORIG_SDL_QUEUE_AUDIO,
        );
        const WS2_W: &[u16] = &[
            b'W' as u16, b'S' as u16, b'2' as u16, b'_' as u16, b'3' as u16, b'2' as u16,
            b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
        ];
        let h_ws2 = GetModuleHandleW(WS2_W.as_ptr());
        let real_setsockopt = if !h_ws2.is_null() {
            GetProcAddress(h_ws2, b"setsockopt\0".as_ptr()) as usize
        } else {
            0
        };
        patch_and_store_target(
            main_mod,
            b"WS2_32.dll",
            IatTarget::OrdinalOrAddr(21, real_setsockopt),
            hook_setsockopt as *const () as usize,
            &ORIG_SETSOCKOPT,
        );
    }

    if CLOAK_WINDOW_ENABLED.load(Ordering::Acquire) {
        spawn_cloaker_thread_once();
    }
}

unsafe extern "C" fn hook_SDL_SetMainReady() {
    ensure_runtime_hooks_installed();
    let orig = ORIG_SDL_SET_MAIN_READY.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "C" fn() = std::mem::transmute(orig);
        f();
    }
}

unsafe extern "C" fn hook_SDL_InitSubSystem(flags: u32) -> i32 {
    ensure_runtime_hooks_installed();
    let orig = ORIG_SDL_INIT_SUBSYSTEM.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "C" fn(u32) -> i32 = std::mem::transmute(orig);
        return f(flags);
    }
    0
}

unsafe extern "system" fn hook_CreateWindowExW(
    dw_ex_style: u32,
    lp_class_name: *const u16,
    lp_window_name: *const u16,
    dw_style: u32,
    x: i32,
    y: i32,
    n_width: i32,
    n_height: i32,
    h_wnd_parent: *mut c_void,
    h_menu: *mut c_void,
    h_instance: *mut c_void,
    lp_param: *mut c_void,
) -> *mut c_void {
    let orig = ORIG_CREATE_WINDOW_EX_W.load(Ordering::Acquire);
    if orig == 0 {
        return null_mut();
    }
    let f: extern "system" fn(
        u32,
        *const u16,
        *const u16,
        u32,
        i32,
        i32,
        i32,
        i32,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void = std::mem::transmute(orig);

    let is_child = (dw_style as isize & WS_CHILD) != 0 || h_wnd_parent == (HWND_MESSAGE_ISIZE as *mut c_void);
    let patched_ex = if !is_child {
        dw_ex_style
            | (WS_EX_LAYERED as u32)
            | (WS_EX_TOOLWINDOW as u32)
            | (WS_EX_TRANSPARENT as u32)
            | (WS_EX_NOACTIVATE as u32)
    } else {
        dw_ex_style
    };

    let hwnd = f(
        patched_ex,
        lp_class_name,
        lp_window_name,
        dw_style,
        x,
        y,
        n_width,
        n_height,
        h_wnd_parent,
        h_menu,
        h_instance,
        lp_param,
    );
    if !is_child && !hwnd.is_null() {
        cloak_window_hwnd(hwnd);
    }
    hwnd
}

unsafe extern "system" fn hook_ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32 {
    let was_in = IN_WINDOW_HOOK.with(|c| {
        let prev = c.get();
        c.set(true);
        prev
    });
    if !was_in {
        cloak_window_hwnd(hwnd);
    }
    let adjusted_cmd = if cmd == SW_HIDE { SW_HIDE } else { SW_SHOWNOACTIVATE };
    let res = {
        let orig = ORIG_SHOW_WINDOW.load(Ordering::Acquire);
        if orig != 0 {
            let f: extern "system" fn(*mut c_void, i32) -> i32 = std::mem::transmute(orig);
            f(hwnd, adjusted_cmd)
        } else {
            0
        }
    };
    IN_WINDOW_HOOK.with(|c| c.set(was_in));
    res
}

unsafe extern "system" fn hook_SetForegroundWindow(_hwnd: *mut c_void) -> i32 {
    1
}

unsafe extern "system" fn hook_ClipCursor(_rect: *const c_void) -> i32 {
    1
}

unsafe extern "system" fn hook_SetCapture(_hwnd: *mut c_void) -> *mut c_void {
    null_mut()
}

unsafe extern "system" fn hook_SetWindowPos(
    hwnd: *mut c_void,
    _hwnd_insert_after: isize,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    u_flags: u32,
) -> i32 {
    cloak_window_hwnd(hwnd);
    let orig = ORIG_SET_WINDOW_POS.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "system" fn(*mut c_void, isize, i32, i32, i32, i32, u32) -> i32 =
            std::mem::transmute(orig);
        return f(hwnd, HWND_BOTTOM, x, y, cx, cy, u_flags | SWP_NOACTIVATE);
    }
    1
}

unsafe extern "C" fn hook_SDL_UpdateYUVTexture(
    _texture: *mut c_void,
    _rect: *const c_void,
    _y_plane: *const u8,
    _y_pitch: i32,
    _u_plane: *const u8,
    _u_pitch: i32,
    _v_plane: *const u8,
    _v_pitch: i32,
) -> i32 {
    0
}

unsafe extern "C" fn hook_SDL_UpdateNVTexture(
    _texture: *mut c_void,
    _rect: *const c_void,
    _y_plane: *const u8,
    _y_pitch: i32,
    _uv_plane: *const u8,
    _uv_pitch: i32,
) -> i32 {
    0
}

unsafe extern "C" fn hook_SDL_ConvertPixels(
    _width: i32,
    _height: i32,
    _src_format: u32,
    _src: *const c_void,
    _src_pitch: i32,
    _dst_format: u32,
    _dst: *mut c_void,
    _dst_pitch: i32,
) -> i32 {
    0
}

unsafe extern "C" fn hook_SDL_RenderClear(_renderer: *mut c_void) -> i32 {
    0
}

unsafe extern "C" fn hook_SDL_RenderCopy(
    _renderer: *mut c_void,
    _texture: *mut c_void,
    _srcrect: *const c_void,
    _dstrect: *const c_void,
) -> i32 {
    0
}

unsafe extern "C" fn hook_SDL_RenderPresent(_renderer: *mut c_void) {}

fn convert_yuv420p_to_nv12(
    w: usize,
    h: usize,
    y_ptr: *const u8,
    y_stride: usize,
    u_ptr: *const u8,
    u_stride: usize,
    v_ptr: *const u8,
    v_stride: usize,
    scratch_uv: &mut Vec<u8>,
) -> (*const u8, usize, *const u8, usize) {
    let uv_rows = h / 2;
    let half_w = w / 2;
    scratch_uv.resize(w * uv_rows, 128);
    unsafe {
        for r in 0..uv_rows {
            let u_row = std::slice::from_raw_parts(u_ptr.add(r * u_stride), half_w);
            let v_row = std::slice::from_raw_parts(v_ptr.add(r * v_stride), half_w);
            let dst = std::slice::from_raw_parts_mut(scratch_uv.as_mut_ptr().add(r * w), half_w * 2);
            for ((&u, &v), out) in u_row.iter().zip(v_row.iter()).zip(dst.chunks_exact_mut(2)) {
                out[0] = u;
                out[1] = v;
            }
        }
    }
    (y_ptr, y_stride, scratch_uv.as_ptr(), w)
}

fn convert_p010le_to_nv12(
    w: usize,
    h: usize,
    y_ptr: *const u8,
    y_stride: usize,
    uv_ptr: *const u8,
    uv_stride: usize,
    scratch_y: &mut Vec<u8>,
    scratch_uv: &mut Vec<u8>,
) -> (*const u8, usize, *const u8, usize) {
    scratch_y.resize(w * h, 0);
    let uv_rows = h / 2;
    scratch_uv.resize(w * uv_rows, 128);
    unsafe {
        for r in 0..h {
            let src = y_ptr.add(r * y_stride) as *const u16;
            let dst = scratch_y.as_mut_ptr().add(r * w);
            for c in 0..w {
                let sample = u16::from_le(*src.add(c));
                *dst.add(c) = (sample >> 8) as u8;
            }
        }
        for r in 0..uv_rows {
            let src = uv_ptr.add(r * uv_stride) as *const u16;
            let dst = scratch_uv.as_mut_ptr().add(r * w);
            for c in 0..w {
                let sample = u16::from_le(*src.add(c));
                *dst.add(c) = (sample >> 8) as u8;
            }
        }
    }
    (scratch_y.as_ptr(), w, scratch_uv.as_ptr(), w)
}

fn convert_yuv420p10le_to_nv12(
    w: usize,
    h: usize,
    y_ptr: *const u8,
    y_stride: usize,
    u_ptr: *const u8,
    u_stride: usize,
    v_ptr: *const u8,
    v_stride: usize,
    scratch_y: &mut Vec<u8>,
    scratch_uv: &mut Vec<u8>,
) -> (*const u8, usize, *const u8, usize) {
    scratch_y.resize(w * h, 0);
    let uv_rows = h / 2;
    let half_w = w / 2;
    scratch_uv.resize(w * uv_rows, 128);
    unsafe {
        for r in 0..h {
            let src = y_ptr.add(r * y_stride) as *const u16;
            let dst = scratch_y.as_mut_ptr().add(r * w);
            for c in 0..w {
                let sample = u16::from_le(*src.add(c));
                *dst.add(c) = (sample >> 2).min(255) as u8;
            }
        }
        for r in 0..uv_rows {
            let u_row = u_ptr.add(r * u_stride) as *const u16;
            let v_row = v_ptr.add(r * v_stride) as *const u16;
            let dst = scratch_uv.as_mut_ptr().add(r * w);
            for c in 0..half_w {
                let u_s = (u16::from_le(*u_row.add(c)) >> 2).min(255) as u8;
                let v_s = (u16::from_le(*v_row.add(c)) >> 2).min(255) as u8;
                *dst.add(c * 2) = u_s;
                *dst.add(c * 2 + 1) = v_s;
            }
        }
    }
    (scratch_y.as_ptr(), w, scratch_uv.as_ptr(), w)
}

fn convert_yuv444p_to_nv12(
    w: usize,
    h: usize,
    y_ptr: *const u8,
    y_stride: usize,
    u_ptr: *const u8,
    u_stride: usize,
    v_ptr: *const u8,
    v_stride: usize,
    scratch_uv: &mut Vec<u8>,
) -> (*const u8, usize, *const u8, usize) {
    let uv_rows = h / 2;
    let half_w = w / 2;
    scratch_uv.resize(w * uv_rows, 128);
    unsafe {
        for r in 0..uv_rows {
            let u_row = u_ptr.add((r * 2) * u_stride);
            let v_row = v_ptr.add((r * 2) * v_stride);
            let dst = scratch_uv.as_mut_ptr().add(r * w);
            for c in 0..half_w {
                *dst.add(c * 2) = *u_row.add(c * 2);
                *dst.add(c * 2 + 1) = *v_row.add(c * 2);
            }
        }
    }
    (y_ptr, y_stride, scratch_uv.as_ptr(), w)
}

unsafe fn process_software_avframe(state: &mut TapVideoState, f: &AVFrameRaw, fps: u32) {
    let Some(ref writer) = state.writer else {
        return;
    };
    let w = (f.width.max(0) as u32 & !1).min(MAX_VIDEO_WIDTH);
    let h = (f.height.max(0) as u32 & !1).min(MAX_VIDEO_HEIGHT);
    if w < 2 || h < 2 {
        return;
    }

    match f.format {
        AV_PIX_FMT_NV12 => {
            if !f.data[0].is_null() && !f.data[1].is_null() && f.linesize[0] > 0 && f.linesize[1] > 0 {
                let ok = state.ultra.submit(writer,
                    w,
                    h,
                    fps,
                    f.data[0],
                    f.linesize[0] as usize,
                    f.data[1],
                    f.linesize[1] as usize,
                );
                note_first_video_frame(ok, w, h, fps, f.format);
            }
        }
        AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
            if !f.data[0].is_null()
                && !f.data[1].is_null()
                && !f.data[2].is_null()
                && f.linesize[0] > 0
                && f.linesize[1] > 0
                && f.linesize[2] > 0
            {
                let (yp, ys, uvp, uvs) = convert_yuv420p_to_nv12(
                    w as usize,
                    h as usize,
                    f.data[0],
                    f.linesize[0] as usize,
                    f.data[1],
                    f.linesize[1] as usize,
                    f.data[2],
                    f.linesize[2] as usize,
                    &mut state.scratch_uv,
                );
                let ok = state.ultra.submit(writer,w, h, fps, yp, ys, uvp, uvs);
                note_first_video_frame(ok, w, h, fps, f.format);
            }
        }
        AV_PIX_FMT_YUV420P10LE => {
            if !f.data[0].is_null()
                && !f.data[1].is_null()
                && !f.data[2].is_null()
                && f.linesize[0] > 0
                && f.linesize[1] > 0
                && f.linesize[2] > 0
            {
                let (yp, ys, uvp, uvs) = convert_yuv420p10le_to_nv12(
                    w as usize,
                    h as usize,
                    f.data[0],
                    f.linesize[0] as usize,
                    f.data[1],
                    f.linesize[1] as usize,
                    f.data[2],
                    f.linesize[2] as usize,
                    &mut state.scratch_y,
                    &mut state.scratch_uv,
                );
                let ok = state.ultra.submit(writer,w, h, fps, yp, ys, uvp, uvs);
                note_first_video_frame(ok, w, h, fps, f.format);
            }
        }
        AV_PIX_FMT_YUV444P | AV_PIX_FMT_YUVJ444P => {
            if !f.data[0].is_null()
                && !f.data[1].is_null()
                && !f.data[2].is_null()
                && f.linesize[0] > 0
                && f.linesize[1] > 0
                && f.linesize[2] > 0
            {
                let (yp, ys, uvp, uvs) = convert_yuv444p_to_nv12(
                    w as usize,
                    h as usize,
                    f.data[0],
                    f.linesize[0] as usize,
                    f.data[1],
                    f.linesize[1] as usize,
                    f.data[2],
                    f.linesize[2] as usize,
                    &mut state.scratch_uv,
                );
                let ok = state.ultra.submit(writer,w, h, fps, yp, ys, uvp, uvs);
                note_first_video_frame(ok, w, h, fps, f.format);
            }
        }
        AV_PIX_FMT_P010LE => {
            if !f.data[0].is_null() && !f.data[1].is_null() && f.linesize[0] > 0 && f.linesize[1] > 0 {
                let (yp, ys, uvp, uvs) = convert_p010le_to_nv12(
                    w as usize,
                    h as usize,
                    f.data[0],
                    f.linesize[0] as usize,
                    f.data[1],
                    f.linesize[1] as usize,
                    &mut state.scratch_y,
                    &mut state.scratch_uv,
                );
                let ok = state.ultra.submit(writer,w, h, fps, yp, ys, uvp, uvs);
                note_first_video_frame(ok, w, h, fps, f.format);
            }
        }
        _ => {
            if !LOGGED_UNSUPPORTED_FMT.swap(true, Ordering::AcqRel) {
                lanstream_shm::append_diag_event(
                    "lanstream_tap",
                    "WARN",
                    "TapUnsupportedPixFmt",
                    &format!("Unsupported software AVPixelFormat={} ({}x{})", f.format, f.width, f.height),
                    &format!("{{\"pix_fmt\":{},\"width\":{},\"height\":{}}}", f.format, f.width, f.height),
                );
            }
        }
    }
}

unsafe fn tap_decoded_avframe(frame_ptr: *mut AVFrameRaw) {
    if frame_ptr.is_null() {
        return;
    }
    let f = &*frame_ptr;
    if f.width <= 0 || f.height <= 0 || f.width > MAX_VIDEO_WIDTH as i32 || f.height > MAX_VIDEO_HEIGHT as i32 {
        return;
    }

    init_avutil_ptrs();
    let fps = TARGET_FPS.load(Ordering::Relaxed).max(1);

    with_video_state(|state| {
        if matches!(
            f.format,
            AV_PIX_FMT_NV12
                | AV_PIX_FMT_YUV420P
                | AV_PIX_FMT_YUVJ420P
                | AV_PIX_FMT_P010LE
                | AV_PIX_FMT_YUV420P10LE
                | AV_PIX_FMT_YUV444P
                | AV_PIX_FMT_YUVJ444P
        ) {
            process_software_avframe(state, f, fps);
            return;
        }

        if f.width==2560 && f.height==1440 && f.format>=0 && f.format==ultra::D3D.load(Ordering::Acquire) {
            if let Some(writer)=state.writer.as_ref() {
                if state.ultra.gpu(writer,f.data[0],f.data[1] as usize) {
                    note_first_video_frame(true,1920,1080,60,f.format);
                    return;
                }
            }
        }
        let alloc_addr = AVUTIL_FRAME_ALLOC.load(Ordering::Acquire);
        let unref_addr = AVUTIL_FRAME_UNREF.load(Ordering::Acquire);
        let xfer_addr = AVUTIL_HWFRAME_TRANSFER.load(Ordering::Acquire);
        if alloc_addr == 0 || unref_addr == 0 || xfer_addr == 0 {
            return;
        }

        let frame_alloc: extern "C" fn() -> *mut AVFrameRaw = std::mem::transmute(alloc_addr);
        let frame_unref: extern "C" fn(*mut AVFrameRaw) = std::mem::transmute(unref_addr);
        let hwframe_xfer: extern "C" fn(*mut AVFrameRaw, *const AVFrameRaw, i32) -> i32 =
            std::mem::transmute(xfer_addr);

        if state.sw_frame.is_null() {
            state.sw_frame = frame_alloc();
            if state.sw_frame.is_null() {
                return;
            }
        }

        frame_unref(state.sw_frame);
        let rc = hwframe_xfer(state.sw_frame, frame_ptr as *const AVFrameRaw, 0);
        if rc >= 0 {
            process_software_avframe(state, &*state.sw_frame, fps);
        } else if !LOGGED_HW_XFER_FAIL.swap(true, Ordering::AcqRel) {
            lanstream_shm::append_diag_event(
                "lanstream_tap",
                "ERROR",
                "TapHwFrameTransferFailed",
                &format!("av_hwframe_transfer_data failed rc={rc} fmt={}", f.format),
                &format!(
                    "{{\"rc\":{rc},\"fmt\":{},\"width\":{},\"height\":{}}}",
                    f.format, f.width, f.height
                ),
            );
        }
        frame_unref(state.sw_frame);
    });
}

unsafe extern "C" fn hook_avcodec_receive_frame(avctx: *mut c_void, frame: *mut c_void) -> i32 {
    let was_in = IN_AVCODEC_HOOK.with(|c| {
        let p = c.get();
        c.set(true);
        p
    });
    let orig = ORIG_AVCODEC_RECEIVE_FRAME.load(Ordering::Acquire);
    let rc = if orig != 0 {
        let f: extern "C" fn(*mut c_void, *mut c_void) -> i32 = std::mem::transmute(orig);
        f(avctx, frame)
    } else {
        -1
    };
    if !was_in && rc >= 0 {
        tap_decoded_avframe(frame as *mut AVFrameRaw);
    }
    IN_AVCODEC_HOOK.with(|c| c.set(was_in));
    rc
}

unsafe extern "C" fn hook_avcodec_receive_frame_flags(
    avctx: *mut c_void,
    frame: *mut c_void,
    flags: u32,
) -> i32 {
    let was_in = IN_AVCODEC_HOOK.with(|c| {
        let p = c.get();
        c.set(true);
        p
    });
    let orig = ORIG_AVCODEC_RECEIVE_FRAME_FLAGS.load(Ordering::Acquire);
    let rc = if orig != 0 {
        let f: extern "C" fn(*mut c_void, *mut c_void, u32) -> i32 = std::mem::transmute(orig);
        f(avctx, frame, flags)
    } else {
        -1
    };
    if !was_in && rc >= 0 {
        tap_decoded_avframe(frame as *mut AVFrameRaw);
    }
    IN_AVCODEC_HOOK.with(|c| c.set(was_in));
    rc
}

unsafe extern "C" fn hook_avcodec_send_packet(avctx: *mut c_void, avpkt: *const c_void) -> i32 {
    if !avctx.is_null() && !avpkt.is_null() {
        const AVCODEC_ID_H264: i32 = 27;
        const AVCODEC_ID_HEVC: i32 = 172;
        const AVCODEC_ID_AV1: i32 = 222;

        // Verified against vendor\moonlight\avcodec-63.dll: AVCodecContext.codec_id is at +24,
        // AVPacket.data is at +24, and AVPacket.size is at +32.
        let codec_id = *((avctx as *const u8).add(24) as *const i32);
        let mapped_codec = match codec_id {
            AVCODEC_ID_H264 => Some(VIDEO_CODEC_H264),
            AVCODEC_ID_HEVC => Some(VIDEO_CODEC_HEVC),
            AVCODEC_ID_AV1 => Some(VIDEO_CODEC_AV1),
            _ => None,
        };
        if let Some(codec) = mapped_codec {
            let pkt_bytes = avpkt as *const u8;
            let data_ptr = std::ptr::read_unaligned(pkt_bytes.add(24) as *const *const u8);
            let size = std::ptr::read_unaligned(pkt_bytes.add(32) as *const i32);
            if !data_ptr.is_null() && size > 4 && (size as usize) <= MAX_COMPRESSED_PACKET_BYTES {
                let payload = std::slice::from_raw_parts(data_ptr, size as usize);
                let ts_us = qpc_now_us();
                with_packet_writer(|w| {
                    if w.write_packet(codec, ts_us, payload)
                        && !LOGGED_FIRST_PACKET.swap(true, Ordering::AcqRel)
                    {
                        lanstream_shm::append_diag_event(
                            "lanstream_tap",
                            "INFO",
                            "TapFirstCompressedPacket",
                            &format!(
                                "Moonlight tap capturing compressed codec={} size={} bytes",
                                codec, size
                            ),
                            &format!("{{\"codec\":{codec},\"size\":{size}}}"),
                        );
                    }
                });
            }
        }
    }

    let orig = ORIG_AVCODEC_SEND_PACKET.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "C" fn(*mut c_void, *const c_void) -> i32 = std::mem::transmute(orig);
        f(avctx, avpkt)
    } else {
        -1
    }
}

unsafe extern "C" fn hook_SDL_OpenAudioDevice(
    device: *const i8,
    iscapture: i32,
    desired: *const SdlAudioSpec,
    obtained: *mut SdlAudioSpec,
    allowed_changes: i32,
) -> u32 {
    let orig = ORIG_SDL_OPEN_AUDIO_DEVICE.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    let f: extern "C" fn(*const i8, i32, *const SdlAudioSpec, *mut SdlAudioSpec, i32) -> u32 =
        std::mem::transmute(orig);
    let dev_id = f(device, iscapture, desired, obtained, allowed_changes);
    if dev_id != 0 && iscapture == 0 {
        let spec_ptr = if !obtained.is_null() { obtained as *const SdlAudioSpec } else { desired };
        if !spec_ptr.is_null() {
            let spec = &*spec_ptr;
            with_audio_state(|st| {
                st.dev_id = dev_id;
                st.freq = spec.freq;
                st.format = spec.format;
                st.channels = spec.channels;
            });
            maybe_log_hooks_installed();
            if !LOGGED_AUDIO_OPEN.swap(true, Ordering::AcqRel) {
                lanstream_shm::append_diag_event(
                    "lanstream_tap",
                    "INFO",
                    "TapAudioOpened",
                    &format!(
                        "Moonlight audio stream opened: {} Hz {} ch fmt=0x{:x}",
                        spec.freq, spec.channels, spec.format
                    ),
                    &format!(
                        "{{\"freq\":{},\"channels\":{},\"format\":{}}}",
                        spec.freq, spec.channels, spec.format
                    ),
                );
            }
        }
    }
    dev_id
}

fn measure_pcm_peak_i16_scale(is_float: bool, data: &[u8]) -> u16 {
    if is_float {
        let mut peak = 0u16;
        for chunk in data.chunks_exact(4) {
            let f = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let mag = (f.clamp(-1.0, 1.0).abs() * 32767.0).round() as u16;
            if mag > peak {
                peak = mag;
            }
        }
        peak
    } else {
        let mut peak = 0u16;
        for chunk in data.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]);
            let mag = s.unsigned_abs();
            if mag > peak {
                peak = mag;
            }
        }
        peak
    }
}

unsafe extern "C" fn hook_SDL_QueueAudio(dev: u32, data: *const c_void, len: u32) -> i32 {
    let mut mute_local = MUTE_LOCAL_SPEAKERS.load(Ordering::Relaxed);
    if !data.is_null() && len > 0 {
        let bytes = std::slice::from_raw_parts(data as *const u8, len as usize);
        let need_first_chunk = !LOGGED_FIRST_AUDIO_CHUNK.load(Ordering::Relaxed);
        let need_first_signal = !LOGGED_FIRST_AUDIO_SIGNAL.load(Ordering::Relaxed);
        let mut diag_chunk: Option<(i32, u8, u16, u16, bool)> = None;
        let mut diag_signal: Option<(i32, u8, u16, u16)> = None;

        with_audio_state(|st| {
            if st.dev_id == 0 || st.dev_id == dev {
                let is_float = st.format == SDL_AUDIO_F32LSB || (st.format & 0x0100) != 0;
                if st.writer.is_none() {
                    st.writer = ShmAudioWriter::open_default().ok();
                }
                let shm_ok = st.writer.is_some();
                if let Some(ref writer) = st.writer {
                    writer.write_pcm_converted(st.freq, st.channels, is_float, bytes, &mut st.pcm_scratch);
                }
                if need_first_chunk || need_first_signal {
                    let peak = measure_pcm_peak_i16_scale(is_float, bytes);
                    if need_first_chunk && !LOGGED_FIRST_AUDIO_CHUNK.swap(true, Ordering::AcqRel) {
                        diag_chunk = Some((st.freq, st.channels, st.format, peak, shm_ok));
                    }
                    if peak > 0
                        && need_first_signal
                        && !LOGGED_FIRST_AUDIO_SIGNAL.swap(true, Ordering::AcqRel)
                    {
                        diag_signal = Some((st.freq, st.channels, st.format, peak));
                    }
                }
            } else {
                mute_local = false;
            }
        });

        if let Some((freq, channels, format, peak, shm_ok)) = diag_chunk {
            lanstream_shm::append_diag_event(
                "lanstream_tap",
                "INFO",
                "TapFirstAudioChunk",
                &format!(
                    "Moonlight first audio chunk: dev={dev} len={len} peak={peak} ({freq} Hz {channels} ch fmt=0x{format:x} shm_ok={shm_ok} mute_local={mute_local})"
                ),
                &format!(
                    "{{\"dev\":{dev},\"len\":{len},\"peak\":{peak},\"freq\":{freq},\"channels\":{channels},\"format\":{format},\"shm_ok\":{shm_ok},\"mute_local\":{mute_local}}}"
                ),
            );
        }
        if let Some((freq, channels, format, peak)) = diag_signal {
            lanstream_shm::append_diag_event(
                "lanstream_tap",
                "INFO",
                "TapFirstAudioSignal",
                &format!(
                    "Moonlight first non-zero audio signal: peak={peak} len={len} ({freq} Hz {channels} ch fmt=0x{format:x})"
                ),
                &format!(
                    "{{\"peak\":{peak},\"len\":{len},\"freq\":{freq},\"channels\":{channels},\"format\":{format}}}"
                ),
            );
        }
    }

    let orig = ORIG_SDL_QUEUE_AUDIO.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    let f: extern "C" fn(u32, *const c_void, u32) -> i32 = std::mem::transmute(orig);
    if mute_local && len > 0 {
        let mut out_rc = 0;
        with_audio_state(|st| {
            let n = len as usize;
            if st.silence_buf.len() < n {
                st.silence_buf.resize(n, 0);
            }
            out_rc = f(dev, st.silence_buf.as_ptr() as *const c_void, len);
        });
        out_rc
    } else {
        f(dev, data, len)
    }
}

#[no_mangle]
pub extern "C" fn Discord_Initialize(
    _application_id: *const i8,
    _handlers: *mut c_void,
    _auto_register: i32,
    _optional_steam_id: *const i8,
) {
    ensure_runtime_hooks_installed();
    maybe_log_hooks_installed();
}

#[no_mangle]
pub extern "C" fn Discord_Shutdown() {}

#[no_mangle]
pub extern "C" fn Discord_RunCallbacks() {}

#[no_mangle]
pub extern "C" fn Discord_UpdatePresence(_presence: *const c_void) {}

#[no_mangle]
pub extern "C" fn Discord_ClearPresence() {}

#[no_mangle]
pub extern "C" fn Discord_UpdateHandlers(_handlers: *mut c_void) {}

#[no_mangle]
pub extern "C" fn Discord_Register(_application_id: *const i8, _command: *const i8) {}

#[no_mangle]
pub extern "C" fn Discord_RegisterSteamGame(_application_id: *const i8, _steam_id: *const i8) {}

#[no_mangle]
pub extern "C" fn Discord_Respond(_userid: *const i8, _reply: i32) {}

#[no_mangle]
pub extern "system" fn DllMain(hinst: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        unsafe {
            DisableThreadLibraryCalls(hinst);
            const ENV_MODE_W: &[u16] = &[
                b'L' as u16, b'A' as u16, b'N' as u16, b'S' as u16, b'T' as u16, b'R' as u16,
                b'E' as u16, b'A' as u16, b'M' as u16, b'_' as u16, b'V' as u16, b'C' as u16,
                b'A' as u16, b'M' as u16, b'_' as u16, b'M' as u16, b'O' as u16, b'D' as u16,
                b'E' as u16, 0,
            ];
            if env_equals_one(ENV_MODE_W) {
                VCAM_MODE_ENABLED.store(true, Ordering::Release);
                const ENV_CLOAK_W: &[u16] = &[
                    b'L' as u16, b'A' as u16, b'N' as u16, b'S' as u16, b'T' as u16, b'R' as u16,
                    b'E' as u16, b'A' as u16, b'M' as u16, b'_' as u16, b'C' as u16, b'L' as u16,
                    b'O' as u16, b'A' as u16, b'K' as u16, b'_' as u16, b'W' as u16, b'I' as u16,
                    b'N' as u16, b'D' as u16, b'O' as u16, b'W' as u16, 0,
                ];
                if env_equals_one(ENV_CLOAK_W) {
                    CLOAK_WINDOW_ENABLED.store(true, Ordering::Release);
                }
                const ENV_MUTE_W: &[u16] = &[
                    b'L' as u16, b'A' as u16, b'N' as u16, b'S' as u16, b'T' as u16, b'R' as u16,
                    b'E' as u16, b'A' as u16, b'M' as u16, b'_' as u16, b'M' as u16, b'U' as u16,
                    b'T' as u16, b'E' as u16, b'_' as u16, b'L' as u16, b'O' as u16, b'C' as u16,
                    b'A' as u16, b'L' as u16, b'_' as u16, b'S' as u16, b'P' as u16, b'E' as u16,
                    b'A' as u16, b'K' as u16, b'E' as u16, b'R' as u16, b'S' as u16, 0,
                ];
                if env_equals_one(ENV_MUTE_W) {
                    MUTE_LOCAL_SPEAKERS.store(true, Ordering::Release);
                }
                const ENV_FPS_W: &[u16] = &[
                    b'L' as u16, b'A' as u16, b'N' as u16, b'S' as u16, b'T' as u16, b'R' as u16,
                    b'E' as u16, b'A' as u16, b'M' as u16, b'_' as u16, b'V' as u16, b'C' as u16,
                    b'A' as u16, b'M' as u16, b'_' as u16, b'F' as u16, b'P' as u16, b'S' as u16,
                    0,
                ];
                TARGET_FPS.store(read_env_u32(ENV_FPS_W, 60), Ordering::Release);

                // Safe during DllMain: only modifies already-mapped Moonlight.exe IAT slots.
                let main_mod = GetModuleHandleW(null());
                patch_and_store(
                    main_mod,
                    b"SDL2.dll",
                    b"SDL_SetMainReady",
                    hook_SDL_SetMainReady as *const () as usize,
                    &ORIG_SDL_SET_MAIN_READY,
                );
                patch_and_store(
                    main_mod,
                    b"SDL2.dll",
                    b"SDL_InitSubSystem",
                    hook_SDL_InitSubSystem as *const () as usize,
                    &ORIG_SDL_INIT_SUBSYSTEM,
                );
            }
        }
    } else if reason == DLL_PROCESS_DETACH {
        VCAM_MODE_ENABLED.store(false, Ordering::Release);
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_yuv420p_and_p010le_to_nv12() {
        let y = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let u = [100u8, 101];
        let v = [200u8, 201];
        let mut scratch_uv = Vec::new();
        let (yp, ys, uvp, uvs) =
            convert_yuv420p_to_nv12(4, 2, y.as_ptr(), 4, u.as_ptr(), 2, v.as_ptr(), 2, &mut scratch_uv);
        assert_eq!(yp, y.as_ptr());
        assert_eq!(ys, 4);
        assert_eq!(uvs, 4);
        let out_uv = unsafe { std::slice::from_raw_parts(uvp, 4) };
        assert_eq!(out_uv, &[100, 200, 101, 201]);

        let y10: Vec<u16> = vec![0x1100u16.to_le(), 0x2200u16.to_le(), 0x3300u16.to_le(), 0x4400u16.to_le(), 0x5500u16.to_le(), 0x6600u16.to_le(), 0x7700u16.to_le(), 0x8800u16.to_le()];
        let uv10: Vec<u16> = vec![0x8000u16.to_le(), 0x9000u16.to_le(), 0x7F00u16.to_le(), 0xA000u16.to_le()];
        let mut sy = Vec::new();
        let mut suv = Vec::new();
        let (yp2, _, uvp2, _) = convert_p010le_to_nv12(
            4,
            2,
            y10.as_ptr() as *const u8,
            8,
            uv10.as_ptr() as *const u8,
            8,
            &mut sy,
            &mut suv,
        );
        let out_y2 = unsafe { std::slice::from_raw_parts(yp2, 8) };
        let out_uv2 = unsafe { std::slice::from_raw_parts(uvp2, 4) };
        assert_eq!(out_y2, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        assert_eq!(out_uv2, &[0x80, 0x90, 0x7F, 0xA0]);
    }

    #[test]
    fn converts_yuv420p10le_and_yuv444p_to_nv12() {
        // 4x2 YUV420P10LE (10-bit values shifted right by 2)
        let y10: Vec<u16> = (0..8).map(|i| (((i + 1) * 20) << 2) as u16).map(u16::to_le).collect();
        let u10: Vec<u16> = vec![(100u16 << 2).to_le(), (110u16 << 2).to_le()];
        let v10: Vec<u16> = vec![(200u16 << 2).to_le(), (210u16 << 2).to_le()];
        let mut sy = Vec::new();
        let mut suv = Vec::new();
        let (yp, _, uvp, _) = convert_yuv420p10le_to_nv12(
            4,
            2,
            y10.as_ptr() as *const u8,
            8,
            u10.as_ptr() as *const u8,
            4,
            v10.as_ptr() as *const u8,
            4,
            &mut sy,
            &mut suv,
        );
        let out_y = unsafe { std::slice::from_raw_parts(yp, 8) };
        let out_uv = unsafe { std::slice::from_raw_parts(uvp, 4) };
        assert_eq!(out_y, &[20, 40, 60, 80, 100, 120, 140, 160]);
        assert_eq!(out_uv, &[100, 200, 110, 210]);

        // 4x2 YUV444P
        let y444 = [11u8; 8];
        let u444 = [50u8, 51, 60, 61, 70, 71, 80, 81];
        let v444 = [150u8, 151, 160, 161, 170, 171, 180, 181];
        let mut suv2 = Vec::new();
        let (_, _, uvp2, _) = convert_yuv444p_to_nv12(
            4,
            2,
            y444.as_ptr(),
            4,
            u444.as_ptr(),
            4,
            v444.as_ptr(),
            4,
            &mut suv2,
        );
        let out_uv2 = unsafe { std::slice::from_raw_parts(uvp2, 4) };
        assert_eq!(out_uv2, &[50, 150, 60, 160]);
    }

    #[test]
    fn iat_patcher_safely_inspects_current_exe_without_crash() {
        let exe = unsafe { GetModuleHandleW(null()) };
        assert!(!exe.is_null());
        // Verify non-existent symbol returns None cleanly without modifying memory.
        let missing = unsafe {
            patch_module_iat(
                exe,
                b"KERNEL32.dll",
                IatTarget::Name(b"NonExistentSymbolXYZ"),
                0x1234,
            )
        };
        assert_eq!(missing, None);
    }

    #[test]
    fn cloaked_sdl_render_noop_hooks_succeed_without_touching_null_pointers() {
        unsafe {
            assert_eq!(
                hook_SDL_UpdateYUVTexture(null_mut(), null(), null(), 0, null(), 0, null(), 0),
                0
            );
            assert_eq!(
                hook_SDL_UpdateNVTexture(null_mut(), null(), null(), 0, null(), 0),
                0
            );
            assert_eq!(
                hook_SDL_ConvertPixels(1920, 1080, 0, null(), 0, 0, null_mut(), 0),
                0
            );
            assert_eq!(hook_SDL_RenderClear(null_mut()), 0);
            assert_eq!(
                hook_SDL_RenderCopy(null_mut(), null_mut(), null(), null()),
                0
            );
            hook_SDL_RenderPresent(null_mut());
        }
    }

    #[test]
    fn measures_pcm_peak_for_float_and_s16_buffers() {
        let f_bytes: Vec<u8> = [0.0f32, -0.5f32, 0.25f32, f32::NAN]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(measure_pcm_peak_i16_scale(true, &f_bytes), 16_384);

        let i_bytes: Vec<u8> = [0i16, -24_000i16, 12_345i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        assert_eq!(measure_pcm_peak_i16_scale(false, &i_bytes), 24_000);
        assert_eq!(measure_pcm_peak_i16_scale(true, &[]), 0);
        assert_eq!(measure_pcm_peak_i16_scale(false, &[0, 0, 0, 0]), 0);
    }
}
