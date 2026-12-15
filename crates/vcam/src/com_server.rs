#![allow(non_snake_case, non_camel_case_types, dead_code)]

use crate::convert::{
    build_standby_nv12_640x360, write_nv12_into_output, PixelFormat, VideoOutFormat,
};
use crate::dshow::*;
use lanstream_shm::{ShmAudioReader, ShmVideoReader, AUDIO_SAMPLE_RATE};
use std::ffi::c_void;
use std::mem::{offset_of, size_of, zeroed};
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

const HKEY_LOCAL_MACHINE: isize = -2147483646; // 0x80000002
const KEY_WRITE: u32 = 0x20006;
const REG_SZ: u32 = 1;
const CLSCTX_INPROC_SERVER: u32 = 1;
const COINIT_MULTITHREADED: u32 = 0x0;
const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106
const MERIT_DO_NOT_USE: u32 = 0x0020_0000;
const REG_PINFLAG_B_OUTPUT: u32 = 0x08;
const REG_PINFLAG_B_RENDERER: u32 = 0x02;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleFileNameW(hModule: *mut c_void, lpFilename: *mut u16, nSize: u32) -> u32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn Sleep(dwMilliseconds: u32);
}

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        hKey: isize,
        lpSubKey: *const u16,
        Reserved: u32,
        lpClass: *const u16,
        dwOptions: u32,
        samDesired: u32,
        lpSecurityAttributes: *const c_void,
        phkResult: *mut isize,
        lpdwDisposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hKey: isize,
        lpValueName: *const u16,
        Reserved: u32,
        dwType: u32,
        lpData: *const u8,
        cbData: u32,
    ) -> i32;
    fn RegCloseKey(hKey: isize) -> i32;
    fn RegDeleteTreeW(hKey: isize, lpSubKey: *const u16) -> i32;
}

pub static DLL_HINSTANCE: AtomicUsize = AtomicUsize::new(0);
static DLL_OBJECTS_AND_LOCKS: AtomicU32 = AtomicU32::new(0);

fn lock_inc() {
    DLL_OBJECTS_AND_LOCKS.fetch_add(1, Ordering::Relaxed);
}

fn lock_dec() {
    DLL_OBJECTS_AND_LOCKS.fetch_sub(1, Ordering::AcqRel);
}

pub fn active_lock_count() -> u32 {
    DLL_OBJECTS_AND_LOCKS.load(Ordering::Acquire)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[inline]
fn qpc_freq() -> i64 {
    let mut f = 10_000_000i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut f);
    }
    f.max(1)
}

#[inline]
fn qpc_now() -> i64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    c
}

#[derive(Clone, Copy)]
struct VideoPreset {
    width: u32,
    height: u32,
    fps: u32,
    pix: PixelFormat,
}

const VIDEO_CAP_COUNT: usize = 15;

fn get_video_preset(index: usize) -> Option<VideoPreset> {
    const RES_FPS: [(u32, u32, u32); 5] = [
        (1920, 1080, 60),
        (1920, 1080, 120),
        (2560, 1440, 60),
        (1280, 720, 60),
        (1920, 1080, 30),
    ];
    const PIXS: [PixelFormat; 3] = [PixelFormat::Nv12, PixelFormat::Yuy2, PixelFormat::Rgb32];
    let r_idx = index / PIXS.len();
    let p_idx = index % PIXS.len();
    RES_FPS.get(r_idx).map(|&(w, h, fps)| VideoPreset {
        width: w,
        height: h,
        fps,
        pix: PIXS[p_idx],
    })
}

fn copy_wide_fixed(s: &str, dst: &mut [u16]) {
    dst.fill(0);
    for (i, u) in s.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = u;
    }
}

fn parse_video_media_type(pmt: &AM_MEDIA_TYPE) -> Result<VideoOutFormat, i32> {
    if pmt.majortype != MEDIATYPE_VIDEO || pmt.pbFormat.is_null() {
        return Err(VFW_E_INVALIDMEDIATYPE);
    }
    let Some(pix) = PixelFormat::from_subtype(&pmt.subtype) else {
        return Err(VFW_E_INVALIDMEDIATYPE);
    };

    let (interval, bmi) = if pmt.formattype == FORMAT_VIDEO_INFO {
        if (pmt.cbFormat as usize) < size_of::<VIDEOINFOHEADER>() {
            return Err(VFW_E_INVALIDMEDIATYPE);
        }
        let vih = unsafe { &*(pmt.pbFormat as *const VIDEOINFOHEADER) };
        (vih.AvgTimePerFrame, vih.bmiHeader)
    } else if pmt.formattype == FORMAT_VIDEO_INFO2 {
        if (pmt.cbFormat as usize) < size_of::<VIDEOINFOHEADER2>() {
            return Err(VFW_E_INVALIDMEDIATYPE);
        }
        let vih2 = unsafe { &*(pmt.pbFormat as *const VIDEOINFOHEADER2) };
        (vih2.AvgTimePerFrame, vih2.bmiHeader)
    } else {
        return Err(VFW_E_INVALIDMEDIATYPE);
    };

    let w = bmi.biWidth;
    let abs_h = bmi.biHeight.wrapping_abs();
    if w < 16 || w > 3840 || (w & 1) != 0 || abs_h < 16 || abs_h > 2160 || (abs_h & 1) != 0 {
        return Err(VFW_E_INVALIDMEDIATYPE);
    }

    let fps = if interval >= 41_666 && interval <= 1_000_000 {
        ((10_000_000i64 + interval / 2) / interval).clamp(10, 240) as u32
    } else if interval == 0 {
        60
    } else {
        return Err(VFW_E_INVALIDMEDIATYPE);
    };

    Ok(VideoOutFormat {
        width: w as u32,
        height: abs_h as u32,
        fps,
        pix,
        bottom_up_rgb: pix == PixelFormat::Rgb32 && bmi.biHeight > 0,
    })
}

fn validate_audio_media_type(pmt: &AM_MEDIA_TYPE) -> Result<(), i32> {
    if pmt.majortype != MEDIATYPE_AUDIO
        || pmt.subtype != MEDIASUBTYPE_PCM
        || pmt.formattype != FORMAT_WAVE_FORMAT_EX
        || pmt.pbFormat.is_null()
        || (pmt.cbFormat as usize) < size_of::<WAVEFORMATEX>()
    {
        return Err(VFW_E_INVALIDMEDIATYPE);
    }
    let wfx = unsafe { std::ptr::read_unaligned(pmt.pbFormat as *const WAVEFORMATEX) };
    if wfx.wFormatTag != WAVE_FORMAT_PCM
        || wfx.nSamplesPerSec != AUDIO_SAMPLE_RATE
        || wfx.nChannels != 2
        || wfx.wBitsPerSample != 16
    {
        return Err(VFW_E_INVALIDMEDIATYPE);
    }
    Ok(())
}

struct StreamConn {
    connected_to: *mut c_void,
    mem_input: *mut c_void,
    allocator: *mut c_void,
    mt: AM_MEDIA_TYPE,
    video_fmt: VideoOutFormat,
    audio_chunk_frames: usize,
}

unsafe impl Send for StreamConn {}

struct WorkerHandle {
    stop_flag: std::sync::Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

#[repr(C)]
pub struct CapturePin {
    pub ipin_vtbl: *const IPinVtbl,
    pub stream_cfg_vtbl: *const IAMStreamConfigVtbl,
    pub ks_prop_vtbl: *const IKsPropertySetVtbl,
    pub qc_vtbl: *const IQualityControlVtbl,
    pub buf_neg_vtbl: *const IAMBufferNegotiationVtbl,
    pub filter: *mut CaptureFilter,
    is_audio: bool,
    current_video_fmt: Mutex<VideoOutFormat>,
    custom_video_fmt_set: AtomicBool,
    suggested_audio_props: Mutex<ALLOCATOR_PROPERTIES>,
    conn: Mutex<Option<StreamConn>>,
    worker: Mutex<Option<WorkerHandle>>,
}

#[repr(C)]
pub struct CaptureFilter {
    pub base_filter_vtbl: *const IBaseFilterVtbl,
    pub misc_flags_vtbl: *const IAMFilterMiscFlagsVtbl,
    pub ref_count: AtomicU32,
    is_audio: bool,
    clsid: GUID,
    state: AtomicI32,
    t_start: AtomicI64,
    clock: Mutex<*mut c_void>,
    graph: Mutex<*mut c_void>,
    filter_name: Mutex<String>,
    pin: *mut CapturePin,
}

unsafe impl Send for CaptureFilter {}
unsafe impl Sync for CaptureFilter {}
unsafe impl Send for CapturePin {}
unsafe impl Sync for CapturePin {}

impl CaptureFilter {
    pub fn new_boxed(is_audio: bool) -> *mut Self {
        lock_inc();
        let clsid = if is_audio {
            CLSID_LANSTREAM_AUDIO
        } else {
            CLSID_LANSTREAM_VIDEO
        };
        let filter = Box::into_raw(Box::new(Self {
            base_filter_vtbl: &BASE_FILTER_VTBL,
            misc_flags_vtbl: &MISC_FLAGS_VTBL,
            ref_count: AtomicU32::new(1),
            is_audio,
            clsid,
            state: AtomicI32::new(FILTER_STATE_STOPPED),
            t_start: AtomicI64::new(0),
            clock: Mutex::new(null_mut()),
            graph: Mutex::new(null_mut()),
            filter_name: Mutex::new(if is_audio {
                AUDIO_FRIENDLY_NAME.to_owned()
            } else {
                VIDEO_FRIENDLY_NAME.to_owned()
            }),
            pin: null_mut(),
        }));

        let pin = Box::into_raw(Box::new(CapturePin {
            ipin_vtbl: &IPIN_VTBL,
            stream_cfg_vtbl: &IAM_STREAM_CONFIG_VTBL,
            ks_prop_vtbl: &IKS_PROPERTY_SET_VTBL,
            qc_vtbl: &IQUALITY_CONTROL_VTBL,
            buf_neg_vtbl: &IAM_BUFFER_NEGOTIATION_VTBL,
            filter,
            is_audio,
            current_video_fmt: Mutex::new(VideoOutFormat::default_1080p60()),
            custom_video_fmt_set: AtomicBool::new(false),
            suggested_audio_props: Mutex::new(ALLOCATOR_PROPERTIES {
                cBuffers: 12,
                cbBuffer: 1920,
                cbAlign: 1,
                cbPrefix: 0,
            }),
            conn: Mutex::new(None),
            worker: Mutex::new(None),
        }));

        unsafe {
            (*filter).pin = pin;
        }
        filter
    }

    unsafe fn add_ref_inner(&self) -> u32 {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe fn release_inner(this: *mut Self) -> u32 {
        let prev = (*this).ref_count.fetch_sub(1, Ordering::AcqRel);
        let rem = prev - 1;
        if rem == 0 {
            if !(*this).pin.is_null() {
                (*(*this).pin).stop_worker();
                (*(*this).pin).disconnect_inner(true);
                drop(Box::from_raw((*this).pin));
                (*this).pin = null_mut();
            }
            if let Ok(mut g) = (*this).clock.lock() {
                if !g.is_null() {
                    com_release(*g);
                    *g = null_mut();
                }
            }
            drop(Box::from_raw(this));
            lock_dec();
        }
        rem
    }
}

impl CapturePin {
    fn preferred_video_format(&self) -> VideoOutFormat {
        if !self.custom_video_fmt_set.load(Ordering::Acquire) {
            let tel = lanstream_shm::peek_default_video_telemetry();
            if tel.active
                && tel.width >= 16
                && tel.width <= 3840
                && tel.height >= 16
                && tel.height <= 2160
            {
                let mut fmt = self.current_video_fmt.lock().map(|g| *g).unwrap_or_else(|_| VideoOutFormat::default_1080p60());
                fmt.width = tel.width & !1;
                fmt.height = tel.height & !1;
                fmt.fps = tel.fps.clamp(10, 240);
                return fmt;
            }
        }
        self.current_video_fmt
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|_| VideoOutFormat::default_1080p60())
    }

    unsafe fn disconnect_inner(&self, force: bool) -> i32 {
        if !force {
            let st = (*self.filter).state.load(Ordering::Acquire);
            if st != FILTER_STATE_STOPPED {
                return VFW_E_NOT_STOPPED;
            }
        }
        let Ok(mut guard) = self.conn.lock() else {
            return E_FAIL;
        };
        let Some(mut conn) = guard.take() else {
            return S_FALSE;
        };
        if !conn.allocator.is_null() {
            allocator_decommit(conn.allocator);
            com_release(conn.allocator);
            conn.allocator = null_mut();
        }
        if !conn.mem_input.is_null() {
            com_release(conn.mem_input);
            conn.mem_input = null_mut();
        }
        if !conn.connected_to.is_null() {
            com_release(conn.connected_to);
            conn.connected_to = null_mut();
        }
        free_media_type(&mut conn.mt);
        S_OK
    }

    unsafe fn start_worker(&self) -> i32 {
        let Ok(mut wguard) = self.worker.lock() else {
            return E_FAIL;
        };
        if wguard.is_some() {
            return S_OK;
        }
        let Ok(cguard) = self.conn.lock() else {
            return E_FAIL;
        };
        let Some(ref conn) = *cguard else {
            return S_OK;
        };
        let hr = allocator_commit(conn.allocator);
        if hr < 0 {
            return hr;
        }

        let alloc = conn.allocator;
        let mem_in = conn.mem_input;
        com_add_ref(alloc);
        com_add_ref(mem_in);

        let is_audio = self.is_audio;
        let vfmt = conn.video_fmt;
        let chunk_frames = conn.audio_chunk_frames;
        let stop_flag = std::sync::Arc::new(AtomicBool::new(false));
        let th_stop = std::sync::Arc::clone(&stop_flag);
        let alloc_addr = alloc as usize;
        let mem_in_addr = mem_in as usize;

        let join = thread::spawn(move || {
            let alloc_ptr = alloc_addr as *mut c_void;
            let mem_in_ptr = mem_in_addr as *mut c_void;
            if is_audio {
                run_audio_push_loop(th_stop, alloc_ptr, mem_in_ptr, chunk_frames);
            } else {
                run_video_push_loop(th_stop, alloc_ptr, mem_in_ptr, vfmt);
            }
            com_release(mem_in_ptr);
            com_release(alloc_ptr);
        });

        *wguard = Some(WorkerHandle {
            stop_flag,
            join: Some(join),
        });
        S_OK
    }

    unsafe fn stop_worker(&self) {
        let mut handle = match self.worker.lock() {
            Ok(mut g) => g.take(),
            Err(_) => None,
        };
        let Some(ref mut wh) = handle else {
            return;
        };
        wh.stop_flag.store(true, Ordering::Release);
        if let Ok(cguard) = self.conn.lock() {
            if let Some(ref conn) = *cguard {
                if !conn.allocator.is_null() {
                    // Crucial DirectShow pattern: Decommit wakes blocked GetBuffer calls immediately.
                    allocator_decommit(conn.allocator);
                }
            }
        }
        if let Some(j) = wh.join.take() {
            let _ = j.join();
        }
    }
}

unsafe fn allocator_commit(alloc: *mut c_void) -> i32 {
    if alloc.is_null() {
        return E_POINTER;
    }
    let vt = *(alloc as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(5));
    f(alloc)
}

unsafe fn allocator_decommit(alloc: *mut c_void) -> i32 {
    if alloc.is_null() {
        return E_POINTER;
    }
    let vt = *(alloc as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(6));
    f(alloc)
}

unsafe fn allocator_get_buffer(alloc: *mut c_void, pp_buf: *mut *mut c_void) -> i32 {
    let vt = *(alloc as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut *mut c_void, *const i64, *const i64, u32) -> i32 =
        std::mem::transmute(*vt.add(7));
    f(alloc, pp_buf, null(), null(), 0)
}

unsafe fn allocator_set_properties(
    alloc: *mut c_void,
    req: *const ALLOCATOR_PROPERTIES,
    actual: *mut ALLOCATOR_PROPERTIES,
) -> i32 {
    let vt = *(alloc as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *const ALLOCATOR_PROPERTIES, *mut ALLOCATOR_PROPERTIES) -> i32 =
        std::mem::transmute(*vt.add(3));
    f(alloc, req, actual)
}

unsafe fn mem_input_get_allocator(mem_in: *mut c_void, pp_alloc: *mut *mut c_void) -> i32 {
    let vt = *(mem_in as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*vt.add(3));
    f(mem_in, pp_alloc)
}

unsafe fn mem_input_notify_allocator(mem_in: *mut c_void, alloc: *mut c_void, read_only: i32) -> i32 {
    let vt = *(mem_in as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut c_void, i32) -> i32 = std::mem::transmute(*vt.add(4));
    f(mem_in, alloc, read_only)
}

unsafe fn mem_input_receive(mem_in: *mut c_void, sample: *mut c_void) -> i32 {
    let vt = *(mem_in as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut c_void) -> i32 = std::mem::transmute(*vt.add(6));
    f(mem_in, sample)
}

unsafe fn sample_get_pointer(sample: *mut c_void, pp: *mut *mut u8) -> i32 {
    let vt = *(sample as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut *mut u8) -> i32 = std::mem::transmute(*vt.add(3));
    f(sample, pp)
}

unsafe fn sample_get_size(sample: *mut c_void) -> i32 {
    let vt = *(sample as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(4));
    f(sample)
}

unsafe fn sample_set_time(sample: *mut c_void, t1: *const i64, t2: *const i64) -> i32 {
    let vt = *(sample as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *const i64, *const i64) -> i32 = std::mem::transmute(*vt.add(6));
    f(sample, t1, t2)
}

unsafe fn sample_set_sync_point(sample: *mut c_void, val: i32) -> i32 {
    let vt = *(sample as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, i32) -> i32 = std::mem::transmute(*vt.add(8));
    f(sample, val)
}

unsafe fn sample_set_actual_data_length(sample: *mut c_void, len: i32) -> i32 {
    let vt = *(sample as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, i32) -> i32 = std::mem::transmute(*vt.add(12));
    f(sample, len)
}

fn pace_until_qpc(target_qpc: i64, freq: i64, stop_flag: &AtomicBool) -> bool {
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let now = qpc_now();
        let rem = target_qpc - now;
        if rem <= 0 {
            return true;
        }
        let rem_ms = (rem * 1000) / freq;
        if rem_ms >= 2 {
            unsafe {
                Sleep((rem_ms - 1).min(15) as u32);
            }
        } else {
            std::hint::spin_loop();
        }
    }
}

unsafe fn run_video_push_loop(
    stop_flag: std::sync::Arc<AtomicBool>,
    alloc: *mut c_void,
    mem_in: *mut c_void,
    fmt: VideoOutFormat,
) {
    let shm = ShmVideoReader::open_default().ok();
    let standby_nv12 = build_standby_nv12_640x360();
    let mut scratch_nv12 = Vec::new();
    let frame_bytes = fmt.byte_len();
    let interval_100ns = fmt.interval_100ns();
    let freq = qpc_freq();
    let start_qpc = qpc_now();
    let mut frame_idx: i64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        let due_qpc = start_qpc + ((frame_idx * interval_100ns * freq) / 10_000_000);
        if !pace_until_qpc(due_qpc, freq, &stop_flag) {
            break;
        }

        let mut sample: *mut c_void = null_mut();
        let hr = allocator_get_buffer(alloc, &mut sample);
        if hr < 0 || sample.is_null() {
            break;
        }

        let mut ptr: *mut u8 = null_mut();
        let cap = sample_get_size(sample).max(0) as usize;
        if sample_get_pointer(sample, &mut ptr) >= 0 && !ptr.is_null() && cap >= frame_bytes {
            let dst = std::slice::from_raw_parts_mut(ptr, frame_bytes);
            if let Some((sw, sh, _seq)) = shm.as_ref().and_then(|r| r.read_latest_nv12(&mut scratch_nv12)) {
                write_nv12_into_output(&scratch_nv12, sw, sh, &fmt, dst);
            } else {
                write_nv12_into_output(&standby_nv12, 640, 360, &fmt, dst);
            }
            sample_set_actual_data_length(sample, frame_bytes as i32);
            sample_set_sync_point(sample, 1);
            let rt_start = frame_idx * interval_100ns;
            let rt_end = rt_start + interval_100ns;
            sample_set_time(sample, &rt_start, &rt_end);
            let _ = mem_input_receive(mem_in, sample);
        }

        com_release(sample);
        frame_idx += 1;
    }
}

unsafe fn run_audio_push_loop(
    stop_flag: std::sync::Arc<AtomicBool>,
    alloc: *mut c_void,
    mem_in: *mut c_void,
    chunk_frames: usize,
) {
    let shm = ShmAudioReader::open_default().ok();
    let mut cursor = 0u64;
    let mut pcm_i16 = vec![0i16; chunk_frames * 2];
    let byte_len = chunk_frames * 4;
    let interval_100ns = (chunk_frames as i64 * 10_000_000) / (AUDIO_SAMPLE_RATE as i64);
    let freq = qpc_freq();
    let start_qpc = qpc_now();
    let mut chunk_idx: i64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        let due_qpc = start_qpc + ((chunk_idx * interval_100ns * freq) / 10_000_000);
        if !pace_until_qpc(due_qpc, freq, &stop_flag) {
            break;
        }

        let mut sample: *mut c_void = null_mut();
        let hr = allocator_get_buffer(alloc, &mut sample);
        if hr < 0 || sample.is_null() {
            break;
        }

        if let Some(ref r) = shm {
            r.read_s16_stereo(&mut cursor, &mut pcm_i16);
        } else {
            pcm_i16.fill(0);
        }

        let mut ptr: *mut u8 = null_mut();
        let cap = sample_get_size(sample).max(0) as usize;
        if sample_get_pointer(sample, &mut ptr) >= 0 && !ptr.is_null() && cap >= byte_len {
            copy_nonoverlapping(pcm_i16.as_ptr() as *const u8, ptr, byte_len);
            sample_set_actual_data_length(sample, byte_len as i32);
            sample_set_sync_point(sample, 1);
            let rt_start = chunk_idx * interval_100ns;
            let rt_end = rt_start + interval_100ns;
            sample_set_time(sample, &rt_start, &rt_end);
            let _ = mem_input_receive(mem_in, sample);
        }

        com_release(sample);
        chunk_idx += 1;
    }
}

// =========================================================================
// IEnumPins & IEnumMediaTypes
// =========================================================================

#[repr(C)]
struct EnumPinsObj {
    vtbl: *const IEnumPinsVtbl,
    ref_count: AtomicU32,
    pin: *mut CapturePin,
    pos: AtomicU32,
}

unsafe extern "system" fn enum_pins_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let g = &*riid;
    if *g == IID_IUNKNOWN || *g == IID_IENUM_PINS {
        *ppv = this;
        enum_pins_add_ref(this);
        S_OK
    } else {
        *ppv = null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn enum_pins_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut EnumPinsObj)).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn enum_pins_release(this: *mut c_void) -> u32 {
    let obj = this as *mut EnumPinsObj;
    let rem = (*obj).ref_count.fetch_sub(1, Ordering::AcqRel) - 1;
    if rem == 0 {
        CaptureFilter::release_inner((*(*obj).pin).filter);
        drop(Box::from_raw(obj));
        lock_dec();
    }
    rem
}

unsafe extern "system" fn enum_pins_next(
    this: *mut c_void,
    c_pins: u32,
    pp_pins: *mut *mut c_void,
    pc_fetched: *mut u32,
) -> i32 {
    if pp_pins.is_null() {
        return E_POINTER;
    }
    let obj = &*(this as *const EnumPinsObj);
    let mut fetched = 0u32;
    if c_pins > 0 && obj.pos.load(Ordering::Acquire) == 0 {
        obj.pos.store(1, Ordering::Release);
        *pp_pins = &mut (*obj.pin).ipin_vtbl as *mut _ as *mut c_void;
        (*(*obj.pin).filter).add_ref_inner();
        fetched = 1;
    }
    if !pc_fetched.is_null() {
        *pc_fetched = fetched;
    }
    if fetched == c_pins {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn enum_pins_skip(this: *mut c_void, c_pins: u32) -> i32 {
    let obj = &*(this as *const EnumPinsObj);
    let pos = obj.pos.load(Ordering::Acquire);
    let next = pos.saturating_add(c_pins);
    if next <= 1 {
        obj.pos.store(next, Ordering::Release);
        S_OK
    } else {
        obj.pos.store(1, Ordering::Release);
        S_FALSE
    }
}

unsafe extern "system" fn enum_pins_reset(this: *mut c_void) -> i32 {
    (*(this as *mut EnumPinsObj)).pos.store(0, Ordering::Release);
    S_OK
}

unsafe extern "system" fn enum_pins_clone(this: *mut c_void, pp_enum: *mut *mut c_void) -> i32 {
    if pp_enum.is_null() {
        return E_POINTER;
    }
    let obj = &*(this as *const EnumPinsObj);
    (*(*obj.pin).filter).add_ref_inner();
    lock_inc();
    let cloned = Box::into_raw(Box::new(EnumPinsObj {
        vtbl: &IENUM_PINS_VTBL,
        ref_count: AtomicU32::new(1),
        pin: obj.pin,
        pos: AtomicU32::new(obj.pos.load(Ordering::Acquire)),
    }));
    *pp_enum = cloned as *mut c_void;
    S_OK
}

static IENUM_PINS_VTBL: IEnumPinsVtbl = IEnumPinsVtbl {
    QueryInterface: enum_pins_qi,
    AddRef: enum_pins_add_ref,
    Release: enum_pins_release,
    Next: enum_pins_next,
    Skip: enum_pins_skip,
    Reset: enum_pins_reset,
    Clone: enum_pins_clone,
};

#[repr(C)]
struct EnumMediaTypesObj {
    vtbl: *const IEnumMediaTypesVtbl,
    ref_count: AtomicU32,
    pin: *mut CapturePin,
    pos: AtomicU32,
}

unsafe extern "system" fn enum_mt_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let g = &*riid;
    if *g == IID_IUNKNOWN || *g == IID_IENUM_MEDIA_TYPES {
        *ppv = this;
        enum_mt_add_ref(this);
        S_OK
    } else {
        *ppv = null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn enum_mt_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut EnumMediaTypesObj)).ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn enum_mt_release(this: *mut c_void) -> u32 {
    let obj = this as *mut EnumMediaTypesObj;
    let rem = (*obj).ref_count.fetch_sub(1, Ordering::AcqRel) - 1;
    if rem == 0 {
        CaptureFilter::release_inner((*(*obj).pin).filter);
        drop(Box::from_raw(obj));
        lock_dec();
    }
    rem
}

unsafe extern "system" fn enum_mt_next(
    this: *mut c_void,
    c_mt: u32,
    pp_mt: *mut *mut AM_MEDIA_TYPE,
    pc_fetched: *mut u32,
) -> i32 {
    if pp_mt.is_null() {
        return E_POINTER;
    }
    let obj = &*(this as *const EnumMediaTypesObj);
    let pin = &*obj.pin;
    let total = if pin.is_audio { 1usize } else { VIDEO_CAP_COUNT + 1 };
    let mut fetched = 0u32;

    for i in 0..c_mt as usize {
        let cur = obj.pos.load(Ordering::Acquire) as usize;
        if cur >= total {
            break;
        }
        let mt_res = if pin.is_audio {
            create_audio_media_type(AUDIO_SAMPLE_RATE, 2)
        } else if cur == 0 {
            let f = pin.preferred_video_format();
            create_video_media_type(f.width, f.height, f.fps, f.pix.to_subtype(), 0)
        } else {
            let p = get_video_preset(cur - 1).unwrap();
            create_video_media_type(p.width, p.height, p.fps, p.pix.to_subtype(), 0)
        };
        let Ok(mt) = mt_res else {
            return E_OUTOFMEMORY;
        };
        *pp_mt.add(i) = mt;
        obj.pos.store((cur + 1) as u32, Ordering::Release);
        fetched += 1;
    }

    if !pc_fetched.is_null() {
        *pc_fetched = fetched;
    }
    if fetched == c_mt {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn enum_mt_skip(this: *mut c_void, c_mt: u32) -> i32 {
    let obj = &*(this as *const EnumMediaTypesObj);
    let total = if (*obj.pin).is_audio { 1u32 } else { (VIDEO_CAP_COUNT + 1) as u32 };
    let next = obj.pos.load(Ordering::Acquire).saturating_add(c_mt);
    if next <= total {
        obj.pos.store(next, Ordering::Release);
        S_OK
    } else {
        obj.pos.store(total, Ordering::Release);
        S_FALSE
    }
}

unsafe extern "system" fn enum_mt_reset(this: *mut c_void) -> i32 {
    (*(this as *mut EnumMediaTypesObj)).pos.store(0, Ordering::Release);
    S_OK
}

unsafe extern "system" fn enum_mt_clone(this: *mut c_void, pp_enum: *mut *mut c_void) -> i32 {
    if pp_enum.is_null() {
        return E_POINTER;
    }
    let obj = &*(this as *const EnumMediaTypesObj);
    (*(*obj.pin).filter).add_ref_inner();
    lock_inc();
    let cloned = Box::into_raw(Box::new(EnumMediaTypesObj {
        vtbl: &IENUM_MEDIA_TYPES_VTBL,
        ref_count: AtomicU32::new(1),
        pin: obj.pin,
        pos: AtomicU32::new(obj.pos.load(Ordering::Acquire)),
    }));
    *pp_enum = cloned as *mut c_void;
    S_OK
}

static IENUM_MEDIA_TYPES_VTBL: IEnumMediaTypesVtbl = IEnumMediaTypesVtbl {
    QueryInterface: enum_mt_qi,
    AddRef: enum_mt_add_ref,
    Release: enum_mt_release,
    Next: enum_mt_next,
    Skip: enum_mt_skip,
    Reset: enum_mt_reset,
    Clone: enum_mt_clone,
};

// =========================================================================
// IBaseFilter & IAMFilterMiscFlags
// =========================================================================

unsafe extern "system" fn filter_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let f = this as *mut CaptureFilter;
    let g = &*riid;
    if *g == IID_IUNKNOWN || *g == IID_IPERSIST || *g == IID_IMEDIA_FILTER || *g == IID_IBASE_FILTER {
        *ppv = &mut (*f).base_filter_vtbl as *mut _ as *mut c_void;
        (*f).add_ref_inner();
        S_OK
    } else if *g == IID_IAM_FILTER_MISC_FLAGS {
        *ppv = &mut (*f).misc_flags_vtbl as *mut _ as *mut c_void;
        (*f).add_ref_inner();
        S_OK
    } else {
        *ppv = null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn filter_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut CaptureFilter)).add_ref_inner()
}

unsafe extern "system" fn filter_release(this: *mut c_void) -> u32 {
    CaptureFilter::release_inner(this as *mut CaptureFilter)
}

unsafe extern "system" fn filter_get_class_id(this: *mut c_void, p_class_id: *mut GUID) -> i32 {
    if p_class_id.is_null() {
        return E_POINTER;
    }
    *p_class_id = (*(this as *const CaptureFilter)).clsid;
    S_OK
}

unsafe extern "system" fn filter_stop(this: *mut c_void) -> i32 {
    let f = &*(this as *const CaptureFilter);
    f.state.store(FILTER_STATE_STOPPED, Ordering::Release);
    if !f.pin.is_null() {
        (*f.pin).stop_worker();
    }
    S_OK
}

unsafe extern "system" fn filter_pause(this: *mut c_void) -> i32 {
    let f = &*(this as *const CaptureFilter);
    f.state.store(FILTER_STATE_PAUSED, Ordering::Release);
    if !f.pin.is_null() {
        return (*f.pin).start_worker();
    }
    S_OK
}

unsafe extern "system" fn filter_run(this: *mut c_void, t_start: i64) -> i32 {
    let f = &*(this as *const CaptureFilter);
    f.t_start.store(t_start, Ordering::Release);
    f.state.store(FILTER_STATE_RUNNING, Ordering::Release);
    if !f.pin.is_null() {
        return (*f.pin).start_worker();
    }
    S_OK
}

unsafe extern "system" fn filter_get_state(
    this: *mut c_void,
    _ms_timeout: u32,
    state: *mut i32,
) -> i32 {
    if state.is_null() {
        return E_POINTER;
    }
    *state = (*(this as *const CaptureFilter)).state.load(Ordering::Acquire);
    S_OK
}

unsafe extern "system" fn filter_set_sync_source(this: *mut c_void, p_clock: *mut c_void) -> i32 {
    let f = &*(this as *const CaptureFilter);
    let Ok(mut g) = f.clock.lock() else {
        return E_FAIL;
    };
    if *g == p_clock {
        return S_OK;
    }
    if !p_clock.is_null() {
        com_add_ref(p_clock);
    }
    let old = *g;
    *g = p_clock;
    if !old.is_null() {
        com_release(old);
    }
    S_OK
}

unsafe extern "system" fn filter_get_sync_source(
    this: *mut c_void,
    pp_clock: *mut *mut c_void,
) -> i32 {
    if pp_clock.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *const CaptureFilter);
    let Ok(g) = f.clock.lock() else {
        return E_FAIL;
    };
    *pp_clock = *g;
    if !g.is_null() {
        com_add_ref(*g);
    }
    S_OK
}

unsafe extern "system" fn filter_enum_pins(
    this: *mut c_void,
    pp_enum: *mut *mut c_void,
) -> i32 {
    if pp_enum.is_null() {
        return E_POINTER;
    }
    let f = this as *mut CaptureFilter;
    (*f).add_ref_inner();
    lock_inc();
    let e = Box::into_raw(Box::new(EnumPinsObj {
        vtbl: &IENUM_PINS_VTBL,
        ref_count: AtomicU32::new(1),
        pin: (*f).pin,
        pos: AtomicU32::new(0),
    }));
    *pp_enum = e as *mut c_void;
    S_OK
}

unsafe extern "system" fn filter_find_pin(
    this: *mut c_void,
    id: *const u16,
    pp_pin: *mut *mut c_void,
) -> i32 {
    if pp_pin.is_null() {
        return E_POINTER;
    }
    *pp_pin = null_mut();
    if id.is_null() {
        return E_POINTER;
    }
    let mut len = 0usize;
    while *id.add(len) != 0 && len < 64 {
        len += 1;
    }
    let req = String::from_utf16_lossy(std::slice::from_raw_parts(id, len));
    let f = &*(this as *const CaptureFilter);
    let pin_id = if f.is_audio { "Capture Audio" } else { "Capture" };
    if req == pin_id || req == "0" {
        *pp_pin = &mut (*f.pin).ipin_vtbl as *mut _ as *mut c_void;
        f.add_ref_inner();
        S_OK
    } else {
        VFW_E_NOT_FOUND
    }
}

unsafe extern "system" fn filter_query_filter_info(
    this: *mut c_void,
    p_info: *mut FILTER_INFO,
) -> i32 {
    if p_info.is_null() {
        return E_POINTER;
    }
    let f = &*(this as *const CaptureFilter);
    *p_info = zeroed();
    if let Ok(name) = f.filter_name.lock() {
        copy_wide_fixed(&name, &mut (*p_info).achName);
    }
    if let Ok(g) = f.graph.lock() {
        if !g.is_null() {
            com_add_ref(*g);
            (*p_info).pGraph = *g;
        }
    }
    S_OK
}

unsafe extern "system" fn filter_join_filter_graph(
    this: *mut c_void,
    p_graph: *mut c_void,
    p_name: *const u16,
) -> i32 {
    let f = &*(this as *const CaptureFilter);
    if let Ok(mut g) = f.graph.lock() {
        // DirectShow rule: do NOT AddRef FilterGraph to avoid circular references.
        *g = p_graph;
    }
    if !p_name.is_null() {
        let mut len = 0usize;
        while *p_name.add(len) != 0 && len < 127 {
            len += 1;
        }
        let nm = String::from_utf16_lossy(std::slice::from_raw_parts(p_name, len));
        if let Ok(mut g) = f.filter_name.lock() {
            *g = nm;
        }
    }
    S_OK
}

unsafe extern "system" fn filter_query_vendor_info(
    _this: *mut c_void,
    _p_vendor_info: *mut *mut u16,
) -> i32 {
    E_NOTIMPL
}

static BASE_FILTER_VTBL: IBaseFilterVtbl = IBaseFilterVtbl {
    QueryInterface: filter_qi,
    AddRef: filter_add_ref,
    Release: filter_release,
    GetClassID: filter_get_class_id,
    Stop: filter_stop,
    Pause: filter_pause,
    Run: filter_run,
    GetState: filter_get_state,
    SetSyncSource: filter_set_sync_source,
    GetSyncSource: filter_get_sync_source,
    EnumPins: filter_enum_pins,
    FindPin: filter_find_pin,
    QueryFilterInfo: filter_query_filter_info,
    JoinFilterGraph: filter_join_filter_graph,
    QueryVendorInfo: filter_query_vendor_info,
};

#[inline]
unsafe fn filter_from_misc(this: *mut c_void) -> *mut CaptureFilter {
    (this as *mut u8).sub(offset_of!(CaptureFilter, misc_flags_vtbl)) as *mut CaptureFilter
}

unsafe extern "system" fn misc_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    filter_qi(filter_from_misc(this) as *mut c_void, riid, ppv)
}

unsafe extern "system" fn misc_add_ref(this: *mut c_void) -> u32 {
    (*filter_from_misc(this)).add_ref_inner()
}

unsafe extern "system" fn misc_release(this: *mut c_void) -> u32 {
    CaptureFilter::release_inner(filter_from_misc(this))
}

unsafe extern "system" fn misc_get_flags(_this: *mut c_void) -> u32 {
    AM_FILTER_MISC_FLAGS_IS_SOURCE
}

static MISC_FLAGS_VTBL: IAMFilterMiscFlagsVtbl = IAMFilterMiscFlagsVtbl {
    QueryInterface: misc_qi,
    AddRef: misc_add_ref,
    Release: misc_release,
    GetMiscFlags: misc_get_flags,
};

// =========================================================================
// CapturePin COM Interfaces (IPin, IAMStreamConfig, IKsPropertySet, IQualityControl, IAMBufferNegotiation)
// =========================================================================

#[inline]
unsafe fn pin_from_ipin(this: *mut c_void) -> *mut CapturePin {
    this as *mut CapturePin
}
#[inline]
unsafe fn pin_from_sc(this: *mut c_void) -> *mut CapturePin {
    (this as *mut u8).sub(offset_of!(CapturePin, stream_cfg_vtbl)) as *mut CapturePin
}
#[inline]
unsafe fn pin_from_ks(this: *mut c_void) -> *mut CapturePin {
    (this as *mut u8).sub(offset_of!(CapturePin, ks_prop_vtbl)) as *mut CapturePin
}
#[inline]
unsafe fn pin_from_qc(this: *mut c_void) -> *mut CapturePin {
    (this as *mut u8).sub(offset_of!(CapturePin, qc_vtbl)) as *mut CapturePin
}
#[inline]
unsafe fn pin_from_bn(this: *mut c_void) -> *mut CapturePin {
    (this as *mut u8).sub(offset_of!(CapturePin, buf_neg_vtbl)) as *mut CapturePin
}

unsafe extern "system" fn pin_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let pin = pin_from_ipin(this);
    let g = &*riid;
    if *g == IID_IUNKNOWN || *g == IID_IPIN {
        *ppv = &mut (*pin).ipin_vtbl as *mut _ as *mut c_void;
    } else if *g == IID_IAM_STREAM_CONFIG {
        *ppv = &mut (*pin).stream_cfg_vtbl as *mut _ as *mut c_void;
    } else if *g == IID_IKS_PROPERTY_SET {
        *ppv = &mut (*pin).ks_prop_vtbl as *mut _ as *mut c_void;
    } else if *g == IID_IQUALITY_CONTROL {
        *ppv = &mut (*pin).qc_vtbl as *mut _ as *mut c_void;
    } else if *g == IID_IAM_BUFFER_NEGOTIATION {
        *ppv = &mut (*pin).buf_neg_vtbl as *mut _ as *mut c_void;
    } else {
        *ppv = null_mut();
        return E_NOINTERFACE;
    }
    (*(*pin).filter).add_ref_inner();
    S_OK
}

unsafe extern "system" fn pin_add_ref(this: *mut c_void) -> u32 {
    (*(*(this as *mut CapturePin)).filter).add_ref_inner()
}

unsafe extern "system" fn pin_release(this: *mut c_void) -> u32 {
    CaptureFilter::release_inner((*(this as *mut CapturePin)).filter)
}

unsafe fn media_type_matches_filter(cand: &AM_MEDIA_TYPE, filter: &AM_MEDIA_TYPE) -> bool {
    if filter.majortype != GUID_NULL && filter.majortype != cand.majortype {
        return false;
    }
    if filter.subtype != GUID_NULL && filter.subtype != cand.subtype {
        return false;
    }
    if filter.formattype != GUID_NULL && filter.formattype != cand.formattype {
        return false;
    }
    true
}

unsafe fn pin_receive_connection(pin: *mut c_void, self_ipin: *mut c_void, mt: *const AM_MEDIA_TYPE) -> i32 {
    let vt = *(pin as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> i32 =
        std::mem::transmute(*vt.add(4));
    f(pin, self_ipin, mt)
}

unsafe extern "system" fn pin_connect(
    this: *mut c_void,
    p_receive_pin: *mut c_void,
    pmt: *const AM_MEDIA_TYPE,
) -> i32 {
    if p_receive_pin.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *const CapturePin);
    {
        let Ok(cguard) = pin.conn.lock() else {
            return E_FAIL;
        };
        if cguard.is_some() {
            return VFW_E_ALREADY_CONNECTED;
        }
    }

    let mut mem_input: *mut c_void = null_mut();
    if com_query_interface(p_receive_pin, &IID_IMEM_INPUT_PIN, &mut mem_input) < 0 || mem_input.is_null() {
        return VFW_E_NO_ACCEPTABLE_TYPES;
    }

    let self_ipin = &(*pin).ipin_vtbl as *const _ as *mut c_void;
    let mut chosen_mt: *mut AM_MEDIA_TYPE = null_mut();
    let mut chosen_vfmt = pin.preferred_video_format();

    let try_mt = |mt_ptr: *mut AM_MEDIA_TYPE| -> bool {
        if !pmt.is_null() && !media_type_matches_filter(&*mt_ptr, &*pmt) {
            return false;
        }
        pin_receive_connection(p_receive_pin, self_ipin, mt_ptr) >= 0
    };

    if pin.is_audio {
        if !pmt.is_null() && (*pmt).majortype != GUID_NULL && !(*pmt).pbFormat.is_null() {
            if validate_audio_media_type(&*pmt).is_ok() {
                if let Ok(copy_mt) = create_audio_media_type(AUDIO_SAMPLE_RATE, 2) {
                    if try_mt(copy_mt) {
                        chosen_mt = copy_mt;
                    } else {
                        delete_media_type(copy_mt);
                    }
                }
            }
        }
        if chosen_mt.is_null() {
            if let Ok(def_mt) = create_audio_media_type(AUDIO_SAMPLE_RATE, 2) {
                if try_mt(def_mt) {
                    chosen_mt = def_mt;
                } else {
                    delete_media_type(def_mt);
                }
            }
        }
    } else {
        // 1. Exact caller media type if specified
        if !pmt.is_null() && (*pmt).majortype != GUID_NULL && !(*pmt).pbFormat.is_null() {
            if let Ok(req_fmt) = parse_video_media_type(&*pmt) {
                let raw_h = if req_fmt.bottom_up_rgb {
                    req_fmt.height as i32
                } else {
                    -(req_fmt.height as i32)
                };
                if let Ok(mt) = create_video_media_type(
                    req_fmt.width,
                    req_fmt.height,
                    req_fmt.fps,
                    req_fmt.pix.to_subtype(),
                    if req_fmt.pix == PixelFormat::Rgb32 { raw_h } else { 0 },
                ) {
                    if try_mt(mt) {
                        chosen_mt = mt;
                        chosen_vfmt = req_fmt;
                    } else {
                        delete_media_type(mt);
                    }
                }
            }
        }
        // 2. Current preferred format (active stream dimensions or user SetFormat)
        if chosen_mt.is_null() {
            let f = pin.preferred_video_format();
            if let Ok(mt) = create_video_media_type(f.width, f.height, f.fps, f.pix.to_subtype(), 0) {
                if try_mt(mt) {
                    chosen_mt = mt;
                    chosen_vfmt = f;
                } else {
                    delete_media_type(mt);
                }
            }
        }
        // 3. Fallback capability sweep across NV12 -> YUY2 -> RGB32 and resolutions
        if chosen_mt.is_null() {
            for idx in 0..VIDEO_CAP_COUNT {
                let p = get_video_preset(idx).unwrap();
                let vf = VideoOutFormat {
                    width: p.width,
                    height: p.height,
                    fps: p.fps,
                    pix: p.pix,
                    bottom_up_rgb: p.pix == PixelFormat::Rgb32,
                };
                if let Ok(mt) = create_video_media_type(p.width, p.height, p.fps, p.pix.to_subtype(), 0) {
                    if try_mt(mt) {
                        chosen_mt = mt;
                        chosen_vfmt = vf;
                        break;
                    }
                    delete_media_type(mt);
                }
            }
        }
    }

    if chosen_mt.is_null() {
        com_release(mem_input);
        return VFW_E_NO_ACCEPTABLE_TYPES;
    }

    let mut alloc: *mut c_void = null_mut();
    let got_alloc = mem_input_get_allocator(mem_input, &mut alloc) >= 0 && !alloc.is_null();
    if !got_alloc {
        if CoCreateInstance(
            &CLSID_MEMORY_ALLOCATOR,
            null(),
            CLSCTX_INPROC_SERVER,
            &IID_IMEM_ALLOCATOR,
            &mut alloc,
        ) < 0
            || alloc.is_null()
        {
            delete_media_type(chosen_mt);
            com_release(mem_input);
            return E_OUTOFMEMORY;
        }
    }

    let (desired, audio_frames) = if pin.is_audio {
        let sug = pin
            .suggested_audio_props
            .lock()
            .map(|g| *g)
            .unwrap_or(ALLOCATOR_PROPERTIES {
                cBuffers: 12,
                cbBuffer: 1920,
                cbAlign: 1,
                cbPrefix: 0,
            });
        let cb_buf = sug.cbBuffer.clamp(1920, 19_200) & !3;
        let frames = (cb_buf as usize) / 4;
        (
            ALLOCATOR_PROPERTIES {
                cBuffers: sug.cBuffers.clamp(4, 32),
                cbBuffer: cb_buf,
                cbAlign: 1,
                cbPrefix: 0,
            },
            frames,
        )
    } else {
        (
            ALLOCATOR_PROPERTIES {
                cBuffers: 4,
                cbBuffer: (chosen_vfmt.byte_len().max(64)) as i32,
                cbAlign: 1,
                cbPrefix: 0,
            },
            0usize,
        )
    };

    let mut actual: ALLOCATOR_PROPERTIES = zeroed();
    if allocator_set_properties(alloc, &desired, &mut actual) < 0 {
        com_release(alloc);
        delete_media_type(chosen_mt);
        com_release(mem_input);
        return E_FAIL;
    }
    let _ = mem_input_notify_allocator(mem_input, alloc, 0);

    com_add_ref(p_receive_pin);
    let mut stored_mt: AM_MEDIA_TYPE = zeroed();
    let _ = copy_media_type(&mut stored_mt, &*chosen_mt);
    delete_media_type(chosen_mt);

    if let Ok(mut cguard) = pin.conn.lock() {
        *cguard = Some(StreamConn {
            connected_to: p_receive_pin,
            mem_input,
            allocator: alloc,
            mt: stored_mt,
            video_fmt: chosen_vfmt,
            audio_chunk_frames: audio_frames,
        });
    }
    S_OK
}

unsafe extern "system" fn pin_receive_conn(
    _this: *mut c_void,
    _p_pin: *mut c_void,
    _pmt: *const AM_MEDIA_TYPE,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn pin_disconnect(this: *mut c_void) -> i32 {
    (*(this as *const CapturePin)).disconnect_inner(false)
}

unsafe extern "system" fn pin_connected_to(this: *mut c_void, pp_pin: *mut *mut c_void) -> i32 {
    if pp_pin.is_null() {
        return E_POINTER;
    }
    *pp_pin = null_mut();
    let pin = &*(this as *const CapturePin);
    let Ok(cguard) = pin.conn.lock() else {
        return E_FAIL;
    };
    let Some(ref conn) = *cguard else {
        return VFW_E_NOT_CONNECTED;
    };
    com_add_ref(conn.connected_to);
    *pp_pin = conn.connected_to;
    S_OK
}

unsafe extern "system" fn pin_connection_mt(this: *mut c_void, pmt: *mut AM_MEDIA_TYPE) -> i32 {
    if pmt.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *const CapturePin);
    let Ok(cguard) = pin.conn.lock() else {
        return E_FAIL;
    };
    let Some(ref conn) = *cguard else {
        return VFW_E_NOT_CONNECTED;
    };
    copy_media_type(pmt, &conn.mt)
}

unsafe extern "system" fn pin_query_pin_info(this: *mut c_void, p_info: *mut PIN_INFO) -> i32 {
    if p_info.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *const CapturePin);
    *p_info = zeroed();
    (*p_info).dir = PINDIR_OUTPUT;
    (*pin.filter).add_ref_inner();
    (*p_info).pFilter = pin.filter as *mut c_void;
    let nm = if pin.is_audio { "Capture Audio" } else { "Capture" };
    copy_wide_fixed(nm, &mut (*p_info).achName);
    S_OK
}

unsafe extern "system" fn pin_query_direction(_this: *mut c_void, p_dir: *mut i32) -> i32 {
    if p_dir.is_null() {
        return E_POINTER;
    }
    *p_dir = PINDIR_OUTPUT;
    S_OK
}

unsafe extern "system" fn pin_query_id(this: *mut c_void, id: *mut *mut u16) -> i32 {
    if id.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *const CapturePin);
    let txt = if pin.is_audio { "Capture Audio" } else { "Capture" };
    let mem = alloc_co_task_wide(txt);
    if mem.is_null() {
        return E_OUTOFMEMORY;
    }
    *id = mem;
    S_OK
}

unsafe extern "system" fn pin_query_accept(this: *mut c_void, pmt: *const AM_MEDIA_TYPE) -> i32 {
    if pmt.is_null() {
        return E_POINTER;
    }
    let pin = &*(this as *const CapturePin);
    if pin.is_audio {
        if validate_audio_media_type(&*pmt).is_ok() {
            S_OK
        } else {
            S_FALSE
        }
    } else if parse_video_media_type(&*pmt).is_ok() {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn pin_enum_mt(this: *mut c_void, pp_enum: *mut *mut c_void) -> i32 {
    if pp_enum.is_null() {
        return E_POINTER;
    }
    let pin = this as *mut CapturePin;
    (*(*pin).filter).add_ref_inner();
    lock_inc();
    let e = Box::into_raw(Box::new(EnumMediaTypesObj {
        vtbl: &IENUM_MEDIA_TYPES_VTBL,
        ref_count: AtomicU32::new(1),
        pin,
        pos: AtomicU32::new(0),
    }));
    *pp_enum = e as *mut c_void;
    S_OK
}

unsafe extern "system" fn pin_query_internal_conns(
    _this: *mut c_void,
    _ap_pin: *mut *mut c_void,
    _n_pin: *mut u32,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn pin_noop_void(_this: *mut c_void) -> i32 {
    S_OK
}

unsafe extern "system" fn pin_new_segment(
    _this: *mut c_void,
    _t_start: i64,
    _t_stop: i64,
    _rate: f64,
) -> i32 {
    S_OK
}

static IPIN_VTBL: IPinVtbl = IPinVtbl {
    QueryInterface: pin_qi,
    AddRef: pin_add_ref,
    Release: pin_release,
    Connect: pin_connect,
    ReceiveConnection: pin_receive_conn,
    Disconnect: pin_disconnect,
    ConnectedTo: pin_connected_to,
    ConnectionMediaType: pin_connection_mt,
    QueryPinInfo: pin_query_pin_info,
    QueryDirection: pin_query_direction,
    QueryId: pin_query_id,
    QueryAccept: pin_query_accept,
    EnumMediaTypes: pin_enum_mt,
    QueryInternalConnections: pin_query_internal_conns,
    EndOfStream: pin_noop_void,
    BeginFlush: pin_noop_void,
    EndFlush: pin_noop_void,
    NewSegment: pin_new_segment,
};

// IAMStreamConfig
unsafe extern "system" fn sc_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    pin_qi(pin_from_sc(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn sc_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(pin_from_sc(this) as *mut c_void)
}
unsafe extern "system" fn sc_release(this: *mut c_void) -> u32 {
    pin_release(pin_from_sc(this) as *mut c_void)
}

unsafe extern "system" fn sc_set_format(this: *mut c_void, pmt: *const AM_MEDIA_TYPE) -> i32 {
    let pin = &*pin_from_sc(this);
    if pmt.is_null() {
        pin.custom_video_fmt_set.store(false, Ordering::Release);
        return S_OK;
    }
    if pin.is_audio {
        return validate_audio_media_type(&*pmt).err().unwrap_or(S_OK);
    }
    match parse_video_media_type(&*pmt) {
        Ok(fmt) => {
            if let Ok(mut g) = pin.current_video_fmt.lock() {
                *g = fmt;
            }
            pin.custom_video_fmt_set.store(true, Ordering::Release);
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn sc_get_format(this: *mut c_void, ppmt: *mut *mut AM_MEDIA_TYPE) -> i32 {
    if ppmt.is_null() {
        return E_POINTER;
    }
    let pin = &*pin_from_sc(this);
    let mt_res = if pin.is_audio {
        create_audio_media_type(AUDIO_SAMPLE_RATE, 2)
    } else {
        let f = pin.preferred_video_format();
        create_video_media_type(f.width, f.height, f.fps, f.pix.to_subtype(), 0)
    };
    match mt_res {
        Ok(mt) => {
            *ppmt = mt;
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn sc_get_num_caps(
    this: *mut c_void,
    pi_count: *mut i32,
    pi_size: *mut i32,
) -> i32 {
    if pi_count.is_null() || pi_size.is_null() {
        return E_POINTER;
    }
    let pin = &*pin_from_sc(this);
    if pin.is_audio {
        *pi_count = 1;
        *pi_size = size_of::<AUDIO_STREAM_CONFIG_CAPS>() as i32;
    } else {
        *pi_count = VIDEO_CAP_COUNT as i32;
        *pi_size = size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32;
    }
    S_OK
}

unsafe extern "system" fn sc_get_stream_caps(
    this: *mut c_void,
    index: i32,
    ppmt: *mut *mut AM_MEDIA_TYPE,
    p_scc: *mut u8,
) -> i32 {
    if ppmt.is_null() || p_scc.is_null() {
        return E_POINTER;
    }
    if index < 0 {
        return E_INVALIDARG;
    }
    let pin = &*pin_from_sc(this);
    if pin.is_audio {
        if index != 0 {
            return S_FALSE;
        }
        let Ok(mt) = create_audio_media_type(AUDIO_SAMPLE_RATE, 2) else {
            return E_OUTOFMEMORY;
        };
        *ppmt = mt;
        let caps = &mut *(p_scc as *mut AUDIO_STREAM_CONFIG_CAPS);
        *caps = AUDIO_STREAM_CONFIG_CAPS {
            guid: FORMAT_WAVE_FORMAT_EX,
            MinimumChannels: 2,
            MaximumChannels: 2,
            ChannelsGranularity: 1,
            MinimumBitsPerSample: 16,
            MaximumBitsPerSample: 16,
            BitsPerSampleGranularity: 16,
            MinimumSampleFrequency: AUDIO_SAMPLE_RATE,
            MaximumSampleFrequency: AUDIO_SAMPLE_RATE,
            SampleFrequencyGranularity: AUDIO_SAMPLE_RATE,
        };
        return S_OK;
    }

    let Some(preset) = get_video_preset(index as usize) else {
        return S_FALSE;
    };
    let Ok(mt) = create_video_media_type(
        preset.width,
        preset.height,
        preset.fps,
        preset.pix.to_subtype(),
        0,
    ) else {
        return E_OUTOFMEMORY;
    };
    *ppmt = mt;
    let caps = &mut *(p_scc as *mut VIDEO_STREAM_CONFIG_CAPS);
    *caps = VIDEO_STREAM_CONFIG_CAPS {
        guid: FORMAT_VIDEO_INFO,
        VideoStandard: 0,
        InputSize: SIZE {
            cx: preset.width as i32,
            cy: preset.height as i32,
        },
        MinCroppingSize: SIZE {
            cx: preset.width as i32,
            cy: preset.height as i32,
        },
        MaxCroppingSize: SIZE {
            cx: preset.width as i32,
            cy: preset.height as i32,
        },
        CropGranularityX: 2,
        CropGranularityY: 2,
        CropAlignX: 1,
        CropAlignY: 1,
        MinOutputSize: SIZE { cx: 640, cy: 360 },
        MaxOutputSize: SIZE { cx: 3840, cy: 2160 },
        OutputGranularityX: 2,
        OutputGranularityY: 2,
        StretchTapsX: 0,
        StretchTapsY: 0,
        ShrinkTapsX: 0,
        ShrinkTapsY: 0,
        MinFrameInterval: 41_666,    // 240 FPS
        MaxFrameInterval: 1_000_000, // 10 FPS
        MinBitsPerSecond: 10_000_000,
        MaxBitsPerSecond: 1_000_000_000,
    };
    S_OK
}

static IAM_STREAM_CONFIG_VTBL: IAMStreamConfigVtbl = IAMStreamConfigVtbl {
    QueryInterface: sc_qi,
    AddRef: sc_add_ref,
    Release: sc_release,
    SetFormat: sc_set_format,
    GetFormat: sc_get_format,
    GetNumberOfCapabilities: sc_get_num_caps,
    GetStreamCaps: sc_get_stream_caps,
};

// IKsPropertySet
unsafe extern "system" fn ks_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    pin_qi(pin_from_ks(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn ks_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(pin_from_ks(this) as *mut c_void)
}
unsafe extern "system" fn ks_release(this: *mut c_void) -> u32 {
    pin_release(pin_from_ks(this) as *mut c_void)
}

unsafe extern "system" fn ks_set(
    _this: *mut c_void,
    _guid_prop_set: *const GUID,
    _prop_id: u32,
    _inst: *mut c_void,
    _inst_len: u32,
    _prop_data: *mut c_void,
    _prop_len: u32,
) -> i32 {
    PROPSET_E_ID_NOTSUPPORTED
}

unsafe extern "system" fn ks_get(
    _this: *mut c_void,
    guid_prop_set: *const GUID,
    prop_id: u32,
    _inst: *mut c_void,
    _inst_len: u32,
    prop_data: *mut c_void,
    prop_len: u32,
    bytes_returned: *mut u32,
) -> i32 {
    if guid_prop_set.is_null() {
        return E_POINTER;
    }
    if *guid_prop_set != AMPROPSETID_PIN || prop_id != 0 {
        return PROPSET_E_ID_NOTSUPPORTED;
    }
    if !bytes_returned.is_null() {
        *bytes_returned = size_of::<GUID>() as u32;
    }
    if prop_data.is_null() || (prop_len as usize) < size_of::<GUID>() {
        return E_UNEXPECTED_BUF();
    }
    *(prop_data as *mut GUID) = PIN_CATEGORY_CAPTURE;
    S_OK
}

#[inline]
const fn E_UNEXPECTED_BUF() -> i32 {
    -2147024882 // E_OUTOFMEMORY / buffer small fallback
}

unsafe extern "system" fn ks_query_supported(
    _this: *mut c_void,
    guid_prop_set: *const GUID,
    prop_id: u32,
    type_support: *mut u32,
) -> i32 {
    if guid_prop_set.is_null() || type_support.is_null() {
        return E_POINTER;
    }
    if *guid_prop_set == AMPROPSETID_PIN && prop_id == 0 {
        *type_support = 1; // KSPROPERTY_SUPPORT_GET
        S_OK
    } else {
        PROPSET_E_ID_NOTSUPPORTED
    }
}

static IKS_PROPERTY_SET_VTBL: IKsPropertySetVtbl = IKsPropertySetVtbl {
    QueryInterface: ks_qi,
    AddRef: ks_add_ref,
    Release: ks_release,
    Set: ks_set,
    Get: ks_get,
    QuerySupported: ks_query_supported,
};

// IQualityControl
unsafe extern "system" fn qc_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    pin_qi(pin_from_qc(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn qc_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(pin_from_qc(this) as *mut c_void)
}
unsafe extern "system" fn qc_release(this: *mut c_void) -> u32 {
    pin_release(pin_from_qc(this) as *mut c_void)
}
unsafe extern "system" fn qc_notify(_this: *mut c_void, _sender: *mut c_void, _late: i64) -> i32 {
    S_OK
}
unsafe extern "system" fn qc_set_sink(_this: *mut c_void, _piqc: *mut c_void) -> i32 {
    S_OK
}

static IQUALITY_CONTROL_VTBL: IQualityControlVtbl = IQualityControlVtbl {
    QueryInterface: qc_qi,
    AddRef: qc_add_ref,
    Release: qc_release,
    Notify: qc_notify,
    SetSink: qc_set_sink,
};

// IAMBufferNegotiation
unsafe extern "system" fn bn_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    pin_qi(pin_from_bn(this) as *mut c_void, riid, ppv)
}
unsafe extern "system" fn bn_add_ref(this: *mut c_void) -> u32 {
    pin_add_ref(pin_from_bn(this) as *mut c_void)
}
unsafe extern "system" fn bn_release(this: *mut c_void) -> u32 {
    pin_release(pin_from_bn(this) as *mut c_void)
}
unsafe extern "system" fn bn_suggest(
    this: *mut c_void,
    p_prop: *const ALLOCATOR_PROPERTIES,
) -> i32 {
    if p_prop.is_null() {
        return E_POINTER;
    }
    let pin = &*pin_from_bn(this);
    if let Ok(mut g) = pin.suggested_audio_props.lock() {
        *g = *p_prop;
    }
    S_OK
}
unsafe extern "system" fn bn_get(this: *mut c_void, p_prop: *mut ALLOCATOR_PROPERTIES) -> i32 {
    if p_prop.is_null() {
        return E_POINTER;
    }
    let pin = &*pin_from_bn(this);
    if let Ok(g) = pin.suggested_audio_props.lock() {
        *p_prop = *g;
    }
    S_OK
}

static IAM_BUFFER_NEGOTIATION_VTBL: IAMBufferNegotiationVtbl = IAMBufferNegotiationVtbl {
    QueryInterface: bn_qi,
    AddRef: bn_add_ref,
    Release: bn_release,
    SuggestAllocatorProperties: bn_suggest,
    GetAllocatorProperties: bn_get,
};

// =========================================================================
// IClassFactory
// =========================================================================

#[repr(C)]
struct ClassFactoryObj {
    vtbl: *const IClassFactoryVtbl,
    ref_count: AtomicU32,
    is_audio: bool,
}

unsafe extern "system" fn cf_qi(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let g = &*riid;
    if *g == IID_IUNKNOWN || *g == IID_ICLASS_FACTORY {
        *ppv = this;
        cf_add_ref(this);
        S_OK
    } else {
        *ppv = null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn cf_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut ClassFactoryObj))
        .ref_count
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn cf_release(this: *mut c_void) -> u32 {
    let obj = this as *mut ClassFactoryObj;
    let rem = (*obj).ref_count.fetch_sub(1, Ordering::AcqRel) - 1;
    if rem == 0 {
        drop(Box::from_raw(obj));
        lock_dec();
    }
    rem
}

unsafe extern "system" fn cf_create_instance(
    this: *mut c_void,
    p_unk_outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if !p_unk_outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let cf = &*(this as *const ClassFactoryObj);
    let filter = CaptureFilter::new_boxed(cf.is_audio);
    let hr = filter_qi(filter as *mut c_void, riid, ppv);
    CaptureFilter::release_inner(filter);
    hr
}

unsafe extern "system" fn cf_lock_server(_this: *mut c_void, f_lock: i32) -> i32 {
    if f_lock != 0 {
        lock_inc();
    } else {
        lock_dec();
    }
    S_OK
}

static CLASS_FACTORY_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    QueryInterface: cf_qi,
    AddRef: cf_add_ref,
    Release: cf_release,
    CreateInstance: cf_create_instance,
    LockServer: cf_lock_server,
};

pub unsafe fn com_get_class_object(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    *ppv = null_mut();
    let is_audio = if *rclsid == CLSID_LANSTREAM_VIDEO {
        false
    } else if *rclsid == CLSID_LANSTREAM_AUDIO {
        true
    } else {
        return CLASS_E_CLASSNOTAVAILABLE;
    };

    lock_inc();
    let cf = Box::into_raw(Box::new(ClassFactoryObj {
        vtbl: &CLASS_FACTORY_VTBL,
        ref_count: AtomicU32::new(1),
        is_audio,
    }));
    let hr = cf_qi(cf as *mut c_void, riid, ppv);
    cf_release(cf as *mut c_void);
    hr
}

// =========================================================================
// Registration / Unregistration (DllRegisterServer / DllUnregisterServer)
// =========================================================================

unsafe fn write_hklm_clsid(clsid_str: &str, friendly: &str, dll_path: &str) -> Result<(), i32> {
    let base_subkey = to_wide(&format!("SOFTWARE\\Classes\\CLSID\\{clsid_str}"));
    let mut h_clsid = 0isize;
    let rc = RegCreateKeyExW(
        HKEY_LOCAL_MACHINE,
        base_subkey.as_ptr(),
        0,
        null(),
        0,
        KEY_WRITE,
        null(),
        &mut h_clsid,
        null_mut(),
    );
    if rc != 0 {
        return Err(E_FAIL);
    }
    let val_name_w = to_wide(friendly);
    let _ = RegSetValueExW(
        h_clsid,
        null(),
        0,
        REG_SZ,
        val_name_w.as_ptr() as *const u8,
        (val_name_w.len() * 2) as u32,
    );

    let inproc_w = to_wide("InprocServer32");
    let mut h_inproc = 0isize;
    let rc2 = RegCreateKeyExW(
        h_clsid,
        inproc_w.as_ptr(),
        0,
        null(),
        0,
        KEY_WRITE,
        null(),
        &mut h_inproc,
        null_mut(),
    );
    if rc2 == 0 {
        let dll_w = to_wide(dll_path);
        let _ = RegSetValueExW(
            h_inproc,
            null(),
            0,
            REG_SZ,
            dll_w.as_ptr() as *const u8,
            (dll_w.len() * 2) as u32,
        );
        let tm_name = to_wide("ThreadingModel");
        let tm_val = to_wide("Both");
        let _ = RegSetValueExW(
            h_inproc,
            tm_name.as_ptr(),
            0,
            REG_SZ,
            tm_val.as_ptr() as *const u8,
            (tm_val.len() * 2) as u32,
        );
        RegCloseKey(h_inproc);
    }
    RegCloseKey(h_clsid);
    if rc2 != 0 {
        return Err(E_FAIL);
    }
    Ok(())
}

unsafe fn mapper_register_filter(mapper: *mut c_void, is_audio: bool) -> i32 {
    let vt = *(mapper as *const *const *const c_void);
    let reg_fn: extern "system" fn(
        *mut c_void,
        *const GUID,
        *const u16,
        *mut *mut c_void,
        *const GUID,
        *const u16,
        *const REGFILTER2,
    ) -> i32 = std::mem::transmute(*vt.add(5));

    if is_audio {
        let pin_types = REGPINTYPES {
            clsMajorType: &MEDIATYPE_AUDIO,
            clsMinorType: &MEDIASUBTYPE_PCM,
        };
        let pin_reg = REGFILTERPINS2 {
            dwFlags: REG_PINFLAG_B_OUTPUT,
            cInstances: 1,
            nMediaTypes: 1,
            lpMediaType: &pin_types,
            nMediums: 0,
            lpMedium: null(),
            clsPinCategory: &PIN_CATEGORY_CAPTURE,
        };
        let rf2 = REGFILTER2 {
            dwVersion: 2,
            dwMerit: MERIT_DO_NOT_USE,
            cPins2: 1,
            rgPins2: &pin_reg,
        };
        let name_w = to_wide(AUDIO_FRIENDLY_NAME);
        reg_fn(
            mapper,
            &CLSID_LANSTREAM_AUDIO,
            name_w.as_ptr(),
            null_mut(),
            &CLSID_AUDIO_INPUT_CATEGORY,
            null(),
            &rf2,
        )
    } else {
        let pin_types = [
            REGPINTYPES {
                clsMajorType: &MEDIATYPE_VIDEO,
                clsMinorType: &MEDIASUBTYPE_NV12,
            },
            REGPINTYPES {
                clsMajorType: &MEDIATYPE_VIDEO,
                clsMinorType: &MEDIASUBTYPE_YUY2,
            },
            REGPINTYPES {
                clsMajorType: &MEDIATYPE_VIDEO,
                clsMinorType: &MEDIASUBTYPE_RGB32,
            },
        ];
        let pin_reg = REGFILTERPINS2 {
            dwFlags: REG_PINFLAG_B_OUTPUT,
            cInstances: 1,
            nMediaTypes: pin_types.len() as u32,
            lpMediaType: pin_types.as_ptr(),
            nMediums: 0,
            lpMedium: null(),
            clsPinCategory: &PIN_CATEGORY_CAPTURE,
        };
        let rf2 = REGFILTER2 {
            dwVersion: 2,
            dwMerit: MERIT_DO_NOT_USE,
            cPins2: 1,
            rgPins2: &pin_reg,
        };
        let name_w = to_wide(VIDEO_FRIENDLY_NAME);
        reg_fn(
            mapper,
            &CLSID_LANSTREAM_VIDEO,
            name_w.as_ptr(),
            null_mut(),
            &CLSID_VIDEO_INPUT_CATEGORY,
            null(),
            &rf2,
        )
    }
}

unsafe fn mapper_unregister_filter(mapper: *mut c_void, category: &GUID, filter_clsid: &GUID) {
    let vt = *(mapper as *const *const *const c_void);
    let unreg_fn: extern "system" fn(*mut c_void, *const GUID, *const u16, *const GUID) -> i32 =
        std::mem::transmute(*vt.add(4));
    let _ = unreg_fn(mapper, category, null(), filter_clsid);
}

pub unsafe fn register_filters_in_registry() -> i32 {
    let hmod = DLL_HINSTANCE.load(Ordering::Acquire) as *mut c_void;
    let mut path_buf = [0u16; 1024];
    let len = GetModuleFileNameW(hmod, path_buf.as_mut_ptr(), path_buf.len() as u32);
    if len == 0 {
        return E_FAIL;
    }
    let dll_path = String::from_utf16_lossy(&path_buf[..len as usize]);

    if let Err(hr) = write_hklm_clsid(CLSID_LANSTREAM_VIDEO_STR, VIDEO_FRIENDLY_NAME, &dll_path) {
        return hr;
    }
    if let Err(hr) = write_hklm_clsid(CLSID_LANSTREAM_AUDIO_STR, AUDIO_FRIENDLY_NAME, &dll_path) {
        return hr;
    }

    let co = CoInitializeEx(null(), COINIT_MULTITHREADED);
    let need_uninit = co == S_OK || co == S_FALSE;
    if co < 0 && co != RPC_E_CHANGED_MODE {
        return co;
    }

    let mut mapper: *mut c_void = null_mut();
    let hr = CoCreateInstance(
        &CLSID_FILTER_MAPPER2,
        null(),
        CLSCTX_INPROC_SERVER,
        &IID_IFILTER_MAPPER2,
        &mut mapper,
    );
    let final_hr = if hr >= 0 && !mapper.is_null() {
        mapper_unregister_filter(mapper, &CLSID_VIDEO_INPUT_CATEGORY, &CLSID_LANSTREAM_VIDEO);
        mapper_unregister_filter(mapper, &CLSID_AUDIO_INPUT_CATEGORY, &CLSID_LANSTREAM_AUDIO);
        let h1 = mapper_register_filter(mapper, false);
        let h2 = mapper_register_filter(mapper, true);
        com_release(mapper);
        if h1 < 0 {
            h1
        } else if h2 < 0 {
            h2
        } else {
            S_OK
        }
    } else {
        hr
    };

    if need_uninit {
        CoUninitialize();
    }
    final_hr
}

pub unsafe fn unregister_filters_in_registry() -> i32 {
    let co = CoInitializeEx(null(), COINIT_MULTITHREADED);
    let need_uninit = co == S_OK || co == S_FALSE;

    let mut mapper: *mut c_void = null_mut();
    if CoCreateInstance(
        &CLSID_FILTER_MAPPER2,
        null(),
        CLSCTX_INPROC_SERVER,
        &IID_IFILTER_MAPPER2,
        &mut mapper,
    ) >= 0
        && !mapper.is_null()
    {
        mapper_unregister_filter(mapper, &CLSID_VIDEO_INPUT_CATEGORY, &CLSID_LANSTREAM_VIDEO);
        mapper_unregister_filter(mapper, &CLSID_AUDIO_INPUT_CATEGORY, &CLSID_LANSTREAM_AUDIO);
        com_release(mapper);
    }

    let vid_key = to_wide(&format!("SOFTWARE\\Classes\\CLSID\\{CLSID_LANSTREAM_VIDEO_STR}"));
    let aud_key = to_wide(&format!("SOFTWARE\\Classes\\CLSID\\{CLSID_LANSTREAM_AUDIO_STR}"));
    let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, vid_key.as_ptr());
    let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, aud_key.as_ptr());

    if need_uninit {
        CoUninitialize();
    }
    S_OK
}
