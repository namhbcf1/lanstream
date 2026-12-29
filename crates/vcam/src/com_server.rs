#![allow(non_snake_case, non_camel_case_types, dead_code)]

#[path="detail.rs"]
mod detail;
use crate::convert::{
    build_standby_nv12_640x360, write_nv12_into_output, PixelFormat, VideoOutFormat,
};
use crate::dshow::*;
use lanstream_shm::{
    append_diag_event, append_diag_event_for_slot, profile_scoped_name, AudioSmoothState,
    FrameReadyEvent, ShmAudioReader, ShmVideoReader, AUDIO_SAMPLE_RATE, AUDIO_SHM_NAME,
    VIDEO_FRAME_EVENT_NAME, VIDEO_SHM_NAME,
};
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
const THREAD_PRIORITY_HIGHEST: i32 = 2;
const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
const TIMER_WAIT_ACCESS: u32 = 0x0010_0002; // SYNCHRONIZE | TIMER_MODIFY_STATE

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleFileNameW(hModule: *mut c_void, lpFilename: *mut u16, nSize: u32) -> u32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn Sleep(dwMilliseconds: u32);
    fn GetCurrentThread() -> *mut c_void;
    fn SetThreadPriority(hThread: *mut c_void, nPriority: i32) -> i32;
    fn CreateWaitableTimerExW(
        lpTimerAttributes: *const c_void,
        lpTimerName: *const u16,
        dwFlags: u32,
        dwDesiredAccess: u32,
    ) -> *mut c_void;
    fn SetWaitableTimer(
        hTimer: *mut c_void,
        lpDueTime: *const i64,
        lPeriod: i32,
        pfnCompletionRoutine: *const c_void,
        lpArgToCompletionRoutine: *const c_void,
        fResume: i32,
    ) -> i32;
    fn WaitForSingleObject(hHandle: *mut c_void, dwMilliseconds: u32) -> u32;
    fn CloseHandle(hObject: *mut c_void) -> i32;
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

struct TimePeriodGuard(u32);

impl TimePeriodGuard {
    fn new(ms: u32) -> Self {
        unsafe {
            timeBeginPeriod(ms);
        }
        Self(ms)
    }
}

impl Drop for TimePeriodGuard {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(self.0);
        }
    }
}

struct HighResTimer(*mut c_void);

impl HighResTimer {
    fn new() -> Option<Self> {
        let handle = unsafe {
            CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_WAIT_ACCESS,
            )
        };
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn wait_100ns(&self, wait_100ns: i64) -> bool {
        if wait_100ns <= 0 {
            return true;
        }
        let due = -wait_100ns;
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, null(), null(), 0) == 0 {
                return false;
            }
            let max_ms = ((wait_100ns / 10_000) + 5).clamp(1, 50) as u32;
            WaitForSingleObject(self.0, max_ms) == 0
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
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

/// Kernel object name of this profile slot's video ring. Slot 1 keeps the
/// legacy unsuffixed name; slots 2/3 map to `_p2` / `_p3`.
fn video_shm_name(slot: u8) -> String {
    profile_scoped_name(VIDEO_SHM_NAME, slot)
}

/// Kernel event signalled by the video writer of this profile slot.
fn video_frame_event_name(slot: u8) -> String {
    profile_scoped_name(VIDEO_FRAME_EVENT_NAME, slot)
}

/// Kernel object name of this profile slot's audio ring.
fn audio_shm_name(slot: u8) -> String {
    profile_scoped_name(AUDIO_SHM_NAME, slot)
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

const VIDEO_CAP_COUNT: usize = 2;

fn get_video_preset(index: usize) -> Option<VideoPreset> {
    const RES_FPS: [(u32, u32, u32); 2] = [
        (1600, 900, 60),
        (1920, 1080, 60),
    ];
    RES_FPS.get(index).map(|&(w, h, fps)| VideoPreset {
        width: w,
        height: h,
        fps,
        pix: PixelFormat::Nv12,
    })
}

fn pixel_format_tag(_pix: PixelFormat) -> &'static str {
    "NV12"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioOutFormat {
    sample_rate: u32,
    channels: u16,
}

impl AudioOutFormat {
    fn default_fmt() -> Self {
        Self {
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: 2,
        }
    }

    fn byte_align(&self) -> usize {
        (self.channels as usize) * 2
    }
}

// Prefer 48 kHz stereo to match Sunshine/Moonlight SHM 1:1 (zero resampling overhead), keeping 44.1 kHz fallbacks.
const AUDIO_CAP_PRESETS: [(u32, u16); 4] = [(48_000, 2), (44_100, 2), (48_000, 1), (44_100, 1)];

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

    let fps = if interval == 0 || (160_000..=170_000).contains(&interval) {
        60
    } else {
        return Err(VFW_E_INVALIDMEDIATYPE);
    };

    Ok(VideoOutFormat {
        width: w as u32,
        height: abs_h as u32,
        fps,
        pix,
    })
}

fn validate_audio_media_type(pmt: &AM_MEDIA_TYPE) -> Result<AudioOutFormat, i32> {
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
        || wfx.wBitsPerSample != 16
        || (wfx.nChannels != 1 && wfx.nChannels != 2)
        || (wfx.nSamplesPerSec != 44_100 && wfx.nSamplesPerSec != AUDIO_SAMPLE_RATE)
    {
        return Err(VFW_E_INVALIDMEDIATYPE);
    }
    Ok(AudioOutFormat {
        sample_rate: wfx.nSamplesPerSec,
        channels: wfx.nChannels,
    })
}

struct StreamConn {
    connected_to: *mut c_void,
    mem_input: *mut c_void,
    allocator: *mut c_void,
    mt: AM_MEDIA_TYPE,
    video_fmt: VideoOutFormat,
    audio_fmt: AudioOutFormat,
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
    /// 1-based profile slot (P1 = 1); selects the SHM namespace in the worker.
    slot: u8,
    current_video_fmt: Mutex<VideoOutFormat>,
    current_audio_fmt: Mutex<AudioOutFormat>,
    custom_video_fmt_set: AtomicBool,
    suggested_audio_props: Mutex<ALLOCATOR_PROPERTIES>,
    conn: Mutex<Option<StreamConn>>,
    worker: Mutex<Option<WorkerHandle>>,
}

fn default_proc_amp_vals() -> [(i32, i32); 14] {
    let mut vals = [(128i32, 2i32); 14];
    vals[6] = (1, 2); // ColorEnable = On
    vals[10] = (2, 2); // PowerLineFrequency = 60Hz
    vals
}

#[repr(C)]
pub struct CaptureFilter {
    pub base_filter_vtbl: *const IBaseFilterVtbl,
    pub misc_flags_vtbl: *const IAMFilterMiscFlagsVtbl,
    pub vid_proc_vtbl: *const IAMVideoProcAmpVtbl,
    pub ref_count: AtomicU32,
    is_audio: bool,
    /// 1-based profile slot (P1 = 1); copied to every pin/worker thread.
    slot: u8,
    clsid: GUID,
    state: AtomicI32,
    t_start: AtomicI64,
    stream_start_qpc: AtomicI64,
    clock: Mutex<*mut c_void>,
    graph: Mutex<*mut c_void>,
    filter_name: Mutex<String>,
    proc_amp_vals: Mutex<[(i32, i32); 14]>,
    pin_count: usize,
    pins: [*mut CapturePin; 2],
}

unsafe impl Send for CaptureFilter {}
unsafe impl Sync for CaptureFilter {}
unsafe impl Send for CapturePin {}
unsafe impl Sync for CapturePin {}

fn make_pin(filter: *mut CaptureFilter, slot: u8, is_audio: bool) -> *mut CapturePin {
    Box::into_raw(Box::new(CapturePin {
        ipin_vtbl: &IPIN_VTBL,
        stream_cfg_vtbl: &IAM_STREAM_CONFIG_VTBL,
        ks_prop_vtbl: &IKS_PROPERTY_SET_VTBL,
        qc_vtbl: &IQUALITY_CONTROL_VTBL,
        buf_neg_vtbl: &IAM_BUFFER_NEGOTIATION_VTBL,
        filter,
        is_audio,
        slot,
        current_video_fmt: Mutex::new(VideoOutFormat::default_900p60()),
        current_audio_fmt: Mutex::new(AudioOutFormat::default_fmt()),
        custom_video_fmt_set: AtomicBool::new(false),
        suggested_audio_props: Mutex::new(ALLOCATOR_PROPERTIES {
            cBuffers: 12,
            cbBuffer: 1920,
            cbAlign: 1,
            cbPrefix: 0,
        }),
        conn: Mutex::new(None),
        worker: Mutex::new(None),
    }))
}

impl CaptureFilter {
    /// Creates a COM capture filter. `is_audio == false` builds the composite HDMI-style
    /// Capture Card filter exposing both Video (`Pin 0`) and Audio (`Pin 1`) capture pins.
    ///
    /// `slot` is the 1-based LANStream profile slot (P1 = 1, P2 = 2, P3 = 3). It selects
    /// the per-slot CLSID / friendly name and is carried down to the push threads, which
    /// open the SHM objects for that slot explicitly by name.
    pub fn new_boxed(slot: u8, is_audio: bool) -> *mut Self {
        lock_inc();
        let info = slot_info(slot);
        let slot = info.slot;
        let clsid = if is_audio { info.audio_clsid } else { info.video_clsid };
        let filter_name = if is_audio {
            info.audio_friendly_name
        } else {
            info.video_friendly_name
        };
        let pin_count = if is_audio { 1 } else { 2 };
        let filter = Box::into_raw(Box::new(Self {
            base_filter_vtbl: &BASE_FILTER_VTBL,
            misc_flags_vtbl: &MISC_FLAGS_VTBL,
            vid_proc_vtbl: &IAM_VIDEO_PROC_AMP_VTBL,
            ref_count: AtomicU32::new(1),
            is_audio,
            slot,
            clsid,
            state: AtomicI32::new(FILTER_STATE_STOPPED),
            t_start: AtomicI64::new(0),
            stream_start_qpc: AtomicI64::new(0),
            clock: Mutex::new(null_mut()),
            graph: Mutex::new(null_mut()),
            filter_name: Mutex::new(filter_name.to_owned()),
            proc_amp_vals: Mutex::new(default_proc_amp_vals()),
            pin_count,
            pins: [null_mut(), null_mut()],
        }));

        unsafe {
            if is_audio {
                (*filter).pins[0] = make_pin(filter, slot, true);
            } else {
                (*filter).pins[0] = make_pin(filter, slot, false);
                (*filter).pins[1] = make_pin(filter, slot, true);
            }
        }
        filter
    }

    #[inline]
    fn pins_slice(&self) -> &[*mut CapturePin] {
        &self.pins[..self.pin_count]
    }

    fn ensure_stream_start_qpc(&self) -> i64 {
        let cur = self.stream_start_qpc.load(Ordering::Acquire);
        if cur != 0 {
            return cur;
        }
        let now = qpc_now().max(1);
        match self
            .stream_start_qpc
            .compare_exchange(0, now, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => now,
            Err(existing) => existing,
        }
    }

    unsafe fn add_ref_inner(&self) -> u32 {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe fn release_inner(this: *mut Self) -> u32 {
        let prev = (*this).ref_count.fetch_sub(1, Ordering::AcqRel);
        let rem = prev - 1;
        if rem == 0 {
            for i in 0..(*this).pin_count {
                let pin = (*this).pins[i];
                if !pin.is_null() {
                    (*pin).stop_worker();
                    (*pin).disconnect_inner(true);
                    drop(Box::from_raw(pin));
                    (*this).pins[i] = null_mut();
                }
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
            // Telemetry must come from THIS slot's ring, never the legacy default
            // (the DLL can host P1/P2/P3 filters inside the same process).
            let tel = ShmVideoReader::open_named(&video_shm_name(self.slot))
                .map(|r| r.peek_telemetry())
                .unwrap_or_default();
            if tel.active
                && tel.width >= 16
                && tel.width <= 3840
                && tel.height >= 16
                && tel.height <= 2160
            {
                let mut fmt = self.current_video_fmt.lock().map(|g| *g).unwrap_or_else(|_| VideoOutFormat::default_900p60());
                fmt.width = tel.width & !1;
                fmt.height = tel.height & !1;
                fmt.fps = 60;
                return fmt;
            }
        }
        self.current_video_fmt
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|_| VideoOutFormat::default_900p60())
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

    unsafe fn start_worker(&self, start_qpc: i64) -> i32 {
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
        let slot = self.slot;
        let vfmt = conn.video_fmt;
        let afmt = conn.audio_fmt;
        let chunk_frames = conn.audio_chunk_frames;
        let stop_flag = std::sync::Arc::new(AtomicBool::new(false));
        let th_stop = std::sync::Arc::clone(&stop_flag);
        let alloc_addr = alloc as usize;
        let mem_in_addr = mem_in as usize;

        let join = thread::spawn(move || {
            let alloc_ptr = alloc_addr as *mut c_void;
            let mem_in_ptr = mem_in_addr as *mut c_void;
            if is_audio {
                run_audio_push_loop(
                    th_stop,
                    alloc_ptr,
                    mem_in_ptr,
                    afmt,
                    chunk_frames,
                    start_qpc,
                    slot,
                );
            } else {
                run_video_push_loop(th_stop, alloc_ptr, mem_in_ptr, vfmt, start_qpc, slot);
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

fn audio_chunk_due_qpc(
    anchor_qpc: &mut i64,
    now_qpc: i64,
    chunk_idx: i64,
    chunk_frames: i128,
    freq: i64,
    sample_rate: i128,
    prime_ahead_chunks: i64,
) -> i64 {
    let paced_idx = (chunk_idx - prime_ahead_chunks).max(0);
    let rel_qpc = (((paced_idx as i128) * chunk_frames * (freq as i128)) / sample_rate) as i64;
    let due_qpc = anchor_qpc.saturating_add(rel_qpc);
    let chunk_dur_qpc = ((chunk_frames * (freq as i128)) / sample_rate).max(1) as i64;
    // If the host stalled for > 3 chunks (~64ms), re-anchor pacing instead of bursting late packets.
    if now_qpc.saturating_sub(due_qpc) > chunk_dur_qpc.saturating_mul(3) {
        *anchor_qpc = now_qpc.saturating_sub(rel_qpc);
        return now_qpc;
    }
    due_qpc
}

fn pace_until_qpc(target_qpc: i64, freq: i64, stop_flag: &AtomicBool) -> bool {
    pace_until_qpc_with_timer(target_qpc, freq, stop_flag, None)
}

fn pace_until_qpc_with_timer(
    target_qpc: i64,
    freq: i64,
    stop_flag: &AtomicBool,
    timer: Option<&HighResTimer>,
) -> bool {
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let now = qpc_now();
        let rem = target_qpc - now;
        if rem <= 0 {
            return true;
        }
        if let Some(t) = timer {
            let rem_100ns = ((rem as i128) * 10_000_000i128) / (freq as i128);
            if rem_100ns >= 15_000 {
                let wait_100ns = (rem_100ns - 5_000).min(150_000) as i64;
                if t.wait_100ns(wait_100ns) {
                    continue;
                }
            }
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

fn resample_48k_stereo_chunk(
    in_buf_with_hist: &[i16],
    in_frames_new: usize,
    out_buf: &mut [i16],
    out_frames: usize,
    afmt: AudioOutFormat,
    in_rate: u64,
    phase_num: &mut u64,
    prev_frame: &mut [i16; 2],
) {
    let out_rate = afmt.sample_rate as u64;
    let out_ch = afmt.channels as usize;

    if out_rate == in_rate && in_rate == AUDIO_SAMPLE_RATE as u64 && out_ch == 2 {
        let copy_samples = (out_frames * 2).min(in_buf_with_hist.len().saturating_sub(2));
        out_buf[..copy_samples].copy_from_slice(&in_buf_with_hist[2..2 + copy_samples]);
        if in_frames_new > 0 {
            let last_off = in_frames_new * 2;
            *prev_frame = [in_buf_with_hist[last_off], in_buf_with_hist[last_off + 1]];
        }
        return;
    }

    let max_idx = in_frames_new;
    for k in 0..out_frames {
        let pos = *phase_num + (k as u64) * in_rate;
        let idx = ((pos / out_rate) as usize).min(max_idx);
        let idx_next = (idx + 1).min(max_idx);
        let frac = (pos % out_rate) as i64;
        let inv = (out_rate as i64) - frac;

        let l0 = in_buf_with_hist[idx * 2] as i64;
        let r0 = in_buf_with_hist[idx * 2 + 1] as i64;
        let l1 = in_buf_with_hist[idx_next * 2] as i64;
        let r1 = in_buf_with_hist[idx_next * 2 + 1] as i64;

        let l = ((l0 * inv + l1 * frac) / (out_rate as i64)) as i16;
        let r = ((r0 * inv + r1 * frac) / (out_rate as i64)) as i16;
        if out_ch == 1 {
            out_buf[k] = (((l as i32) + (r as i32)) >> 1) as i16;
        } else {
            out_buf[k * 2] = l;
            out_buf[k * 2 + 1] = r;
        }
    }

    let end_pos = *phase_num + (out_frames as u64) * in_rate;
    *phase_num = end_pos % out_rate;
    let last_off = in_frames_new * 2;
    if last_off + 1 < in_buf_with_hist.len() {
        *prev_frame = [in_buf_with_hist[last_off], in_buf_with_hist[last_off + 1]];
    }
}

fn adaptive_audio_in_rate(avail_after: usize) -> u64 {
    if avail_after < 480 {
        47_904
    } else if avail_after < 720 {
        47_952
    } else if avail_after <= 1_320 {
        AUDIO_SAMPLE_RATE as u64
    } else if avail_after <= 1_920 {
        48_048
    } else {
        48_096
    }
}

unsafe fn run_video_push_loop(
    stop_flag: std::sync::Arc<AtomicBool>,
    alloc: *mut c_void,
    mem_in: *mut c_void,
    fmt: VideoOutFormat,
    start_qpc: i64,
    slot: u8,
) {
    let _timer_guard = TimePeriodGuard::new(1);
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    // Open this profile slot's objects explicitly by name. Do NOT use the
    // process-global default (env / set_profile_slot): one host process can
    // instantiate filters for several slots at once.
    let shm = ShmVideoReader::open_named(&video_shm_name(slot)).ok();
    let frame_ev = FrameReadyEvent::open_or_create_named(&video_frame_event_name(slot)).ok();
    let standby_nv12 = build_standby_nv12_640x360();
    let mut last_live_nv12 = Vec::new();
    let mut last_w: u32 = 0;
    let mut last_h: u32 = 0;
    let mut last_live_qpc: i64 = 0;
    let mut freeze_cached_seq: u64 = 0;
    let frame_bytes = fmt.byte_len();
    let interval_100ns = fmt.interval_100ns();
    let freq = qpc_freq().max(1);
    let interval_qpc = (((interval_100ns as i128) * (freq as i128)) / 10_000_000i128).max(1) as i64;
    let min_gap_qpc = (interval_qpc * 65) / 100;
    let live_wait_qpc = (interval_qpc * 115) / 100;
    let mut frame_idx: i64 = 0;
    let mut last_seq: u64 = 0;
    let mut smooth = FrameReserve::default();
    let mut effect_rest=0u32;
    let video_timer = HighResTimer::new();
    let mut next_due = start_qpc;
    let mut last_push_qpc: i64 = 0;
    let mut last_rt_start: i64 = -interval_100ns;
    let mut logged_first = false;
    let mut logged_first_live = false;
    let mut logged_push_err = false;

    while !stop_flag.load(Ordering::Acquire) {
        if frame_idx > 0 {
            if smooth.lag > 0 {
                if !pace_until_qpc_with_timer(next_due, freq, &stop_flag, video_timer.as_ref()) { break; }
            } else if let Some(ref ev) = frame_ev {

                let wait_start = qpc_now();
                let was_active = shm
                    .as_ref()
                    .map(|r| r.peek_telemetry().active)
                    .unwrap_or(false);
                let budget_qpc = if was_active { live_wait_qpc } else { interval_qpc };
                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(ref r) = shm {
                        let tel = r.peek_telemetry();
                        if tel.active && tel.seq != last_seq {
                            break;
                        }
                    }
                    let elapsed = qpc_now().saturating_sub(wait_start);
                    if elapsed >= budget_qpc {
                        break;
                    }
                    let rem_ms = (((budget_qpc - elapsed) * 1000) / freq).clamp(1, 10) as u32;
                    if ev.wait_ms(rem_ms) {
                        if let Some(ref r) = shm {
                            let tel = r.peek_telemetry();
                            if tel.active && tel.seq != last_seq {
                                break;
                            }
                        }
                    }
                }
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
            } else {
                let due_qpc = start_qpc
                    + (((frame_idx as i128) * (interval_100ns as i128) * (freq as i128))
                        / 10_000_000i128) as i64;
                if !pace_until_qpc_with_timer(due_qpc, freq, &stop_flag, video_timer.as_ref()) {
                    break;
                }
            }

            if last_push_qpc > 0 {
                let earliest = last_push_qpc + min_gap_qpc;
                if qpc_now() < earliest && !pace_until_qpc_with_timer(earliest, freq, &stop_flag, video_timer.as_ref()) {
                    break;
                }
            }
        }

        // A missed event is not a new picture. Wait without holding the allocator
        // or a shared-memory slice. Retain the existing freeze/standby policy on outage.
        if last_seq != 0 {
            if let Some(ref reader) = shm {
                let mut starved = false;
                loop {
                    if stop_flag.load(Ordering::Acquire) {return;}
                    let tel=reader.peek_telemetry();
                    if !tel.active || tel.seq != last_seq {break;}
                    if qpc_now().saturating_sub(last_live_qpc) >= freq/4 {break;}
                    if !starved {
                        smooth.note_late();
                        starved=true;
                    }
                    if let Some(ref event)=frame_ev {event.wait_ms(2);} else {Sleep(1);}
                }
            }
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
            let now_q = qpc_now();
            last_push_qpc = now_q;
            next_due = if smooth.lag == 0 || now_q.saturating_sub(next_due) > interval_qpc * 3 {
                now_q + interval_qpc
            } else { next_due + interval_qpc };
            let live_write = shm.as_ref().and_then(|r| {
                let tel = r.peek_telemetry();
                smooth.select(tel.active, tel.seq, last_seq);
                let prev=if (tel.width,tel.height)==(last_w,last_h) {last_seq} else {0};
                let frame=r.with_next_nv12(prev, |nv12_slice, sw, sh| {
                    let len=write_nv12_into_output(nv12_slice, sw, sh, &fmt, dst);
                    if effect_rest>0 {effect_rest-=1;}
                    else if (sw,sh,fmt.width,fmt.height)==(1920,1080,1920,1080) && len>0 {
                        let begin=qpc_now();
                        detail::enhance(nv12_slice,dst,tel.motion);
                        // Keep at least 14 ms for capture/encode if memory bandwidth is limited.
                        if qpc_now()-begin>freq/400 {effect_rest=180;}
                    }
                    len
                });
                if let Some((_,_,seq,_))=frame {
                    let reserve=tel.seq.saturating_sub(seq).min(3);
                    smooth.lag=smooth.lag.max(reserve);
                    // Catch up within the minimum inter-frame gap after a scheduling stall.
                    // Once close to the writer, return to the normal frame period.
                    if reserve >= 2 {
                        let correction=interval_qpc * (reserve as i64 - 1) / 12;
                        next_due=(next_due-correction).max(now_q+min_gap_qpc);
                    }
                    r.set_reserve(reserve);
                } else {
                    r.set_reserve(0);
                }
                frame
            });
            let is_live = live_write.is_some();
            let actual_len = if let Some((sw, sh, seq, written)) = live_write {
                last_w = sw;
                last_h = sh;
                last_seq = seq;
                last_live_qpc = now_q;
                freeze_cached_seq = 0;
                written
            } else if last_w >= 2
                && last_h >= 2
                && last_seq > 0
                && now_q.saturating_sub(last_live_qpc) <= freq * 8
            {
                if freeze_cached_seq != last_seq {
                    if let Some(ref r) = shm {
                        if r.read_slot_by_seq(last_seq, last_w, last_h, &mut last_live_nv12) {
                            freeze_cached_seq = last_seq;
                        }
                    }
                }
                if freeze_cached_seq == last_seq && !last_live_nv12.is_empty() {
                    write_nv12_into_output(
                        &last_live_nv12,
                        last_w,
                        last_h,
                        &fmt,
                        dst,
                    )
                } else {
                    write_nv12_into_output(&standby_nv12, 640, 360, &fmt, dst)
                }
            } else {
                write_nv12_into_output(&standby_nv12, 640, 360, &fmt, dst)
            };
            if actual_len > 0 {
                sample_set_actual_data_length(sample, actual_len as i32);
                sample_set_sync_point(sample, 1);
                let elapsed_100ns = (((now_q.saturating_sub(start_qpc)).max(0) as i128
                    * 10_000_000i128)
                    / (freq as i128)) as i64;
                let rt_start = if frame_idx == 0 {
                    0
                } else {
                    elapsed_100ns.max(last_rt_start + (interval_100ns / 2).max(1))
                };
                let rt_end = rt_start + interval_100ns;
                last_rt_start = rt_start;
                sample_set_time(sample, &rt_start, &rt_end);
                let rx_hr = mem_input_receive(mem_in, sample);
                if !logged_first {
                    logged_first = true;
                    let tag = pixel_format_tag(fmt.pix);
                    append_diag_event_for_slot(
                        "lanstream_vcam64",
                        "INFO",
                        "VCamFirstFrame",
                        &format!(
                            "Video first frame delivered ({}x{}@{} {tag} live={is_live} bytes={actual_len})",
                            fmt.width, fmt.height, fmt.fps
                        ),
                        &format!(
                            "{{\"audio\":false,\"width\":{},\"height\":{},\"fps\":{},\"pix\":\"{tag}\",\"live\":{is_live},\"bytes\":{actual_len}}}",
                            fmt.width, fmt.height, fmt.fps
                        ),
                        slot,
                        );
                    }
                    if is_live && !logged_first_live {
                        logged_first_live = true;
                        append_diag_event_for_slot(
                            "lanstream_vcam64",
                            "INFO",
                            "VCamFirstLiveFrame",
                            &format!(
                                "Slot {slot} live SHM frame delivered ({}x{} seq={} bytes={actual_len})",
                                last_w, last_h, last_seq
                            ),
                            &format!(
                                "{{\"audio\":false,\"slot\":{slot},\"width\":{},\"height\":{},\"seq\":{},\"bytes\":{actual_len}}}",
                                last_w, last_h, last_seq
                            ),
                            slot,
                        );
                    }
                    if rx_hr < 0 && !logged_push_err {
                    logged_push_err = true;
                    append_diag_event_for_slot(
                        "lanstream_vcam64",
                        "ERROR",
                        "VCamPushError",
                        &format!("Video Receive returned hr=0x{:08X}", rx_hr as u32),
                        &format!("{{\"audio\":false,\"hr\":\"0x{:08X}\"}}", rx_hr as u32),
                        slot,
                    );
                }
            }
        }

        com_release(sample);
        frame_idx += 1;
    }
}

unsafe fn run_audio_push_loop(
    stop_flag: std::sync::Arc<AtomicBool>,
    alloc: *mut c_void,
    mem_in: *mut c_void,
    afmt: AudioOutFormat,
    chunk_frames: usize,
    _start_qpc: i64,
    slot: u8,
) {
    let _timer_guard = TimePeriodGuard::new(1);
    let hr_timer = HighResTimer::new();
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    // Same per-filter routing as the video loop: never the process-global default.
    let shm = ShmAudioReader::open_named(&audio_shm_name(slot)).ok();
    let mut audio_st = AudioSmoothState::default();
    let mut effective_in_rate = AUDIO_SAMPLE_RATE as u64;
    let mut phase_num = 0u64;
    let mut prev_frame = [0i16; 2];
    let mut in_buf_with_hist = Vec::<i16>::new();
    let mut out_pcm_i16 = vec![0i16; chunk_frames * (afmt.channels as usize)];
    let byte_len = chunk_frames * afmt.byte_align();
    let freq = qpc_freq();
    let sr = afmt.sample_rate as i128;
    // Anchor on push-thread start and prime 1 chunk ahead so downstream 10ms mixers (e.g. TikTok)
    // always have live audio queued ahead of the deadline instead of trailing by ~31ms.
    let mut anchor_qpc = qpc_now();
    const PRIME_AHEAD_CHUNKS: i64 = 1;
    let mut chunk_idx: i64 = 0;
    let mut logged_first = false;
    let mut logged_push_err = false;

    while !stop_flag.load(Ordering::Acquire) {
        let total_frames_start = (chunk_idx as i128) * (chunk_frames as i128);
        let total_frames_end = total_frames_start + (chunk_frames as i128);
        let now_before = qpc_now();
        let due_qpc = audio_chunk_due_qpc(
            &mut anchor_qpc,
            now_before,
            chunk_idx,
            chunk_frames as i128,
            freq,
            sr,
            PRIME_AHEAD_CHUNKS,
        );
        if !pace_until_qpc_with_timer(due_qpc, freq, &stop_flag, hr_timer.as_ref()) {
            break;
        }

        let mut sample: *mut c_void = null_mut();
        let hr = allocator_get_buffer(alloc, &mut sample);
        if hr < 0 || sample.is_null() {
            break;
        }

        let in_frames_new = ((phase_num + (chunk_frames as u64) * effective_in_rate)
            / (afmt.sample_rate as u64)) as usize;
        let needed_hist_len = (in_frames_new + 1) * 2;
        if in_buf_with_hist.len() < needed_hist_len {
            in_buf_with_hist.resize(needed_hist_len, 0);
        }
        in_buf_with_hist[0] = prev_frame[0];
        in_buf_with_hist[1] = prev_frame[1];
        let pin_muted = shm.as_ref().is_some_and(|r| r.is_vcam_pin_muted());
        let (is_live, avail_after) = if pin_muted {
            // Audio is routed exclusively to the dedicated virtual microphone (`Micro Máy 1`),
            // so keep Pin 1 connected at exact clock cadence while outputting pure 0 dB silence.
            if audio_st.primed || audio_st.cursor != 0 {
                audio_st = AudioSmoothState::default();
            }
            prev_frame = [0, 0];
            in_buf_with_hist[0] = 0;
            in_buf_with_hist[1] = 0;
            in_buf_with_hist[2..2 + in_frames_new * 2].fill(0);
            (false, 0)
        } else if let Some(ref r) = shm {
            r.read_s16_stereo_smooth(&mut audio_st, &mut in_buf_with_hist[2..2 + in_frames_new * 2])
        } else {
            in_buf_with_hist[2..2 + in_frames_new * 2].fill(0);
            (false, 0)
        };
        resample_48k_stereo_chunk(
            &in_buf_with_hist[..needed_hist_len],
            in_frames_new,
            &mut out_pcm_i16,
            chunk_frames,
            afmt,
            effective_in_rate,
            &mut phase_num,
            &mut prev_frame,
        );
        effective_in_rate = if is_live && audio_st.primed {
            adaptive_audio_in_rate(avail_after)
        } else {
            AUDIO_SAMPLE_RATE as u64
        };

        let mut ptr: *mut u8 = null_mut();
        let cap = sample_get_size(sample).max(0) as usize;
        if sample_get_pointer(sample, &mut ptr) >= 0 && !ptr.is_null() && cap >= byte_len {
            copy_nonoverlapping(out_pcm_i16.as_ptr() as *const u8, ptr, byte_len);
            sample_set_actual_data_length(sample, byte_len as i32);
            sample_set_sync_point(sample, 1);
            let rt_start = ((total_frames_start * 10_000_000i128) / sr) as i64;
            let rt_end = ((total_frames_end * 10_000_000i128) / sr) as i64;
            sample_set_time(sample, &rt_start, &rt_end);
            let rx_hr = mem_input_receive(mem_in, sample);
            if !logged_first {
                logged_first = true;
                append_diag_event_for_slot(
                    "lanstream_vcam64",
                    "INFO",
                    "VCamFirstFrame",
                    &format!(
                        "Audio first chunk delivered ({} Hz {} ch live={is_live} bytes={byte_len})",
                        afmt.sample_rate, afmt.channels
                    ),
                    &format!(
                        "{{\"audio\":true,\"sample_rate\":{},\"channels\":{},\"live\":{is_live},\"bytes\":{byte_len}}}",
                        afmt.sample_rate, afmt.channels
                    ),
                    slot,
                );
            }
            if rx_hr < 0 && !logged_push_err {
                logged_push_err = true;
                append_diag_event_for_slot(
                    "lanstream_vcam64",
                    "ERROR",
                    "VCamPushError",
                    &format!("Audio Receive returned hr=0x{:08X}", rx_hr as u32),
                    &format!("{{\"audio\":true,\"hr\":\"0x{:08X}\"}}", rx_hr as u32),
                    slot,
                );
            }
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
    filter: *mut CaptureFilter,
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
        CaptureFilter::release_inner((*obj).filter);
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
    if c_pins > 1 && pc_fetched.is_null() {
        return E_INVALIDARG;
    }
    let obj = &*(this as *const EnumPinsObj);
    let filter = &*obj.filter;
    let total = filter.pin_count;
    let mut fetched = 0u32;

    for i in 0..(c_pins as usize) {
        let cur = obj.pos.load(Ordering::Acquire) as usize;
        if cur >= total {
            break;
        }
        let pin = filter.pins[cur];
        if pin.is_null() {
            break;
        }
        *pp_pins.add(i) = &mut (*pin).ipin_vtbl as *mut _ as *mut c_void;
        filter.add_ref_inner();
        obj.pos.store((cur + 1) as u32, Ordering::Release);
        fetched += 1;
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
    let count = (*obj.filter).pin_count as u32;
    let pos = obj.pos.load(Ordering::Acquire);
    let next = pos.saturating_add(c_pins);
    if next <= count {
        obj.pos.store(next, Ordering::Release);
        S_OK
    } else {
        obj.pos.store(count, Ordering::Release);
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
    (*obj.filter).add_ref_inner();
    lock_inc();
    let cloned = Box::into_raw(Box::new(EnumPinsObj {
        vtbl: &IENUM_PINS_VTBL,
        ref_count: AtomicU32::new(1),
        filter: obj.filter,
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
    let total = if pin.is_audio {
        AUDIO_CAP_PRESETS.len()
    } else {
        VIDEO_CAP_COUNT + 1
    };
    let mut fetched = 0u32;

    for i in 0..c_mt as usize {
        let cur = obj.pos.load(Ordering::Acquire) as usize;
        if cur >= total {
            break;
        }
        let mt_res = if pin.is_audio {
            let (rate, ch) = AUDIO_CAP_PRESETS[cur];
            create_audio_media_type(rate, ch)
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
    let total = if (*obj.pin).is_audio {
        AUDIO_CAP_PRESETS.len() as u32
    } else {
        (VIDEO_CAP_COUNT + 1) as u32
    };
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
    } else if *g == IID_IAM_VIDEO_PROC_AMP && !(*f).is_audio {
        *ppv = &mut (*f).vid_proc_vtbl as *mut _ as *mut c_void;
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
    for &p in f.pins_slice() {
        if !p.is_null() {
            (*p).stop_worker();
        }
    }
    f.stream_start_qpc.store(0, Ordering::Release);
    append_diag_event(
        "lanstream_vcam64",
        "INFO",
        "VCamStop",
        &format!("Filter Stop (audio={})", f.is_audio),
        &format!("{{\"audio\":{}}}", f.is_audio),
    );
    S_OK
}

unsafe extern "system" fn filter_pause(this: *mut c_void) -> i32 {
    let f = &*(this as *const CaptureFilter);
    f.state.store(FILTER_STATE_PAUSED, Ordering::Release);
    let start_qpc = f.ensure_stream_start_qpc();
    for &p in f.pins_slice() {
        if !p.is_null() {
            let hr = (*p).start_worker(start_qpc);
            if hr < 0 {
                return hr;
            }
        }
    }
    S_OK
}

unsafe extern "system" fn filter_run(this: *mut c_void, t_start: i64) -> i32 {
    let f = &*(this as *const CaptureFilter);
    f.t_start.store(t_start, Ordering::Release);
    f.state.store(FILTER_STATE_RUNNING, Ordering::Release);
    let start_qpc = f.ensure_stream_start_qpc();
    let mut hr = S_OK;
    for &p in f.pins_slice() {
        if !p.is_null() {
            hr = (*p).start_worker(start_qpc);
            if hr < 0 {
                break;
            }
        }
    }
    let video_connected = !f.is_audio
        && !f.pins[0].is_null()
        && (*f.pins[0]).conn.lock().map(|g| g.is_some()).unwrap_or(false);
    let audio_pin_idx = if f.is_audio { 0 } else { 1 };
    let audio_connected = f
        .pins
        .get(audio_pin_idx)
        .copied()
        .filter(|p| !p.is_null())
        .and_then(|p| (*p).conn.lock().ok().map(|g| g.is_some()))
        .unwrap_or(false);
    append_diag_event(
        "lanstream_vcam64",
        if hr < 0 { "ERROR" } else { "INFO" },
        "VCamRun",
        &format!(
            "Filter Run (audio={} video_conn={} audio_conn={} hr=0x{:08X})",
            f.is_audio, video_connected, audio_connected, hr as u32
        ),
        &format!(
            "{{\"audio\":{},\"video_connected\":{},\"audio_connected\":{},\"hr\":\"0x{:08X}\"}}",
            f.is_audio, video_connected, audio_connected, hr as u32
        ),
    );
    hr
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
        filter: f,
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
    let target = if f.is_audio {
        match req.as_str() {
            "Capture Audio" | "Audio" | "0" => f.pins[0],
            _ => null_mut(),
        }
    } else {
        match req.as_str() {
            "Capture" | "0" => f.pins[0],
            "Capture Audio" | "Audio" | "1" => f.pins[1],
            _ => null_mut(),
        }
    };
    if !target.is_null() {
        *pp_pin = &mut (*target).ipin_vtbl as *mut _ as *mut c_void;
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

#[inline]
unsafe fn filter_from_proc(this: *mut c_void) -> *mut CaptureFilter {
    (this as *mut u8).sub(offset_of!(CaptureFilter, vid_proc_vtbl)) as *mut CaptureFilter
}

unsafe extern "system" fn proc_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    filter_qi(filter_from_proc(this) as *mut c_void, riid, ppv)
}

unsafe extern "system" fn proc_add_ref(this: *mut c_void) -> u32 {
    (*filter_from_proc(this)).add_ref_inner()
}

unsafe extern "system" fn proc_release(this: *mut c_void) -> u32 {
    CaptureFilter::release_inner(filter_from_proc(this))
}

unsafe extern "system" fn proc_get_range(
    _this: *mut c_void,
    property: i32,
    p_min: *mut i32,
    p_max: *mut i32,
    p_stepping_delta: *mut i32,
    p_default: *mut i32,
    p_caps_flags: *mut i32,
) -> i32 {
    if !(0..14).contains(&property) {
        return PROPSET_E_ID_NOTSUPPORTED;
    }
    let (mn, mx, step, def) = match property {
        6 => (0, 1, 1, 1),   // ColorEnable
        10 => (0, 2, 1, 2),  // PowerLineFrequency (0=Disabled, 1=50Hz, 2=60Hz)
        _ => (0, 255, 1, 128),
    };
    if !p_min.is_null() {
        *p_min = mn;
    }
    if !p_max.is_null() {
        *p_max = mx;
    }
    if !p_stepping_delta.is_null() {
        *p_stepping_delta = step;
    }
    if !p_default.is_null() {
        *p_default = def;
    }
    if !p_caps_flags.is_null() {
        *p_caps_flags = 0x0002; // VideoProcAmp_Flags_Manual
    }
    S_OK
}

unsafe extern "system" fn proc_set(
    this: *mut c_void,
    property: i32,
    l_value: i32,
    flags: i32,
) -> i32 {
    if !(0..14).contains(&property) {
        return PROPSET_E_ID_NOTSUPPORTED;
    }
    let f = &*filter_from_proc(this);
    if let Ok(mut g) = f.proc_amp_vals.lock() {
        g[property as usize] = (l_value, flags);
    }
    S_OK
}

unsafe extern "system" fn proc_get(
    this: *mut c_void,
    property: i32,
    l_value: *mut i32,
    flags: *mut i32,
) -> i32 {
    if l_value.is_null() || flags.is_null() {
        return E_POINTER;
    }
    if !(0..14).contains(&property) {
        return PROPSET_E_ID_NOTSUPPORTED;
    }
    let f = &*filter_from_proc(this);
    if let Ok(g) = f.proc_amp_vals.lock() {
        let (v, fl) = g[property as usize];
        *l_value = v;
        *flags = fl;
    }
    S_OK
}

static IAM_VIDEO_PROC_AMP_VTBL: IAMVideoProcAmpVtbl = IAMVideoProcAmpVtbl {
    QueryInterface: proc_qi,
    AddRef: proc_add_ref,
    Release: proc_release,
    GetRange: proc_get_range,
    Set: proc_set,
    Get: proc_get,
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
        append_diag_event(
            "lanstream_vcam64",
            "ERROR",
            "VCamConnectFailed",
            "Receive pin lacks IMemInputPin",
            &format!("{{\"audio\":{},\"hr\":\"0x{:08X}\"}}", pin.is_audio, VFW_E_NO_ACCEPTABLE_TYPES as u32),
        );
        return VFW_E_NO_ACCEPTABLE_TYPES;
    }

    let self_ipin = &(*pin).ipin_vtbl as *const _ as *mut c_void;
    let mut chosen_mt: *mut AM_MEDIA_TYPE = null_mut();
    let mut chosen_vfmt = pin.preferred_video_format();
    let mut chosen_afmt = pin
        .current_audio_fmt
        .lock()
        .map(|g| *g)
        .unwrap_or_else(|_| AudioOutFormat::default_fmt());

    let try_mt = |mt_ptr: *mut AM_MEDIA_TYPE| -> bool {
        if !pmt.is_null() && !media_type_matches_filter(&*mt_ptr, &*pmt) {
            return false;
        }
        pin_receive_connection(p_receive_pin, self_ipin, mt_ptr) >= 0
    };

    if pin.is_audio {
        if !pmt.is_null() && (*pmt).majortype != GUID_NULL && !(*pmt).pbFormat.is_null() {
            if let Ok(req_afmt) = validate_audio_media_type(&*pmt) {
                if let Ok(copy_mt) = create_audio_media_type(req_afmt.sample_rate, req_afmt.channels) {
                    if try_mt(copy_mt) {
                        chosen_mt = copy_mt;
                        chosen_afmt = req_afmt;
                    } else {
                        delete_media_type(copy_mt);
                    }
                }
            }
        }
        if chosen_mt.is_null() {
            if let Ok(def_mt) = create_audio_media_type(chosen_afmt.sample_rate, chosen_afmt.channels) {
                if try_mt(def_mt) {
                    chosen_mt = def_mt;
                } else {
                    delete_media_type(def_mt);
                }
            }
        }
        if chosen_mt.is_null() {
            for &(rate, ch) in &AUDIO_CAP_PRESETS {
                if let Ok(mt) = create_audio_media_type(rate, ch) {
                    if try_mt(mt) {
                        chosen_mt = mt;
                        chosen_afmt = AudioOutFormat {
                            sample_rate: rate,
                            channels: ch,
                        };
                        break;
                    }
                    delete_media_type(mt);
                }
            }
        }
    } else {
        // 1. Exact caller media type if specified
        if !pmt.is_null() && (*pmt).majortype != GUID_NULL && !(*pmt).pbFormat.is_null() {
            if let Ok(req_fmt) = parse_video_media_type(&*pmt) {
                if let Ok(mt) = create_video_media_type(
                    req_fmt.width,
                    req_fmt.height,
                    req_fmt.fps,
                    req_fmt.pix.to_subtype(),
                    0,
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
        // 3. Fallback capability sweep across pure NV12 60 FPS presets
        if chosen_mt.is_null() {
            for idx in 0..VIDEO_CAP_COUNT {
                let p = get_video_preset(idx).unwrap();
                let vf = VideoOutFormat {
                    width: p.width,
                    height: p.height,
                    fps: p.fps,
                    pix: p.pix,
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
        append_diag_event(
            "lanstream_vcam64",
            "ERROR",
            "VCamConnectFailed",
            "No acceptable media type negotiated",
            &format!("{{\"audio\":{},\"hr\":\"0x{:08X}\"}}", pin.is_audio, VFW_E_NO_ACCEPTABLE_TYPES as u32),
        );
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
            append_diag_event(
                "lanstream_vcam64",
                "ERROR",
                "VCamConnectFailed",
                "CoCreateInstance IMemAllocator failed",
                &format!("{{\"audio\":{},\"hr\":\"0x{:08X}\"}}", pin.is_audio, E_OUTOFMEMORY as u32),
            );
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
        let align = chosen_afmt.byte_align();
        let cb_raw = sug.cbBuffer.clamp(1764, 19_200) as usize;
        let frames = (cb_raw / align).max(441);
        let cb_buf = (frames * align) as i32;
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
                cBuffers: 2,
                cbBuffer: (chosen_vfmt.byte_len().max(64)) as i32,
                cbAlign: 1,
                cbPrefix: 0,
            },
            0usize,
        )
    };

    let mut actual: ALLOCATOR_PROPERTIES = zeroed();
    let set_hr = allocator_set_properties(alloc, &desired, &mut actual);
    if set_hr < 0 {
        com_release(alloc);
        delete_media_type(chosen_mt);
        com_release(mem_input);
        append_diag_event(
            "lanstream_vcam64",
            "ERROR",
            "VCamConnectFailed",
            &format!("IMemAllocator::SetProperties failed hr=0x{:08X}", set_hr as u32),
            &format!("{{\"audio\":{},\"hr\":\"0x{:08X}\"}}", pin.is_audio, set_hr as u32),
        );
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
            audio_fmt: chosen_afmt,
            audio_chunk_frames: audio_frames,
        });
    }
    if pin.is_audio {
        append_diag_event(
            "lanstream_vcam64",
            "INFO",
            "VCamConnected",
            &format!("Audio pin connected ({} Hz {} ch)", chosen_afmt.sample_rate, chosen_afmt.channels),
            &format!(
                "{{\"audio\":true,\"sample_rate\":{},\"channels\":{},\"frames\":{audio_frames}}}",
                chosen_afmt.sample_rate, chosen_afmt.channels
            ),
        );
    } else {
        let tag = pixel_format_tag(chosen_vfmt.pix);
        append_diag_event(
            "lanstream_vcam64",
            "INFO",
            "VCamConnected",
            &format!(
                "Video pin connected ({}x{}@{} {tag})",
                chosen_vfmt.width, chosen_vfmt.height, chosen_vfmt.fps
            ),
            &format!(
                "{{\"audio\":false,\"width\":{},\"height\":{},\"fps\":{},\"pix\":\"{tag}\"}}",
                chosen_vfmt.width, chosen_vfmt.height, chosen_vfmt.fps
            ),
        );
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
        return match validate_audio_media_type(&*pmt) {
            Ok(afmt) => {
                if let Ok(mut g) = pin.current_audio_fmt.lock() {
                    *g = afmt;
                }
                append_diag_event(
                    "lanstream_vcam64",
                    "INFO",
                    "VCamSetFormat",
                    &format!("Audio SetFormat {} Hz {} ch", afmt.sample_rate, afmt.channels),
                    &format!(
                        "{{\"audio\":true,\"sample_rate\":{},\"channels\":{}}}",
                        afmt.sample_rate, afmt.channels
                    ),
                );
                S_OK
            }
            Err(hr) => hr,
        };
    }
    match parse_video_media_type(&*pmt) {
        Ok(fmt) => {
            if let Ok(mut g) = pin.current_video_fmt.lock() {
                *g = fmt;
            }
            pin.custom_video_fmt_set.store(true, Ordering::Release);
            let tag = pixel_format_tag(fmt.pix);
            append_diag_event(
                "lanstream_vcam64",
                "INFO",
                "VCamSetFormat",
                &format!("Video SetFormat {}x{}@{} {tag}", fmt.width, fmt.height, fmt.fps),
                &format!(
                    "{{\"audio\":false,\"width\":{},\"height\":{},\"fps\":{},\"pix\":\"{tag}\"}}",
                    fmt.width, fmt.height, fmt.fps
                ),
            );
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
        let afmt = pin
            .current_audio_fmt
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|_| AudioOutFormat::default_fmt());
        create_audio_media_type(afmt.sample_rate, afmt.channels)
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
        *pi_count = AUDIO_CAP_PRESETS.len() as i32;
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
        let Some(&(rate, ch)) = AUDIO_CAP_PRESETS.get(index as usize) else {
            return S_FALSE;
        };
        let Ok(mt) = create_audio_media_type(rate, ch) else {
            return E_OUTOFMEMORY;
        };
        *ppmt = mt;
        let caps = &mut *(p_scc as *mut AUDIO_STREAM_CONFIG_CAPS);
        *caps = AUDIO_STREAM_CONFIG_CAPS {
            guid: FORMAT_WAVE_FORMAT_EX,
            MinimumChannels: 1,
            MaximumChannels: 2,
            ChannelsGranularity: 1,
            MinimumBitsPerSample: 16,
            MaximumBitsPerSample: 16,
            BitsPerSampleGranularity: 16,
            MinimumSampleFrequency: 44_100,
            MaximumSampleFrequency: AUDIO_SAMPLE_RATE,
            SampleFrequencyGranularity: 0,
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
    let interval = 10_000_000i64 / (preset.fps.max(1) as i64);
    let bps = (preset.pix.frame_bytes(preset.width, preset.height) as i32).saturating_mul(8)
        * (preset.fps as i32);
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
        CropGranularityX: 0,
        CropGranularityY: 0,
        CropAlignX: 0,
        CropAlignY: 0,
        MinOutputSize: SIZE {
            cx: preset.width as i32,
            cy: preset.height as i32,
        },
        MaxOutputSize: SIZE {
            cx: preset.width as i32,
            cy: preset.height as i32,
        },
        OutputGranularityX: 0,
        OutputGranularityY: 0,
        StretchTapsX: 0,
        StretchTapsY: 0,
        ShrinkTapsX: 0,
        ShrinkTapsY: 0,
        MinFrameInterval: interval,
        MaxFrameInterval: interval,
        MinBitsPerSecond: bps,
        MaxBitsPerSecond: bps,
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
    /// 1-based profile slot selected by the CLSID passed to DllGetClassObject.
    slot: u8,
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
    append_diag_event(
        "lanstream_vcam64",
        "INFO",
        "VCamOpened",
        &format!("COM filter created (audio={})", cf.is_audio),
        &format!("{{\"audio\":{}}}", cf.is_audio),
    );
    let filter = CaptureFilter::new_boxed(cf.slot, cf.is_audio);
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
    // One DLL serves the video + audio CLSIDs of all three profile slots. The
    // CLSID alone determines (slot, is_audio); nothing here is process-global.
    let Some((slot, is_audio)) = slot_for_filter_clsid(&*rclsid) else {
        return CLASS_E_CLASSNOTAVAILABLE;
    };

    lock_inc();
    let cf = Box::into_raw(Box::new(ClassFactoryObj {
        vtbl: &CLASS_FACTORY_VTBL,
        ref_count: AtomicU32::new(1),
        is_audio,
        slot,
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

unsafe fn mapper_register_filter(mapper: *mut c_void, slot: u8, is_audio: bool) -> i32 {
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

    let info = slot_info(slot);
    if is_audio {
        let pin_types = REGPINTYPES {
            clsMajorType: &MEDIATYPE_AUDIO,
            clsMinorType: &MEDIASUBTYPE_PCM,
        };
        let pin_reg = REGFILTERPINS2 {
            dwFlags: REG_PINFLAG_B_OUTPUT,
            cInstances: 4,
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
        let name_w = to_wide(info.audio_friendly_name);
        reg_fn(
            mapper,
            &info.audio_clsid,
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
        ];
        let audio_pin_types = REGPINTYPES {
            clsMajorType: &MEDIATYPE_AUDIO,
            clsMinorType: &MEDIASUBTYPE_PCM,
        };
        let pins_reg = [
            REGFILTERPINS2 {
                dwFlags: REG_PINFLAG_B_OUTPUT,
                cInstances: 4,
                nMediaTypes: pin_types.len() as u32,
                lpMediaType: pin_types.as_ptr(),
                nMediums: 0,
                lpMedium: null(),
                clsPinCategory: &PIN_CATEGORY_CAPTURE,
            },
            REGFILTERPINS2 {
                dwFlags: REG_PINFLAG_B_OUTPUT,
                cInstances: 4,
                nMediaTypes: 1,
                lpMediaType: &audio_pin_types,
                nMediums: 0,
                lpMedium: null(),
                clsPinCategory: &PIN_CATEGORY_CAPTURE,
            },
        ];
        let rf2 = REGFILTER2 {
            dwVersion: 2,
            dwMerit: MERIT_DO_NOT_USE,
            cPins2: pins_reg.len() as u32,
            rgPins2: pins_reg.as_ptr(),
        };
        let name_w = to_wide(info.video_friendly_name);
        reg_fn(
            mapper,
            &info.video_clsid,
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

    // Register every profile slot (P1 legacy + P2/P3) for this DLL. P1 is
    // written first so the legacy Capture Card is always available unchanged.
    for info in LANSTREAM_SLOTS.iter() {
        if let Err(hr) =
            write_hklm_clsid(info.video_clsid_str, info.video_friendly_name, &dll_path)
        {
            return hr;
        }
        if let Err(hr) =
            write_hklm_clsid(info.audio_clsid_str, info.audio_friendly_name, &dll_path)
        {
            return hr;
        }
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
        let mut first_err = S_OK;
        for info in LANSTREAM_SLOTS.iter() {
            mapper_unregister_filter(mapper, &CLSID_VIDEO_INPUT_CATEGORY, &info.video_clsid);
            mapper_unregister_filter(mapper, &CLSID_AUDIO_INPUT_CATEGORY, &info.audio_clsid);
            let h1 = mapper_register_filter(mapper, info.slot, false);
            let h2 = mapper_register_filter(mapper, info.slot, true);
            if first_err >= 0 && h1 < 0 {
                first_err = h1;
            }
            if first_err >= 0 && h2 < 0 {
                first_err = h2;
            }
        }
        com_release(mapper);
        first_err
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
        for info in LANSTREAM_SLOTS.iter() {
            mapper_unregister_filter(mapper, &CLSID_VIDEO_INPUT_CATEGORY, &info.video_clsid);
            mapper_unregister_filter(mapper, &CLSID_AUDIO_INPUT_CATEGORY, &info.audio_clsid);
        }
        com_release(mapper);
    }

    // Remove every profile slot's CLSID trees, not just the legacy P1 pair.
    for info in LANSTREAM_SLOTS.iter() {
        let vid_key = to_wide(&format!("SOFTWARE\\Classes\\CLSID\\{}", info.video_clsid_str));
        let aud_key = to_wide(&format!("SOFTWARE\\Classes\\CLSID\\{}", info.audio_clsid_str));
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, vid_key.as_ptr());
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, aud_key.as_ptr());
    }

    if need_uninit {
        CoUninitialize();
    }
    S_OK
}

#[cfg(test)]
pub(crate) static COM_TEST_GUARD: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48khz_stereo_to_44100hz_stereo_and_mono_without_drift() {
        let mut prev = [0i16; 2];
        let mut phase = 0u64;
        let out_frames = 441usize;
        let afmt_stereo = AudioOutFormat {
            sample_rate: 44_100,
            channels: 2,
        };
        let in_frames = 480usize;
        let mut hist = vec![0i16; (in_frames + 1) * 2];
        for i in 0..in_frames {
            hist[(i + 1) * 2] = (i as i16) * 10;
            hist[(i + 1) * 2 + 1] = -(i as i16) * 10;
        }
        let mut out_stereo = vec![0i16; out_frames * 2];
        resample_48k_stereo_chunk(
            &hist,
            in_frames,
            &mut out_stereo,
            out_frames,
            afmt_stereo,
            AUDIO_SAMPLE_RATE as u64,
            &mut phase,
            &mut prev,
        );
        assert_eq!(phase, 0);
        assert_eq!(prev, [479 * 10, -479 * 10]);
        assert!(out_stereo[out_frames * 2 - 2] > 4000);
        assert!(out_stereo[out_frames * 2 - 1] < -4000);

        let afmt_mono = AudioOutFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let mono_hist = vec![0i16, 0i16, 1000, 3000, 2000, 4000];
        let mut out_mono = vec![0i16; 2];
        let mut mono_phase = 0u64;
        let mut mono_prev = [0i16; 2];
        resample_48k_stereo_chunk(
            &mono_hist,
            2,
            &mut out_mono,
            2,
            afmt_mono,
            AUDIO_SAMPLE_RATE as u64,
            &mut mono_phase,
            &mut mono_prev,
        );
        // k=0 uses index 0 (0,0) -> 0; k=1 uses index 1 (1000,3000) -> avg 2000
        assert_eq!(out_mono, vec![0, 2000]);
    }

    #[test]
    fn composite_capture_filter_exposes_both_video_and_audio_capture_pins() {
        let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let locks_before = active_lock_count();

        let mut cf_ptr: *mut c_void = null_mut();
        assert_eq!(
            unsafe { com_get_class_object(&CLSID_LANSTREAM_VIDEO, &IID_ICLASS_FACTORY, &mut cf_ptr) },
            S_OK
        );
        let cf_vt = unsafe { &**(cf_ptr as *const *const IClassFactoryVtbl) };
        let mut bf_ptr: *mut c_void = null_mut();
        assert_eq!(
            unsafe { (cf_vt.CreateInstance)(cf_ptr, null_mut(), &IID_IBASE_FILTER, &mut bf_ptr) },
            S_OK
        );
        unsafe { com_release(cf_ptr) };

        let bf_vt = unsafe { &**(bf_ptr as *const *const IBaseFilterVtbl) };
        let mut ep_ptr: *mut c_void = null_mut();
        assert_eq!(unsafe { (bf_vt.EnumPins)(bf_ptr, &mut ep_ptr) }, S_OK);
        let ep_vt = unsafe { &**(ep_ptr as *const *const IEnumPinsVtbl) };

        let mut pins = [null_mut(), null_mut()];
        let mut fetched = 0u32;
        assert_eq!(unsafe { (ep_vt.Next)(ep_ptr, 2, pins.as_mut_ptr(), &mut fetched) }, S_OK);
        assert_eq!(fetched, 2);

        let mut extra: *mut c_void = null_mut();
        let mut extra_fetched = 0u32;
        assert_eq!(
            unsafe { (ep_vt.Next)(ep_ptr, 1, &mut extra, &mut extra_fetched) },
            S_FALSE
        );
        assert_eq!(extra_fetched, 0);
        unsafe { com_release(ep_ptr) };

        let check_pin_cat_and_major = |pin_ptr: *mut c_void, expected_major: GUID| unsafe {
            let p_vt = &**(pin_ptr as *const *const IPinVtbl);
            let mut ks_ptr: *mut c_void = null_mut();
            assert_eq!((p_vt.QueryInterface)(pin_ptr, &IID_IKS_PROPERTY_SET, &mut ks_ptr), S_OK);
            let ks_vt = &**(ks_ptr as *const *const IKsPropertySetVtbl);
            let mut cat = GUID_NULL;
            let mut ret_b = 0u32;
            assert_eq!(
                (ks_vt.Get)(
                    ks_ptr,
                    &AMPROPSETID_PIN,
                    0,
                    null_mut(),
                    0,
                    &mut cat as *mut _ as *mut c_void,
                    size_of::<GUID>() as u32,
                    &mut ret_b,
                ),
                S_OK
            );
            assert_eq!(cat, PIN_CATEGORY_CAPTURE);
            com_release(ks_ptr);

            let mut em_ptr: *mut c_void = null_mut();
            assert_eq!((p_vt.EnumMediaTypes)(pin_ptr, &mut em_ptr), S_OK);
            let em_vt = &**(em_ptr as *const *const IEnumMediaTypesVtbl);
            let mut mt: *mut AM_MEDIA_TYPE = null_mut();
            let mut mf = 0u32;
            assert_eq!((em_vt.Next)(em_ptr, 1, &mut mt, &mut mf), S_OK);
            assert_eq!(mf, 1);
            assert_eq!((*mt).majortype, expected_major);
            delete_media_type(mt);
            com_release(em_ptr);
        };

        check_pin_cat_and_major(pins[0], MEDIATYPE_VIDEO);
        check_pin_cat_and_major(pins[1], MEDIATYPE_AUDIO);

        // Verify FindPin resolves both pins by ID and index.
        for (id, expected_pin) in [
            ("Capture", pins[0]),
            ("0", pins[0]),
            ("Capture Audio", pins[1]),
            ("Audio", pins[1]),
            ("1", pins[1]),
        ] {
            let wide = to_wide(id);
            let mut found: *mut c_void = null_mut();
            assert_eq!(unsafe { (bf_vt.FindPin)(bf_ptr, wide.as_ptr(), &mut found) }, S_OK);
            assert_eq!(found, expected_pin);
            unsafe { com_release(found) };
        }

        // Simulate TikTok GetClosestAudioMediaType + IAMBufferNegotiation + SetFormat on Pin 1.
        let p1_vt = unsafe { &**(pins[1] as *const *const IPinVtbl) };
        let mut sc_ptr: *mut c_void = null_mut();
        assert_eq!(
            unsafe { (p1_vt.QueryInterface)(pins[1], &IID_IAM_STREAM_CONFIG, &mut sc_ptr) },
            S_OK
        );
        let sc_vt = unsafe { &**(sc_ptr as *const *const IAMStreamConfigVtbl) };
        let (mut count, mut cap_sz) = (0i32, 0i32);
        assert_eq!(unsafe { (sc_vt.GetNumberOfCapabilities)(sc_ptr, &mut count, &mut cap_sz) }, S_OK);
        assert_eq!(count, AUDIO_CAP_PRESETS.len() as i32);
        assert_eq!(cap_sz, size_of::<AUDIO_STREAM_CONFIG_CAPS>() as i32);

        let mut mt: *mut AM_MEDIA_TYPE = null_mut();
        let mut scc_buf = [0u8; size_of::<AUDIO_STREAM_CONFIG_CAPS>()];
        assert_eq!(
            unsafe { (sc_vt.GetStreamCaps)(sc_ptr, 0, &mut mt, scc_buf.as_mut_ptr()) },
            S_OK
        );
        unsafe {
            assert_eq!((*mt).majortype, MEDIATYPE_AUDIO);
            assert_eq!((*mt).subtype, MEDIASUBTYPE_PCM);
            let wfx = std::ptr::read_unaligned((*mt).pbFormat as *const WAVEFORMATEX);
            let (fmt_tag, hz, ch, bps) = (
                wfx.wFormatTag,
                wfx.nSamplesPerSec,
                wfx.nChannels,
                wfx.wBitsPerSample,
            );
            assert_eq!(fmt_tag, WAVE_FORMAT_PCM);
            assert_eq!(hz, 48_000);
            assert_eq!(ch, 2);
            assert_eq!(bps, 16);
        }

        let mut bn_ptr: *mut c_void = null_mut();
        assert_eq!(
            unsafe { (p1_vt.QueryInterface)(pins[1], &IID_IAM_BUFFER_NEGOTIATION, &mut bn_ptr) },
            S_OK
        );
        let bn_vt = unsafe { &**(bn_ptr as *const *const IAMBufferNegotiationVtbl) };
        let req_props = ALLOCATOR_PROPERTIES {
            cBuffers: 4,
            cbBuffer: 4096,
            cbAlign: 1,
            cbPrefix: 0,
        };
        assert_eq!(unsafe { (bn_vt.SuggestAllocatorProperties)(bn_ptr, &req_props) }, S_OK);
        assert_eq!(unsafe { (sc_vt.SetFormat)(sc_ptr, mt) }, S_OK);

        unsafe {
            delete_media_type(mt);
            assert_eq!(com_release(bn_ptr), 4);
            assert_eq!(com_release(sc_ptr), 3);
            assert_eq!(com_release(pins[0]), 2);
            assert_eq!(com_release(pins[1]), 1);
            assert_eq!(com_release(bf_ptr), 0);
        }
        assert_eq!(active_lock_count(), locks_before);
    }

    #[test]
    fn video_presets_expose_only_nv12_60fps_with_900p_default() {
        assert_eq!(VIDEO_CAP_COUNT, 2);
        let p0 = get_video_preset(0).expect("preset 0 exists");
        assert_eq!((p0.width, p0.height, p0.fps, p0.pix), (1600, 900, 60, PixelFormat::Nv12));

        let p1 = get_video_preset(1).expect("preset 1 exists");
        assert_eq!((p1.width, p1.height, p1.fps, p1.pix), (1920, 1080, 60, PixelFormat::Nv12));
        assert!(get_video_preset(2).is_none());

        let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let locks_before = active_lock_count();

        let filter = CaptureFilter::new_boxed(1, false);
        let pin0 = unsafe { (*filter).pins[0] };
        let p0_vt = unsafe { &**(&(*pin0).ipin_vtbl as *const *const IPinVtbl) };
        let mut sc_ptr: *mut c_void = null_mut();
        assert_eq!(
            unsafe { (p0_vt.QueryInterface)(pin0 as *mut c_void, &IID_IAM_STREAM_CONFIG, &mut sc_ptr) },
            S_OK
        );
        let sc_vt = unsafe { &**(sc_ptr as *const *const IAMStreamConfigVtbl) };

        let (mut count, mut cap_sz) = (0i32, 0i32);
        assert_eq!(unsafe { (sc_vt.GetNumberOfCapabilities)(sc_ptr, &mut count, &mut cap_sz) }, S_OK);
        assert_eq!(count, 2);
        assert_eq!(cap_sz, size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32);

        let mut mt0: *mut AM_MEDIA_TYPE = null_mut();
        let mut mt1: *mut AM_MEDIA_TYPE = null_mut();
        let mut scc_buf = [0u8; size_of::<VIDEO_STREAM_CONFIG_CAPS>()];
        assert_eq!(unsafe { (sc_vt.GetStreamCaps)(sc_ptr, 0, &mut mt0, scc_buf.as_mut_ptr()) }, S_OK);
        let parsed0 = parse_video_media_type(unsafe { &*mt0 }).expect("1600x900@60 NV12 parses");
        assert_eq!((parsed0.width, parsed0.height, parsed0.fps, parsed0.pix), (1600, 900, 60, PixelFormat::Nv12));

        assert_eq!(unsafe { (sc_vt.GetStreamCaps)(sc_ptr, 1, &mut mt1, scc_buf.as_mut_ptr()) }, S_OK);
        let parsed1 = parse_video_media_type(unsafe { &*mt1 }).expect("1920x1080@60 NV12 parses");
        assert_eq!((parsed1.width, parsed1.height, parsed1.fps, parsed1.pix), (1920, 1080, 60, PixelFormat::Nv12));

        // Reject 30 FPS and 120 FPS intervals as well as MJPG, YUY2, and RGB32 subtypes.
        for bad_fps in [30u32, 120u32] {
            unsafe {
                let bad_fps_mt = create_video_media_type(1600, 900, bad_fps, MEDIASUBTYPE_NV12, 0).unwrap();
                assert_eq!(parse_video_media_type(&*bad_fps_mt), Err(VFW_E_INVALIDMEDIATYPE));
                delete_media_type(bad_fps_mt);
            }
        }
        for bad_sub in [MEDIASUBTYPE_MJPG, MEDIASUBTYPE_YUY2, MEDIASUBTYPE_RGB32] {
            unsafe {
                let bad_fmt_mt = create_video_media_type(1600, 900, 60, bad_sub, 0).unwrap();
                assert_eq!(parse_video_media_type(&*bad_fmt_mt), Err(VFW_E_INVALIDMEDIATYPE));
                delete_media_type(bad_fmt_mt);
            }
        }

        unsafe {
            delete_media_type(mt0);
            delete_media_type(mt1);
            assert_eq!(com_release(sc_ptr), 1);
            assert_eq!(com_release(filter as *mut c_void), 0);
        }
        assert_eq!(active_lock_count(), locks_before);
    }

    #[test]
    fn audio_pacing_primes_one_chunk_ahead_and_resyncs_after_stall() {
        let freq = 10_000_000i64;
        let sr = 48_000i128;
        let chunk = 1_024i128;
        let chunk_qpc = ((chunk * freq as i128) / sr) as i64;
        let mut anchor = 1_000_000i64;

        // First two chunks (idx 0 and idx 1) are due immediately to prime downstream mixer buffers.
        assert_eq!(
            audio_chunk_due_qpc(&mut anchor, 1_000_000, 0, chunk, freq, sr, 1),
            1_000_000
        );
        assert_eq!(
            audio_chunk_due_qpc(&mut anchor, 1_000_500, 1, chunk, freq, sr, 1),
            1_000_000
        );
        // Chunk 2 is paced exactly 1 chunk after anchor.
        assert_eq!(
            audio_chunk_due_qpc(&mut anchor, 1_001_000, 2, chunk, freq, sr, 1),
            1_000_000 + chunk_qpc
        );

        // Simulated 250ms stall (> 3 chunks) re-anchors pacing instead of bursting late samples.
        let stalled_now = 1_000_000 + chunk_qpc * 12;
        let due_after_stall = audio_chunk_due_qpc(&mut anchor, stalled_now, 3, chunk, freq, sr, 1);
        assert_eq!(due_after_stall, stalled_now);
        let rel_delta = (((3 * chunk * freq as i128) / sr) - ((2 * chunk * freq as i128) / sr)) as i64;
        assert_eq!(
            audio_chunk_due_qpc(&mut anchor, stalled_now + 1000, 4, chunk, freq, sr, 1),
            stalled_now + rel_delta
        );
    }

    #[test]
    fn profile_slot_mapping_and_friendly_names_cover_three_profiles() {
        let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // P1 keeps the exact legacy CLSIDs and friendly names.
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_VIDEO), Some((1, false)));
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_AUDIO), Some((1, true)));
        assert_eq!(slot_info(1).video_friendly_name, "LANStream Capture Card");
        assert_eq!(slot_info(1).audio_friendly_name, "LANStream Capture Card");
        assert_eq!(slot_info(1).video_clsid_str, "{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}");
        assert_eq!(slot_info(1).audio_clsid_str, "{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}");

        // P2/P3 CLSIDs map to slots 2/3 with the approved friendly names.
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_VIDEO_P2), Some((2, false)));
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_AUDIO_P2), Some((2, true)));
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_VIDEO_P3), Some((3, false)));
        assert_eq!(slot_for_filter_clsid(&CLSID_LANSTREAM_AUDIO_P3), Some((3, true)));
        assert_eq!(slot_info(2).video_friendly_name, "LANStream Capture P2");
        assert_eq!(slot_info(2).audio_friendly_name, "LANStream Capture P2");
        assert_eq!(slot_info(3).video_friendly_name, "LANStream Capture P3");
        assert_eq!(slot_info(3).audio_friendly_name, "LANStream Capture P3");

        // P2/P3 names deliberately do not contain the legacy P1 name, so
        // tiktokTP's substring fallback can never resolve them to P1.
        for info in [slot_info(2), slot_info(3)] {
            assert!(!info.video_friendly_name.contains("LANStream Capture Card"));
            assert!(!info.audio_friendly_name.contains("LANStream Capture Card"));
        }

        // Unknown CLSIDs are not mapped; an unknown slot falls back to P1.
        assert_eq!(slot_for_filter_clsid(&GUID_NULL), None);
        assert_eq!(slot_info(0).slot, 1);
        assert_eq!(slot_info(4).slot, 1);
    }

    #[test]
    fn worker_shm_and_frame_event_names_are_slot_scoped() {
        let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // Slot 1 must keep the legacy unsuffixed kernel object names so P1 stays
        // compatible with the existing writer/readers and an older running profile.
        assert_eq!(video_shm_name(1), "Local\\LANStream_VCam_Video_v2");
        assert_eq!(video_frame_event_name(1), "Local\\LANStream_VCam_FrameReady_v1");
        assert_eq!(audio_shm_name(1), "Local\\LANStream_VCam_Audio_v1");

        // Slots 2/3 use the shm `_p2` / `_p3` suffix.
        assert_eq!(video_shm_name(2), "Local\\LANStream_VCam_Video_v2_p2");
        assert_eq!(video_shm_name(3), "Local\\LANStream_VCam_Video_v2_p3");
        assert_eq!(video_frame_event_name(2), "Local\\LANStream_VCam_FrameReady_v1_p2");
        assert_eq!(video_frame_event_name(3), "Local\\LANStream_VCam_FrameReady_v1_p3");
        assert_eq!(audio_shm_name(2), "Local\\LANStream_VCam_Audio_v1_p2");
        assert_eq!(audio_shm_name(3), "Local\\LANStream_VCam_Audio_v1_p3");

        // No two slot/kind objects may collide.
        let names = [
            video_shm_name(1),
            video_shm_name(2),
            video_shm_name(3),
            audio_shm_name(1),
            audio_shm_name(2),
            audio_shm_name(3),
            video_frame_event_name(1),
            video_frame_event_name(2),
            video_frame_event_name(3),
        ];
        for i in 0..names.len() {
            for j in (i + 1)..names.len() {
                assert_ne!(names[i], names[j], "kernel name {i} and {j} collide");
            }
        }
    }

    #[test]
    fn capture_filters_carry_slot_clsid_name_and_pin_slot() {
        let _guard = COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let locks_before = active_lock_count();

        for info in LANSTREAM_SLOTS.iter().copied() {
            for is_audio in [false, true] {
                let filter = CaptureFilter::new_boxed(info.slot, is_audio);
                unsafe {
                    let f = &*filter;
                    assert_eq!(f.slot, info.slot);
                    assert_eq!(f.is_audio, is_audio);
                    assert_eq!(
                        f.clsid,
                        if is_audio { info.audio_clsid } else { info.video_clsid }
                    );
                    let expected_name = if is_audio {
                        info.audio_friendly_name
                    } else {
                        info.video_friendly_name
                    };
                    assert_eq!(
                        f.filter_name.lock().unwrap().as_str(),
                        expected_name,
                        "slot {} is_audio={is_audio}",
                        info.slot
                    );
                    // Legacy pin layout: composite video filter = [Video, Audio],
                    // audio-only filter = [Audio]. Every pin inherits the slot.
                    assert_eq!(f.pin_count, if is_audio { 1 } else { 2 });
                    for i in 0..f.pin_count {
                        let pin = f.pins[i];
                        assert!(!pin.is_null());
                        assert_eq!((*pin).slot, info.slot);
                        assert_eq!((*pin).is_audio, is_audio || i == 1);
                        assert_eq!((*pin).filter, filter);
                    }
                    // Pin 0 of a composite filter is the video worker and Pin 1 the
                    // audio worker; both must carry the same slot so they read that
                    // slot's video and audio rings.
                    if !is_audio {
                        let video_pin = &*f.pins[0];
                        let audio_pin = &*f.pins[1];
                        assert!(!video_pin.is_audio);
                        assert!(audio_pin.is_audio);
                        assert_eq!(video_pin.slot, audio_pin.slot);
                    }
                    // Freeing the filter must release the module lock and all pins.
                    assert_eq!(com_release(filter as *mut c_void), 0);
                }
            }
        }
        assert_eq!(active_lock_count(), locks_before);
    }
}

// Hold 1–3 decoded frames only after repeated starvation. Never step backwards
// when raising the reserve, and recover one frame at a time on a stable link.
#[derive(Default)]
struct FrameReserve { lag: u64, misses: u32, window: u32, stable: u32 }
impl FrameReserve {
    fn note_late(&mut self) {
        self.misses = self.misses.saturating_add(1);
        self.stable = 0;
    }
    fn select(&mut self, active: bool, newest: u64, previous: u64) -> u64 {
        if !active || previous == 0 || newest < previous {
            *self = Self::default();
            return 0;
        }
        let available = newest - previous;
        self.window += 1;
        if available == 0 {
            self.misses += 1;
            self.stable = 0;
        } else {
            self.stable += 1;
        }
        if self.misses >= 2 {
            self.lag = (self.lag + 1).min(3);
            self.misses = 0;
            self.window = 0;
        } else if self.window >= 120 {
            self.misses = 0;
            self.window = 0;
        }
        if self.stable >= 600 {
            self.lag = self.lag.saturating_sub(1);
            self.stable = 0;
        }
        // Never select the frame just delivered. Build reserve only from a
        // burst of queued frames, not by replaying the last sample.
        self.lag.min(available.saturating_sub(1))
    }
}
#[test]
fn automatic_video_reserve_bounds_delay_and_recovers() {
    let mut b = FrameReserve::default();
    for _ in 0..10 { assert_eq!(b.select(true, 50, 50),0); }
    assert_eq!(b.select(true, 55, 50),3);
    assert_eq!(b.select(true, 51, 50),0);
    for _ in 0..1800 {b.select(true, 55, 50);}
    assert_eq!(b.lag,0);
    assert_eq!(b.select(true, 2, 50),0);
}


#[test]
fn every_fresh_frame_advances_even_when_reserve_grows() {
    let mut buffer=FrameReserve::default();
    let mut previous=100;
    for newest in [101,102,103,105,106,107,110,111,112,113,114] {
        buffer.note_late();
        let lag=buffer.select(true,newest,previous);
        assert!(newest-lag>previous);
        assert!(lag<=3);
        previous=newest-lag;
    }
    assert_eq!(buffer.select(true,1,previous),0);
}
