#![allow(non_snake_case, non_camel_case_types)]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

/// Maximum number of independent LANStream profiles which may run together.
pub const MAX_PROFILE_SLOT: u8 = 3;

pub const VIDEO_SHM_NAME: &str = "Local\\LANStream_VCam_Video_v2";
pub const VIDEO_SHM_NAME_V1_LEGACY: &str = "Local\\LANStream_VCam_Video_v1";
pub const VIDEO_FRAME_EVENT_NAME: &str = "Local\\LANStream_VCam_FrameReady_v1";
pub const AUDIO_SHM_NAME: &str = "Local\\LANStream_VCam_Audio_v1";
pub const PACKET_SHM_NAME: &str = "Local\\LANStream_VCam_Packet_v2";
pub const WEBCAM_OVERLAY_SHM_NAME: &str = "Local\\LANStream_Webcam_Overlay_v1";

pub const VIDEO_MAGIC: u32 = 0x4C53_5631; // "LSV1"
pub const AUDIO_MAGIC: u32 = 0x4C53_4131; // "LSA1"
pub const PACKET_MAGIC: u32 = 0x4C53_504B; // "LSPK"
pub const WEBCAM_OVERLAY_MAGIC: u32 = 0x4C53_5743; // "LSWC"

pub const VIDEO_CODEC_H264: u32 = 1;
pub const VIDEO_CODEC_HEVC: u32 = 2;
pub const VIDEO_CODEC_AV1: u32 = 3;

const PKT_REC_DATA: u32 = 0x504B_5431;
const PKT_REC_WRAP: u32 = 0x504B_5752;

pub const STATE_IDLE: u32 = 0;
pub const STATE_STREAMING: u32 = 1;

pub const PIX_FMT_NV12: u32 = 1;

pub const MAX_VIDEO_WIDTH: u32 = 3840;
pub const MAX_VIDEO_HEIGHT: u32 = 2160;
pub const MAX_SLOT_BYTES: usize = (MAX_VIDEO_WIDTH as usize * MAX_VIDEO_HEIGHT as usize * 3) / 2;
pub const VIDEO_SLOT_COUNT: usize = 8;
pub const VIDEO_SLOT_COUNT_V1_LEGACY: usize = 3;
pub const HEADER_BYTES: usize = 64;
pub const VIDEO_SHM_TOTAL_BYTES: usize = HEADER_BYTES + VIDEO_SLOT_COUNT * MAX_SLOT_BYTES;
pub const VIDEO_SHM_LEGACY_V1_TOTAL_BYTES: usize =
    HEADER_BYTES + VIDEO_SLOT_COUNT_V1_LEGACY * MAX_SLOT_BYTES;

/// Receiver-side webcam overlay ring: NV12 canvas (`Y` + interleaved `UV`) + 8-bit alpha mask.
/// Owned by the LANStream receiver process and consumed by the tap's SHM video writer, so the
/// webcam is baked into the decoded frames consumed by the virtual Capture Card (OBS/TikTok)
/// without any topmost window on the sender's desktop.
pub const WEBCAM_OVERLAY_MAX_WIDTH: u32 = 640;
pub const WEBCAM_OVERLAY_MAX_HEIGHT: u32 = 360;
pub const WEBCAM_OVERLAY_MAX_PIXELS: usize =
    (WEBCAM_OVERLAY_MAX_WIDTH as usize) * (WEBCAM_OVERLAY_MAX_HEIGHT as usize);
pub const WEBCAM_OVERLAY_SLOT_BYTES: usize = (WEBCAM_OVERLAY_MAX_PIXELS * 5) / 2;
pub const WEBCAM_OVERLAY_SLOT_COUNT: usize = 3;
pub const WEBCAM_OVERLAY_SHM_TOTAL_BYTES: usize =
    HEADER_BYTES + WEBCAM_OVERLAY_SLOT_COUNT * WEBCAM_OVERLAY_SLOT_BYTES;
pub const WEBCAM_OVERLAY_TIMEOUT_MS: u64 = 2_500;

/// Computes the bottom-right webcam bubble size and margin for a video frame of `video_w`×`video_h`.
/// Returns `(canvas_w, canvas_h, margin)`. `canvas_w` is a multiple of 4 and `canvas_h`/`margin`
/// are even so NV12 chroma stays aligned. The same layout is used by the camera feed writer
/// (LANStream.exe) and the SHM video blitter (tap DLL).
pub fn webcam_overlay_layout(video_w: u32, video_h: u32) -> (u32, u32, u32) {
    let vh = video_h.max(2);
    // Webcam bubble is intentionally large (about 1/3 of the stream height):
    // 1080p → 616×346, 900p → 512×288 (2× the previous 0.16 factor, clamped to 640×360).
    let mut height = ((vh as f64) * 0.32).round() as u32;
    height = height.clamp(120, 360);
    height &= !1;
    height = height.min(WEBCAM_OVERLAY_MAX_HEIGHT) & !1;
    let width = ((((height * 16) / 9 + 2) / 4) * 4).min(WEBCAM_OVERLAY_MAX_WIDTH);
    let margin = (((height * 8 + 50) / 100) + 1) & !1;
    let _ = video_w;
    (width, height, margin)
}

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_RING_FRAMES: usize = 65_536;
pub const AUDIO_RING_BYTES: usize = AUDIO_RING_FRAMES * 4;
pub const AUDIO_SHM_TOTAL_BYTES: usize = HEADER_BYTES + AUDIO_RING_BYTES;

pub const PACKET_RING_BYTES: usize = 128 * 1024 * 1024;
pub const PACKET_SHM_TOTAL_BYTES: usize = HEADER_BYTES + PACKET_RING_BYTES;
pub const MAX_COMPRESSED_PACKET_BYTES: usize = 16 * 1024 * 1024;

pub const TELEMETRY_TIMEOUT_MS: u64 = 1_800;
pub const PACKET_HEARTBEAT_TIMEOUT_MS: u64 = 3_500;

/// In-process slot override for DLL hosts (virtual camera) that cannot inherit the
/// LANStream process environment. Zero falls back to `LANSTREAM_PROFILE_SLOT`.
static PROFILE_SLOT_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// Selects the profile slot used by every `open_default()` in this process.
/// Slot 1 (and the legacy unconfigured slot 0) keep the original unsuffixed names
/// so the already registered Capture Card and an older running profile remain compatible.
pub fn set_profile_slot(slot: u8) {
    PROFILE_SLOT_OVERRIDE.store(slot.min(MAX_PROFILE_SLOT), Ordering::Release);
}

/// Active LANStream profile slot (1..=3), or 0 for a legacy launch without a slot.
pub fn profile_slot() -> u8 {
    let local = PROFILE_SLOT_OVERRIDE.load(Ordering::Acquire);
    if local != 0 {
        return local;
    }
    std::env::var("LANSTREAM_PROFILE_SLOT")
        .ok()
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|slot| (1..=MAX_PROFILE_SLOT).contains(slot))
        .unwrap_or(0)
}

/// Maps a legacy kernel-object name to its profile namespace.
/// Profile 1 has no suffix (backward compatible); profiles 2 and 3 get `_p2` / `_p3`.
pub fn profile_scoped_name(base: &str, slot: u8) -> String {
    if (2..=MAX_PROFILE_SLOT).contains(&slot) {
        format!("{base}_p{slot}")
    } else {
        base.to_owned()
    }
}

fn default_object_name(base: &str) -> String {
    profile_scoped_name(base, profile_slot())
}

const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
const INVALID_HANDLE_VALUE: isize = -1;

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileMappingW(
        hFile: *mut c_void,
        lpFileMappingAttributes: *const c_void,
        flProtect: u32,
        dwMaximumSizeHigh: u32,
        dwMaximumSizeLow: u32,
        lpName: *const u16,
    ) -> *mut c_void;
    fn OpenFileMappingW(
        dwDesiredAccess: u32,
        bInheritHandle: i32,
        lpName: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        hFileMappingObject: *mut c_void,
        dwDesiredAccess: u32,
        dwFileOffsetHigh: u32,
        dwFileOffsetLow: u32,
        dwNumberOfBytesToMap: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(lpBaseAddress: *const c_void) -> i32;
    fn CloseHandle(hObject: *mut c_void) -> i32;
    fn CreateEventW(
        lpEventAttributes: *const c_void,
        bManualReset: i32,
        bInitialState: i32,
        lpName: *const u16,
    ) -> *mut c_void;
    fn SetEvent(hEvent: *mut c_void) -> i32;
    fn WaitForSingleObject(hHandle: *mut c_void, dwMilliseconds: u32) -> u32;
    fn GetTickCount64() -> u64;
    fn GetLastError() -> u32;
}

const WAIT_OBJECT_0: u32 = 0;

pub fn now_tick_ms() -> u64 {
    unsafe { GetTickCount64() }
}

#[repr(C)]
pub struct VideoShmHeader {
    pub magic: AtomicU32,
    pub state: AtomicU32,
    pub write_seq: AtomicU64,
    pub heartbeat_ms: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub fps: AtomicU32,
    pub format: AtomicU32,
    pub frame_ts_100ns: AtomicU64,
    pub source_width: AtomicU32,
    pub motion: AtomicU32,
    pub reserve: AtomicU32,
    pub gpu_scale: AtomicU32,
}

pub const VCAM_MUTE_TIMEOUT_MS: u64 = 2_500;

#[repr(C)]
pub struct AudioShmHeader {
    pub magic: AtomicU32,
    pub state: AtomicU32,
    pub write_frame_pos: AtomicU64,
    pub heartbeat_ms: AtomicU64,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    /// Heartbeat tick (`GetTickCount64`) updated by `LANStream` while audio is routed to a
    /// dedicated virtual microphone (`Micro Máy 1`) so DirectShow Capture Card Pin 1 outputs
    /// pure silence and avoids duplicate speaker monitoring / echo.
    pub vcam_mute_hb_ms: AtomicU64,
    // Use two reserved words without changing the 64-byte ABI used by TP Audio Router.
    pub network_audio_ms: AtomicU64,
    pub writing_since: AtomicU64,
    pub reserved: [u64; 1],
}

#[repr(C)]
pub struct WebcamOverlayHeader {
    pub magic: AtomicU32,
    pub state: AtomicU32,
    pub write_seq: AtomicU64,
    pub heartbeat_ms: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub margin: AtomicU32,
    pub reserved0: AtomicU32,
    pub reserved: [u64; 3],
}

const _: () = assert!(size_of::<VideoShmHeader>() == HEADER_BYTES);
const _: () = assert!(size_of::<AudioShmHeader>() == HEADER_BYTES);
const _: () = assert!(size_of::<WebcamOverlayHeader>() == HEADER_BYTES);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoTelemetry {
    pub active: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub seq: u64,
    pub source_width: u32,
    pub motion: u32,
    pub reserve: u32,
    pub gpu_scale: bool,
}

struct ShmMapping {
    handle: *mut c_void,
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for ShmMapping {}
unsafe impl Sync for ShmMapping {}

impl ShmMapping {
    fn open_or_create(name: &str, size: usize) -> Result<Self, String> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);

        let size_u64 = size as u64;
        let size_hi = (size_u64 >> 32) as u32;
        let size_lo = (size_u64 & 0xFFFF_FFFF) as u32;

        unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE as *mut c_void,
                null(),
                PAGE_READWRITE,
                size_hi,
                size_lo,
                wide.as_ptr(),
            );
            if handle.is_null() {
                return Err(format!("CreateFileMappingW({name}) failed: {}", GetLastError()));
            }
            let ptr = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) as *mut u8;
            if ptr.is_null() {
                let err = GetLastError();
                CloseHandle(handle);
                return Err(format!("MapViewOfFile({name}) failed: {err}"));
            }
            Ok(Self { handle, ptr, size })
        }
    }

    fn open_existing(name: &str, size: usize) -> Option<Self> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr());
            if handle.is_null() {
                return None;
            }
            let ptr = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) as *mut u8;
            if ptr.is_null() {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle, ptr, size })
        }
    }

    #[inline]
    fn base(&self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                UnmapViewOfFile(self.ptr as *const c_void);
                self.ptr = null_mut();
            }
            if !self.handle.is_null() {
                CloseHandle(self.handle);
                self.handle = null_mut();
            }
        }
    }
}

/// Named Win32 auto-reset event used to wake the DirectShow video push loop within microseconds
/// of a newly decoded frame landing in shared memory.
pub struct FrameReadyEvent {
    handle: *mut c_void,
}

unsafe impl Send for FrameReadyEvent {}
unsafe impl Sync for FrameReadyEvent {}

impl FrameReadyEvent {
    /// Opens or creates the default global-per-session video frame notification event.
    pub fn open_or_create_default() -> Result<Self, String> {
        let name = default_object_name(VIDEO_FRAME_EVENT_NAME);
        Self::open_or_create_named(&name)
    }

    /// Opens or creates a named Win32 auto-reset event (`Local\...`).
    pub fn open_or_create_named(name: &str) -> Result<Self, String> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        let handle = unsafe { CreateEventW(null(), 0, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(format!("CreateEventW({name}) failed: {}", unsafe {
                GetLastError()
            }));
        }
        Ok(Self { handle })
    }

    /// Signals waiting DirectShow video consumer threads that a new frame is ready.
    #[inline]
    pub fn signal(&self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = SetEvent(self.handle);
            }
        }
    }

    /// Waits up to `timeout_ms` milliseconds for a signal; returns `true` when signaled.
    #[inline]
    pub fn wait_ms(&self, timeout_ms: u32) -> bool {
        if self.handle.is_null() {
            return false;
        }
        unsafe { WaitForSingleObject(self.handle, timeout_ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for FrameReadyEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

fn init_video_header_if_needed(hdr: &VideoShmHeader) {
    if hdr.magic.load(Ordering::Acquire) != VIDEO_MAGIC {
        hdr.state.store(STATE_IDLE, Ordering::Relaxed);
        hdr.write_seq.store(0, Ordering::Relaxed);
        hdr.heartbeat_ms.store(0, Ordering::Relaxed);
        hdr.width.store(1600, Ordering::Relaxed);
        hdr.height.store(900, Ordering::Relaxed);
        hdr.fps.store(60, Ordering::Relaxed);
        hdr.format.store(PIX_FMT_NV12, Ordering::Relaxed);
        hdr.frame_ts_100ns.store(0, Ordering::Relaxed);
        hdr.magic.store(VIDEO_MAGIC, Ordering::Release);
    }
}

unsafe fn write_nv12_into_mapping(
    map: &ShmMapping,
    slot_count: usize,
    width: u32,
    height: u32,
    fps: u32,
    y_ptr: *const u8,
    y_stride: usize,
    uv_ptr: *const u8,
    uv_stride: usize,
    overlay: Option<&WebcamOverlayReader>,
) -> bool {
    if width < 2
        || height < 2
        || (width & 1) != 0
        || (height & 1) != 0
        || width > MAX_VIDEO_WIDTH
        || height > MAX_VIDEO_HEIGHT
        || y_ptr.is_null()
        || uv_ptr.is_null()
    {
        return false;
    }
    let w = width as usize;
    let h = height as usize;
    if y_stride < w || uv_stride < w {
        return false;
    }

    let needed = (w * h * 3) / 2;
    if needed > MAX_SLOT_BYTES {
        return false;
    }

    let hdr = &*(map.base() as *const VideoShmHeader);
    let next_seq = hdr.write_seq.load(Ordering::Relaxed).saturating_add(1);
    let slot_idx = (next_seq as usize) % slot_count;
    let slot_offset = HEADER_BYTES + slot_idx * MAX_SLOT_BYTES;
    if slot_offset + needed > map.size {
        return false;
    }
    let dst_y = map.base().add(slot_offset);

    if y_stride == w {
        copy_nonoverlapping(y_ptr, dst_y, w * h);
    } else {
        for row in 0..h {
            copy_nonoverlapping(y_ptr.add(row * y_stride), dst_y.add(row * w), w);
        }
    }

    let dst_uv = dst_y.add(w * h);
    let uv_rows = h / 2;
    if uv_stride == w {
        copy_nonoverlapping(uv_ptr, dst_uv, w * uv_rows);
    } else {
        for row in 0..uv_rows {
            copy_nonoverlapping(uv_ptr.add(row * uv_stride), dst_uv.add(row * w), w);
        }
    }

    if let Some(reader) = overlay {
        // Blend the receiver-side webcam into this not-yet-published NV12 slot so every
        // consumer of the SHM video ring (virtual Capture Card / OBS / TikTok) sees it.
        let _ = reader.blend_into_nv12(dst_y, width, height);
    }

    let now = now_tick_ms();
    hdr.magic.store(VIDEO_MAGIC, Ordering::Relaxed);
    hdr.width.store(width, Ordering::Relaxed);
    hdr.height.store(height, Ordering::Relaxed);
    hdr.fps.store(fps.max(1), Ordering::Relaxed);
    hdr.format.store(PIX_FMT_NV12, Ordering::Relaxed);
    hdr.frame_ts_100ns.store(now.saturating_mul(10_000), Ordering::Relaxed);
    hdr.heartbeat_ms.store(now, Ordering::Relaxed);
    hdr.state.store(STATE_STREAMING, Ordering::Relaxed);
    fence(Ordering::Release);
    hdr.write_seq.store(next_seq, Ordering::Release);
    true
}

struct LegacyMirrorState {
    probe_count: u64,
    map: Option<ShmMapping>,
}

pub struct ShmVideoWriter {
    map: ShmMapping,
    frame_event: Option<FrameReadyEvent>,
    legacy_mirror_name: Option<&'static str>,
    legacy_v1: Mutex<LegacyMirrorState>,
    webcam_overlay: Mutex<Option<WebcamOverlayReader>>,
}

impl ShmVideoWriter {
    pub fn set_source(&self,width:u32,motion:u32,gpu:bool) {
        let hdr=self.header();
        hdr.source_width.store(width,Ordering::Relaxed);
        hdr.motion.store(motion,Ordering::Relaxed);
        hdr.gpu_scale.store(gpu as u32,Ordering::Relaxed);
    }
    pub fn open_default() -> Result<Self, String> {
        let slot = profile_slot();
        let name = default_object_name(VIDEO_SHM_NAME);
        let legacy = (slot < 2).then_some(VIDEO_SHM_NAME_V1_LEGACY);
        Self::open_named_with_legacy(&name, legacy, true)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        Self::open_named_with_legacy(name, None, false)
    }

    #[cfg(test)]
    fn open_named_with_overlay(name: &str, overlay_name: &str) -> Result<Self, String> {
        let writer = Self::open_named(name)?;
        Ok(Self {
            webcam_overlay: Mutex::new(WebcamOverlayReader::open_named(overlay_name).ok()),
            ..writer
        })
    }

    fn open_named_with_legacy(
        name: &str,
        legacy_mirror_name: Option<&'static str>,
        signal_default_event: bool,
    ) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, VIDEO_SHM_TOTAL_BYTES)?;
        let hdr = unsafe { &*(map.base() as *const VideoShmHeader) };
        init_video_header_if_needed(hdr);
        // Every profile's writer must wake its own DirectShow video thread. Scoped
        // profiles (2/3) have no legacy mirror but still need the kernel event.
        let frame_event = signal_default_event
            .then(FrameReadyEvent::open_or_create_default)
            .transpose()
            .ok()
            .flatten();
        Ok(Self {
            map,
            frame_event,
            legacy_mirror_name,
            legacy_v1: Mutex::new(LegacyMirrorState {
                probe_count: 0,
                map: None,
            }),
            webcam_overlay: Mutex::new(None),
        })
    }

    #[inline]
    fn header(&self) -> &VideoShmHeader {
        unsafe { &*(self.map.base() as *const VideoShmHeader) }
    }

    /// Writes planar NV12 (`y_ptr` + interleaved `uv_ptr`) into the 8-slot lock-free ring,
    /// mirroring to legacy `v1` if an older host (e.g. un-restarted DirectShow host) has it open.
    ///
    /// # Safety
    /// Caller must guarantee `y_ptr` is readable for at least `height * y_stride` bytes and
    /// `uv_ptr` is readable for at least `(height / 2) * uv_stride` bytes.
    pub unsafe fn write_nv12_planes(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        y_ptr: *const u8,
        y_stride: usize,
        uv_ptr: *const u8,
        uv_stride: usize,
    ) -> bool {
        let mut overlay_guard = match self.webcam_overlay.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if overlay_guard.is_none() {
            *overlay_guard = WebcamOverlayReader::open_default().ok();
        }
        let overlay = overlay_guard.as_ref();
        let ok = write_nv12_into_mapping(
            &self.map,
            VIDEO_SLOT_COUNT,
            width,
            height,
            fps,
            y_ptr,
            y_stride,
            uv_ptr,
            uv_stride,
            overlay,
        );
        if ok {
            if let Some(legacy_name) = self.legacy_mirror_name {
                if let Ok(mut g) = self.legacy_v1.lock() {
                    if g.map.is_none() && (g.probe_count % 300) == 0 {
                        g.map = ShmMapping::open_existing(
                            legacy_name,
                            VIDEO_SHM_LEGACY_V1_TOTAL_BYTES,
                        );
                    }
                    g.probe_count = g.probe_count.saturating_add(1);
                    if let Some(ref lmap) = g.map {
                        let _ = write_nv12_into_mapping(
                            lmap,
                            VIDEO_SLOT_COUNT_V1_LEGACY,
                            width,
                            height,
                            fps,
                            y_ptr,
                            y_stride,
                            uv_ptr,
                            uv_stride,
                            overlay,
                        );
                    }
                }
            }
            if let Some(ref ev) = self.frame_event {
                ev.signal();
            }
        }
        ok
    }

    pub fn mark_stopped(&self) {
        let hdr = self.header();
        hdr.state.store(STATE_IDLE, Ordering::Release);
        hdr.heartbeat_ms.store(0, Ordering::Release);
        let mut closed_mirror = None;
        if let Ok(mut g) = self.legacy_v1.lock() {
            closed_mirror = g.map.take();
        }
        let mirror = closed_mirror.or_else(|| {
            self.legacy_mirror_name.and_then(|legacy_name| {
                ShmMapping::open_existing(legacy_name, VIDEO_SHM_LEGACY_V1_TOTAL_BYTES)
            })
        });
        if let Some(lmap) = mirror {
            let lhdr = unsafe { &*(lmap.base() as *const VideoShmHeader) };
            lhdr.state.store(STATE_IDLE, Ordering::Release);
            lhdr.heartbeat_ms.store(0, Ordering::Release);
        }
    }
}

pub struct ShmVideoReader {
    map: ShmMapping,
}

impl ShmVideoReader {
    pub fn set_reserve(&self,frames:u64) {
        self.header().reserve.store(frames.min(3) as u32,Ordering::Relaxed);
    }
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(VIDEO_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, VIDEO_SHM_TOTAL_BYTES)?;
        Ok(Self { map })
    }

    #[inline]
    fn header(&self) -> &VideoShmHeader {
        unsafe { &*(self.map.base() as *const VideoShmHeader) }
    }

    pub fn peek_telemetry(&self) -> VideoTelemetry {
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != VIDEO_MAGIC {
            return VideoTelemetry::default();
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let seq = hdr.write_seq.load(Ordering::Acquire);
        let now = now_tick_ms();
        let fresh = state == STATE_STREAMING
            && seq > 0
            && hb > 0
            && now.saturating_sub(hb) <= TELEMETRY_TIMEOUT_MS;
        VideoTelemetry {
            active: fresh,
            width: hdr.width.load(Ordering::Acquire),
            height: hdr.height.load(Ordering::Acquire),
            fps: hdr.fps.load(Ordering::Acquire),
            seq,
            source_width: hdr.source_width.load(Ordering::Relaxed),
            motion: hdr.motion.load(Ordering::Relaxed),
            reserve: hdr.reserve.load(Ordering::Relaxed),
            gpu_scale: hdr.gpu_scale.load(Ordering::Relaxed)!=0,
        }
    }

    /// Zero-copy read of the latest active NV12 frame directly from the 8-slot shared-memory ring.
    /// Passes `&[u8]` (`(width * height * 3) / 2` bytes) to `f` and verifies via sequence counter
    /// that the slot was not overwritten mid-read.
    pub fn with_latest_nv12<R, F>(&self, f: F) -> Option<(u32, u32, u64, R)>
    where F: FnMut(&[u8], u32, u32) -> R {
        self.with_buffered_nv12(0, f)
    }

    pub fn with_buffered_nv12<R, F>(&self, lag: u64, f: F) -> Option<(u32, u32, u64, R)>
    where F: FnMut(&[u8], u32, u32) -> R {
        self.read_nv12(lag, None, f)
    }

    /// Choose from the same sequence snapshot used to locate the ring slot.
    pub fn with_next_nv12<R,F>(&self, previous:u64, f:F) -> Option<(u32,u32,u64,R)>
    where F: FnMut(&[u8], u32, u32) -> R {
        self.read_nv12(0, Some(previous), f)
    }

    fn read_nv12<R, F>(&self, lag: u64, previous: Option<u64>, mut f: F) -> Option<(u32, u32, u64, R)>
    where
        F: FnMut(&[u8], u32, u32) -> R,
    {
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != VIDEO_MAGIC {
            return None;
        }
        for _attempt in 0..4 {
            let state = hdr.state.load(Ordering::Acquire);
            let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
            let seq_before = hdr.write_seq.load(Ordering::Acquire);
            let now = now_tick_ms();
            if state != STATE_STREAMING
                || seq_before == 0
                || hb == 0
                || now.saturating_sub(hb) > TELEMETRY_TIMEOUT_MS
            {
                return None;
            }
            let w = hdr.width.load(Ordering::Acquire);
            let h = hdr.height.load(Ordering::Acquire);
            let fmt = hdr.format.load(Ordering::Acquire);
            if fmt != PIX_FMT_NV12
                || w < 2
                || h < 2
                || (w & 1) != 0
                || (h & 1) != 0
                || w > MAX_VIDEO_WIDTH
                || h > MAX_VIDEO_HEIGHT
            {
                return None;
            }

            let bytes = (w as usize * h as usize * 3) / 2;
            if bytes > MAX_SLOT_BYTES {
                return None;
            }
            // A new stream may not yet contain enough history.
            let selected = match previous {
                // Do not replay stale samples. The camera handles actual outages separately.
                Some(last) if last == seq_before => return None,
                Some(last) if last > 0 && last < seq_before => (last+1).max(seq_before.saturating_sub(3)),
                Some(_) => seq_before,
                None => seq_before.saturating_sub(lag.min(3)).max(1),
            };
            let slot_idx = (selected as usize) % VIDEO_SLOT_COUNT;
            let slot_offset = HEADER_BYTES + slot_idx * MAX_SLOT_BYTES;
            if slot_offset + bytes > self.map.size {
                return None;
            }

            let res = unsafe {
                let slice = std::slice::from_raw_parts(self.map.base().add(slot_offset), bytes);
                f(slice, w, h)
            };
            fence(Ordering::Acquire);
            let seq_after = hdr.write_seq.load(Ordering::Acquire);
            if hdr.state.load(Ordering::Acquire) == STATE_STREAMING
                && seq_after >= seq_before
                && seq_after.saturating_sub(selected) <= (VIDEO_SLOT_COUNT.saturating_sub(2) as u64)
                && hdr.width.load(Ordering::Acquire) == w
                && hdr.height.load(Ordering::Acquire) == h
            {
                return Some((w, h, selected, res));
            }
        }
        None
    }

    /// Snapshots a specific `seq` slot into `out_buf` once when entering freeze-on-disconnect
    /// fallback, avoiding continuous per-frame heap copies during live streaming.
    pub fn read_slot_by_seq(
        &self,
        seq: u64,
        expected_w: u32,
        expected_h: u32,
        out_buf: &mut Vec<u8>,
    ) -> bool {
        if seq == 0
            || expected_w < 2
            || expected_h < 2
            || (expected_w & 1) != 0
            || (expected_h & 1) != 0
            || expected_w > MAX_VIDEO_WIDTH
            || expected_h > MAX_VIDEO_HEIGHT
        {
            return false;
        }
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != VIDEO_MAGIC {
            return false;
        }
        let bytes = (expected_w as usize * expected_h as usize * 3) / 2;
        if bytes > MAX_SLOT_BYTES {
            return false;
        }
        let slot_idx = (seq as usize) % VIDEO_SLOT_COUNT;
        let slot_offset = HEADER_BYTES + slot_idx * MAX_SLOT_BYTES;
        if slot_offset + bytes > self.map.size {
            return false;
        }
        let cur_seq = hdr.write_seq.load(Ordering::Acquire);
        if cur_seq < seq
            || cur_seq.saturating_sub(seq) > (VIDEO_SLOT_COUNT.saturating_sub(2) as u64)
        {
            return false;
        }
        out_buf.resize(bytes, 0);
        unsafe {
            let src = self.map.base().add(slot_offset);
            copy_nonoverlapping(src, out_buf.as_mut_ptr(), bytes);
        }
        fence(Ordering::Acquire);
        let post_seq = hdr.write_seq.load(Ordering::Acquire);
        post_seq >= seq
            && post_seq.saturating_sub(seq) <= (VIDEO_SLOT_COUNT.saturating_sub(2) as u64)
    }

    /// Reads the latest active NV12 frame into `out_buf` (resized automatically).
    /// Returns `Some((width, height, seq))` if an active frame is available.
    pub fn read_latest_nv12(&self, out_buf: &mut Vec<u8>) -> Option<(u32, u32, u64)> {
        let (w, h, seq, ()) = self.with_latest_nv12(|slice, _w, _h| {
            out_buf.resize(slice.len(), 0);
            unsafe {
                copy_nonoverlapping(slice.as_ptr(), out_buf.as_mut_ptr(), slice.len());
            }
        })?;
        Some((w, h, seq))
    }
}

/// Writes webcam overlay canvases (NV12 `Y` + interleaved `UV` + 8-bit alpha) for the active
/// LANStream profile. Created by the receiver process's webcam feed thread.
pub struct WebcamOverlayWriter {
    map: ShmMapping,
}

impl WebcamOverlayWriter {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(WEBCAM_OVERLAY_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, WEBCAM_OVERLAY_SHM_TOTAL_BYTES)?;
        let hdr = unsafe { &*(map.base() as *const WebcamOverlayHeader) };
        if hdr.magic.load(Ordering::Acquire) != WEBCAM_OVERLAY_MAGIC {
            hdr.state.store(STATE_IDLE, Ordering::Relaxed);
            hdr.write_seq.store(0, Ordering::Relaxed);
            hdr.heartbeat_ms.store(0, Ordering::Relaxed);
            hdr.width.store(0, Ordering::Relaxed);
            hdr.height.store(0, Ordering::Relaxed);
            hdr.margin.store(0, Ordering::Relaxed);
            hdr.reserved0.store(0, Ordering::Relaxed);
            hdr.magic.store(WEBCAM_OVERLAY_MAGIC, Ordering::Release);
        }
        Ok(Self { map })
    }

    /// Publishes one overlay canvas frame. `y_ptr` is `width*height` bytes, `uv_ptr` is
    /// `width*height/2` bytes (interleaved U,V), `alpha_ptr` is `width*height` bytes.
    ///
    /// # Safety
    /// Caller must guarantee each pointer is readable for the byte counts above.
    pub unsafe fn write_nv12_overlay(
        &self,
        width: u32,
        height: u32,
        margin: u32,
        y_ptr: *const u8,
        uv_ptr: *const u8,
        alpha_ptr: *const u8,
    ) -> bool {
        if width < 4
            || height < 2
            || (width & 3) != 0
            || (height & 1) != 0
            || width > WEBCAM_OVERLAY_MAX_WIDTH
            || height > WEBCAM_OVERLAY_MAX_HEIGHT
            || y_ptr.is_null()
            || uv_ptr.is_null()
            || alpha_ptr.is_null()
        {
            return false;
        }
        let w = width as usize;
        let h = height as usize;
        let pixels = w * h;
        if pixels > WEBCAM_OVERLAY_MAX_PIXELS {
            return false;
        }
        let uv_bytes = pixels / 2;
        let hdr = unsafe { &*(self.map.base() as *const WebcamOverlayHeader) };
        let next_seq = hdr.write_seq.load(Ordering::Relaxed).saturating_add(1);
        let slot_idx = (next_seq as usize) % WEBCAM_OVERLAY_SLOT_COUNT;
        let slot_offset = HEADER_BYTES + slot_idx * WEBCAM_OVERLAY_SLOT_BYTES;
        if slot_offset + pixels + uv_bytes + pixels > self.map.size {
            return false;
        }
        let dst = unsafe { self.map.base().add(slot_offset) };
        unsafe {
            copy_nonoverlapping(y_ptr, dst, pixels);
            copy_nonoverlapping(uv_ptr, dst.add(pixels), uv_bytes);
            copy_nonoverlapping(alpha_ptr, dst.add(pixels + uv_bytes), pixels);
        }
        let now = now_tick_ms();
        hdr.width.store(width, Ordering::Relaxed);
        hdr.height.store(height, Ordering::Relaxed);
        hdr.margin.store(margin, Ordering::Relaxed);
        hdr.heartbeat_ms.store(now, Ordering::Relaxed);
        hdr.state.store(STATE_STREAMING, Ordering::Relaxed);
        fence(Ordering::Release);
        hdr.write_seq.store(next_seq, Ordering::Release);
        true
    }

    pub fn mark_stopped(&self) {
        let hdr = unsafe { &*(self.map.base() as *const WebcamOverlayHeader) };
        hdr.state.store(STATE_IDLE, Ordering::Release);
        hdr.heartbeat_ms.store(0, Ordering::Release);
    }
}

/// Reads the latest active webcam overlay canvas and alpha-blends it into an NV12 frame.
/// Cheap when no overlay is active (only header checks); safe to call for every video frame.
pub struct WebcamOverlayReader {
    map: ShmMapping,
}

impl WebcamOverlayReader {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(WEBCAM_OVERLAY_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, WEBCAM_OVERLAY_SHM_TOTAL_BYTES)?;
        Ok(Self { map })
    }

    pub fn is_active(&self) -> bool {
        let hdr = unsafe { &*(self.map.base() as *const WebcamOverlayHeader) };
        if hdr.magic.load(Ordering::Acquire) != WEBCAM_OVERLAY_MAGIC {
            return false;
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let seq = hdr.write_seq.load(Ordering::Acquire);
        let now = now_tick_ms();
        state == STATE_STREAMING
            && seq > 0
            && hb > 0
            && now.saturating_sub(hb) <= WEBCAM_OVERLAY_TIMEOUT_MS
    }

    /// Alpha-blends the active webcam overlay into the bottom-right corner of `dst` (a packed
    /// NV12 frame `video_w`×`video_h`). Returns `true` when overlay pixels were blended.
    ///
    /// # Safety
    /// `dst` must point to a writable packed NV12 buffer of at least `video_w*video_h*3/2` bytes.
    pub unsafe fn blend_into_nv12(&self, dst: *mut u8, video_w: u32, video_h: u32) -> bool {
        if dst.is_null()
            || video_w < 2
            || video_h < 2
            || (video_w & 1) != 0
            || (video_h & 1) != 0
            || video_w > MAX_VIDEO_WIDTH
            || video_h > MAX_VIDEO_HEIGHT
        {
            return false;
        }
        let hdr = unsafe { &*(self.map.base() as *const WebcamOverlayHeader) };
        if hdr.magic.load(Ordering::Acquire) != WEBCAM_OVERLAY_MAGIC {
            return false;
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let seq = hdr.write_seq.load(Ordering::Acquire);
        let now = now_tick_ms();
        if state != STATE_STREAMING
            || seq == 0
            || hb == 0
            || now.saturating_sub(hb) > WEBCAM_OVERLAY_TIMEOUT_MS
        {
            return false;
        }
        let ow = hdr.width.load(Ordering::Acquire);
        let oh = hdr.height.load(Ordering::Acquire);
        let margin = hdr.margin.load(Ordering::Acquire);
        if ow < 4
            || oh < 2
            || (ow & 3) != 0
            || (oh & 1) != 0
            || ow > WEBCAM_OVERLAY_MAX_WIDTH
            || oh > WEBCAM_OVERLAY_MAX_HEIGHT
            || ow + margin > video_w
            || oh + margin > video_h
        {
            return false;
        }
        let owu = ow as usize;
        let ohu = oh as usize;
        let pixels = owu * ohu;
        if pixels > WEBCAM_OVERLAY_MAX_PIXELS {
            return false;
        }
        let slot_idx = (seq as usize) % WEBCAM_OVERLAY_SLOT_COUNT;
        let slot_offset = HEADER_BYTES + slot_idx * WEBCAM_OVERLAY_SLOT_BYTES;
        let uv_bytes = pixels / 2;
        if slot_offset + pixels + uv_bytes + pixels > self.map.size {
            return false;
        }
        // Keep the overlay's top-left chroma-aligned even if a caller passes odd geometry.
        let x = ((video_w - ow - margin) & !1) as usize;
        let y = ((video_h - oh - margin) & !1) as usize;
        let dw = video_w as usize;
        let dh = video_h as usize;
        let base = self.map.base();
        unsafe {
            let ov_y = base.add(slot_offset);
            let ov_uv = ov_y.add(pixels);
            let ov_a = ov_uv.add(uv_bytes);
            let dst_y = dst;
            let dst_uv = dst.add(dw * dh);
            for row in 0..ohu {
                let oy_row = ov_y.add(row * owu);
                let a_row = ov_a.add(row * owu);
                let dy_off = (y + row) * dw + x;
                for col in 0..owu {
                    let a = *a_row.add(col) as u32;
                    if a == 0 {
                        continue;
                    }
                    let d = dst_y.add(dy_off + col);
                    let s = *oy_row.add(col);
                    if a == 255 {
                        *d = s;
                    } else {
                        *d = ((s as u32 * a + *d as u32 * (255 - a) + 127) / 255) as u8;
                    }
                }
                if (row & 1) == 0 {
                    let duv_off = ((y + row) / 2) * dw + x;
                    let ouv_row = ov_uv.add((row / 2) * owu);
                    let next_row_a = if row + 1 < ohu {
                        Some(ov_a.add((row + 1) * owu))
                    } else {
                        None
                    };
                    for col in (0..owu).step_by(2) {
                        let a00 = *a_row.add(col) as u32;
                        let a01 = *a_row.add(col + 1) as u32;
                        let (a10, a11) = match next_row_a {
                            Some(row2) => (*row2.add(col) as u32, *row2.add(col + 1) as u32),
                            None => (a00, a01),
                        };
                        let a = (a00 + a01 + a10 + a11 + 2) / 4;
                        if a == 0 {
                            continue;
                        }
                        for k in 0..2 {
                            let d = dst_uv.add(duv_off + col + k);
                            let s = *ouv_row.add(col + k);
                            if a == 255 {
                                *d = s;
                            } else {
                                *d = ((s as u32 * a + *d as u32 * (255 - a) + 127) / 255) as u8;
                            }
                        }
                    }
                }
            }
        }
        fence(Ordering::Acquire);
        let seq_after = hdr.write_seq.load(Ordering::Acquire);
        hdr.state.load(Ordering::Acquire) == STATE_STREAMING
            && seq_after >= seq
            && seq_after.saturating_sub(seq) <= (WEBCAM_OVERLAY_SLOT_COUNT.saturating_sub(2) as u64)
    }
}

pub struct ShmAudioWriter {
    map: ShmMapping,
}

impl ShmAudioWriter {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(AUDIO_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, AUDIO_SHM_TOTAL_BYTES)?;
        let hdr = unsafe { &*(map.base() as *const AudioShmHeader) };
        if hdr.magic.load(Ordering::Acquire) != AUDIO_MAGIC {
            hdr.state.store(STATE_IDLE, Ordering::Relaxed);
            hdr.write_frame_pos.store(0, Ordering::Relaxed);
            hdr.heartbeat_ms.store(0, Ordering::Relaxed);
            hdr.sample_rate.store(AUDIO_SAMPLE_RATE, Ordering::Relaxed);
            hdr.channels.store(AUDIO_CHANNELS, Ordering::Relaxed);
            hdr.magic.store(AUDIO_MAGIC, Ordering::Release);
        }
        Ok(Self { map })
    }

    #[inline]
    fn header(&self) -> &AudioShmHeader {
        unsafe { &*(self.map.base() as *const AudioShmHeader) }
    }

    /// Writes interleaved stereo i16 (`L, R, L, R, ...`) frames into the lock-free ring buffer.
    pub fn write_s16_stereo(&self, interleaved_stereo: &[i16]) {
        let frames = interleaved_stereo.len() / 2;
        if frames == 0 {
            return;
        }
        let hdr = self.header();
        let ring_base = unsafe { self.map.base().add(HEADER_BYTES) as *mut i16 };

        let write_pos = hdr.write_frame_pos.load(Ordering::Relaxed);
        let mut src_off = 0usize;
        let mut rem = frames;
        let mut cur_pos = write_pos;

        while rem > 0 {
            let ring_idx = (cur_pos as usize) % AUDIO_RING_FRAMES;
            let chunk_frames = rem.min(AUDIO_RING_FRAMES - ring_idx);
            unsafe {
                copy_nonoverlapping(
                    interleaved_stereo.as_ptr().add(src_off * 2),
                    ring_base.add(ring_idx * 2),
                    chunk_frames * 2,
                );
            }
            src_off += chunk_frames;
            cur_pos += chunk_frames as u64;
            rem -= chunk_frames;
        }

        let now = now_tick_ms();
        hdr.magic.store(AUDIO_MAGIC, Ordering::Relaxed);
        hdr.sample_rate.store(AUDIO_SAMPLE_RATE, Ordering::Relaxed);
        hdr.channels.store(AUDIO_CHANNELS, Ordering::Relaxed);
        hdr.heartbeat_ms.store(now, Ordering::Relaxed);
        hdr.state.store(STATE_STREAMING, Ordering::Relaxed);
        fence(Ordering::Release);
        hdr.write_frame_pos.store(cur_pos, Ordering::Release);
    }

    // The dedicated channel has priority over legacy audio, including silent samples.
    // Avoid interleaving two independent 48 kHz clocks in the same ring.
    fn write_source(&self, samples: &[i16], network: bool) {
        let h = self.header();
        let now = now_tick_ms().max(1);
        if network { h.network_audio_ms.store(now, Ordering::Release); }
        let old = h.writing_since.load(Ordering::Acquire);
        if old != 0 && now.saturating_sub(old) < 1000 { return; }
        if h.writing_since.compare_exchange(old,now,Ordering::AcqRel,Ordering::Acquire).is_err() { return; }
        let last = h.network_audio_ms.load(Ordering::Acquire);
        if network || last == 0 || now.saturating_sub(last) > 2000 {
            self.write_s16_stereo(samples);
        }
        h.writing_since.store(0,Ordering::Release);
    }

    pub fn write_network_audio(&self, samples: &[i16]) {
        self.write_source(samples,true);
    }

    /// Converts raw PCM (`S16LSB` or `F32LSB`, arbitrary channel count & sample rate) to 48kHz stereo i16 and writes.
    pub fn write_pcm_converted(
        &self,
        src_freq: i32,
        src_channels: u8,
        is_float: bool,
        data: &[u8],
        scratch: &mut Vec<i16>,
    ) {
        let ch = src_channels as usize;
        if src_freq <= 0 || ch == 0 {
            return;
        }
        let sample_bytes = if is_float { 4 } else { 2 };
        let frame_bytes = ch * sample_bytes;
        let in_frames = data.len() / frame_bytes;
        if in_frames == 0 {
            return;
        }

        scratch.clear();
        if src_freq as u32 == AUDIO_SAMPLE_RATE && !is_float && ch == 2 {
            let ptr = data.as_ptr();
            // Copy aligned safely even if `data` is arbitrary byte alignment.
            scratch.reserve(in_frames * 2);
            for i in 0..in_frames {
                let b = i * 4;
                let l = i16::from_le_bytes([unsafe { *ptr.add(b) }, unsafe { *ptr.add(b + 1) }]);
                let r = i16::from_le_bytes([unsafe { *ptr.add(b + 2) }, unsafe { *ptr.add(b + 3) }]);
                scratch.push(l);
                scratch.push(r);
            }
            self.write_source(scratch,false);
            return;
        }

        let read_sample_i16 = |frame_idx: usize, c: usize| -> i16 {
            let off = frame_idx * frame_bytes + c * sample_bytes;
            if is_float {
                let f = f32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
                (f.clamp(-1.0, 1.0) * 32767.0).round() as i16
            } else {
                i16::from_le_bytes([data[off], data[off + 1]])
            }
        };

        let out_frames = if src_freq as u32 == AUDIO_SAMPLE_RATE {
            in_frames
        } else {
            ((in_frames as u64 * AUDIO_SAMPLE_RATE as u64) / (src_freq as u64)).max(1) as usize
        };
        scratch.reserve(out_frames * 2);
        for oi in 0..out_frames {
            let si = if src_freq as u32 == AUDIO_SAMPLE_RATE {
                oi
            } else {
                ((oi * in_frames) / out_frames).min(in_frames - 1)
            };
            let l = read_sample_i16(si, 0);
            let r = if ch >= 2 { read_sample_i16(si, 1) } else { l };
            scratch.push(l);
            scratch.push(r);
        }
        self.write_source(scratch,false);
    }

    pub fn mark_stopped(&self) {
        let hdr = self.header();
        hdr.state.store(STATE_IDLE, Ordering::Release);
        hdr.heartbeat_ms.store(0, Ordering::Release);
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioSmoothState {
    pub cursor: u64,
    pub primed: bool,
    pub last_lr: [i16; 2],
    pub underruns: u64,
    pub resyncs: u64,
}

fn fill_smooth_decay(last_lr: &mut [i16; 2], dst: &mut [i16]) {
    let frames = dst.len() / 2;
    let mut l = last_lr[0] as i32;
    let mut r = last_lr[1] as i32;
    for i in 0..frames {
        l = (l * 31) / 32;
        r = (r * 31) / 32;
        dst[i * 2] = l as i16;
        dst[i * 2 + 1] = r as i16;
    }
    *last_lr = [l as i16, r as i16];
}

pub struct ShmAudioReader {
    map: ShmMapping,
}

impl ShmAudioReader {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(AUDIO_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, AUDIO_SHM_TOTAL_BYTES)?;
        Ok(Self { map })
    }

    #[inline]
    fn header(&self) -> &AudioShmHeader {
        unsafe { &*(self.map.base() as *const AudioShmHeader) }
    }

    /// Marks whether the DirectShow Capture Card audio pin (`Pin 1`) should output pure silence
    /// because audio is being routed directly to a dedicated virtual microphone (`Micro Máy 1`).
    /// Uses a heartbeat tick so an unexpected app exit cannot leave `Pin 1` permanently muted.
    pub fn set_vcam_pin_muted(&self, muted: bool) {
        let val = if muted { now_tick_ms().max(1) } else { 0 };
        self.header().vcam_mute_hb_ms.store(val, Ordering::Release);
    }

    pub fn is_vcam_pin_muted(&self) -> bool {
        let hb = self.header().vcam_mute_hb_ms.load(Ordering::Acquire);
        hb != 0 && now_tick_ms().saturating_sub(hb) <= VCAM_MUTE_TIMEOUT_MS
    }

    fn copy_ring_frames(&self, start_cursor: u64, out_stereo_i16: &mut [i16], frames: usize) {
        let ring_base = unsafe { self.map.base().add(HEADER_BYTES) as *const i16 };
        let mut dst_off = 0usize;
        let mut rem = frames;
        let mut cur = start_cursor;
        while rem > 0 {
            let ring_idx = (cur as usize) % AUDIO_RING_FRAMES;
            let chunk_frames = rem.min(AUDIO_RING_FRAMES - ring_idx);
            unsafe {
                copy_nonoverlapping(
                    ring_base.add(ring_idx * 2),
                    out_stereo_i16.as_mut_ptr().add(dst_off * 2),
                    chunk_frames * 2,
                );
            }
            dst_off += chunk_frames;
            cur += chunk_frames as u64;
            rem -= chunk_frames;
        }
    }

    /// Reads `out_stereo_i16.len() / 2` stereo frames using prime hysteresis (~20ms cushion),
    /// exponential fade concealment on underrun, and re-priming recovery so audio never clicks or oscillates.
    /// Returns `(is_live, avail_frames_after_read)`.
    pub fn read_s16_stereo_smooth(
        &self,
        st: &mut AudioSmoothState,
        out_stereo_i16: &mut [i16],
    ) -> (bool, usize) {
        let frames_needed = out_stereo_i16.len() / 2;
        if frames_needed == 0 {
            return (false, 0);
        }
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != AUDIO_MAGIC {
            fill_smooth_decay(&mut st.last_lr, out_stereo_i16);
            st.primed = false;
            st.cursor = 0;
            return (false, 0);
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let write_pos = hdr.write_frame_pos.load(Ordering::Acquire);
        let now = now_tick_ms();
        if state != STATE_STREAMING
            || write_pos == 0
            || hb == 0
            || now.saturating_sub(hb) > TELEMETRY_TIMEOUT_MS
        {
            fill_smooth_decay(&mut st.last_lr, out_stereo_i16);
            st.primed = false;
            st.cursor = 0;
            return (false, 0);
        }

        fence(Ordering::Acquire);
        let target_cushion = (frames_needed + 960).min(AUDIO_RING_FRAMES / 2) as u64;
        let prime_threshold = (frames_needed + 720).min(AUDIO_RING_FRAMES / 2) as u64;
        let max_lag = (frames_needed * 3 + 2_400)
            .clamp(target_cushion as usize + 480, AUDIO_RING_FRAMES - 960) as u64;

        if st.cursor == 0 || st.cursor > write_pos || write_pos.saturating_sub(st.cursor) > max_lag
        {
            if st.cursor != 0 && write_pos.saturating_sub(st.cursor) > max_lag {
                st.resyncs = st.resyncs.saturating_add(1);
            }
            st.cursor = write_pos.saturating_sub(target_cushion);
            st.primed = write_pos.saturating_sub(st.cursor) >= prime_threshold;
        }

        let avail = (write_pos - st.cursor) as usize;
        if !st.primed {
            if avail < prime_threshold as usize {
                fill_smooth_decay(&mut st.last_lr, out_stereo_i16);
                return (true, avail);
            }
            st.primed = true;
        }

        if avail >= frames_needed {
            self.copy_ring_frames(st.cursor, out_stereo_i16, frames_needed);
            st.cursor += frames_needed as u64;
            let last_idx = (frames_needed - 1) * 2;
            st.last_lr = [out_stereo_i16[last_idx], out_stereo_i16[last_idx + 1]];
            (true, avail - frames_needed)
        } else {
            if avail > 0 {
                self.copy_ring_frames(st.cursor, &mut out_stereo_i16[..avail * 2], avail);
                let last_idx = (avail - 1) * 2;
                st.last_lr = [out_stereo_i16[last_idx], out_stereo_i16[last_idx + 1]];
            }
            fill_smooth_decay(&mut st.last_lr, &mut out_stereo_i16[avail * 2..]);
            st.cursor += avail as u64;
            st.underruns = st.underruns.saturating_add(1);
            st.primed = false;
            (true, 0)
        }
    }

    /// Reads exact `out_stereo_i16.len() / 2` stereo frames into `out_stereo_i16` without mutating
    /// shared header state (multi-reader safe). Pads remainder or inactive periods with 0 silence.
    pub fn read_s16_stereo(&self, read_cursor: &mut u64, out_stereo_i16: &mut [i16]) -> bool {
        let frames_needed = out_stereo_i16.len() / 2;
        if frames_needed == 0 {
            return false;
        }
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != AUDIO_MAGIC {
            out_stereo_i16.fill(0);
            return false;
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let write_pos = hdr.write_frame_pos.load(Ordering::Acquire);
        let now = now_tick_ms();
        if state != STATE_STREAMING
            || write_pos == 0
            || hb == 0
            || now.saturating_sub(hb) > TELEMETRY_TIMEOUT_MS
        {
            out_stereo_i16.fill(0);
            return false;
        }

        fence(Ordering::Acquire);
        let target_cushion = (frames_needed + 960).min(AUDIO_RING_FRAMES / 2) as u64;
        let max_lag = (frames_needed * 3 + 2_400)
            .clamp(target_cushion as usize + 480, AUDIO_RING_FRAMES - 960) as u64;
        if *read_cursor == 0
            || *read_cursor > write_pos
            || write_pos.saturating_sub(*read_cursor) > max_lag
        {
            *read_cursor = write_pos.saturating_sub(target_cushion);
        }

        let avail = (write_pos - *read_cursor) as usize;
        let take = avail.min(frames_needed);
        let pad_frames = frames_needed - take;
        if pad_frames > 0 {
            out_stereo_i16[..pad_frames * 2].fill(0);
        }
        if take > 0 {
            self.copy_ring_frames(*read_cursor, &mut out_stereo_i16[pad_frames * 2..], take);
        }

        if take < frames_needed {
            *read_cursor = write_pos.saturating_sub((frames_needed + 720).min(write_pos as usize) as u64);
        } else {
            *read_cursor += take as u64;
        }
        true
    }

    /// Reads `out_stereo_i16.len() / 2` stereo frames only if that many frames are available
    /// in the 48kHz ring. Returns `false` if waiting on producer or inactive.
    pub fn try_read_exact_s16_stereo(
        &self,
        read_cursor: &mut u64,
        out_stereo_i16: &mut [i16],
    ) -> bool {
        let frames_needed = out_stereo_i16.len() / 2;
        if frames_needed == 0 {
            return false;
        }
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != AUDIO_MAGIC {
            return false;
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        let write_pos = hdr.write_frame_pos.load(Ordering::Acquire);
        let now = now_tick_ms();
        if state != STATE_STREAMING
            || write_pos == 0
            || hb == 0
            || now.saturating_sub(hb) > TELEMETRY_TIMEOUT_MS
        {
            return false;
        }

        fence(Ordering::Acquire);
        // Allow up to ~1.19s backlog (keeping 8192-frame wrap safety margin) so recorder stalls never drop live audio.
        let max_lag = (AUDIO_RING_FRAMES - 8_192) as u64;
        if *read_cursor == 0 || *read_cursor > write_pos || write_pos.saturating_sub(*read_cursor) > max_lag {
            *read_cursor = write_pos.saturating_sub(frames_needed as u64);
        }
        let avail = (write_pos - *read_cursor) as usize;
        if avail < frames_needed {
            return false;
        }
        let ring_base = unsafe { self.map.base().add(HEADER_BYTES) as *const i16 };
        let mut dst_off = 0usize;
        let mut rem = frames_needed;
        let mut cur = *read_cursor;
        while rem > 0 {
            let ring_idx = (cur as usize) % AUDIO_RING_FRAMES;
            let chunk_frames = rem.min(AUDIO_RING_FRAMES - ring_idx);
            unsafe {
                copy_nonoverlapping(
                    ring_base.add(ring_idx * 2),
                    out_stereo_i16.as_mut_ptr().add(dst_off * 2),
                    chunk_frames * 2,
                );
            }
            dst_off += chunk_frames;
            cur += chunk_frames as u64;
            rem -= chunk_frames;
        }
        *read_cursor += frames_needed as u64;
        true
    }
}

#[repr(C)]
struct PacketShmHeader {
    magic: AtomicU32,
    state: AtomicU32,
    heartbeat_ms: AtomicU64,
    session_id: AtomicU64,
    write_byte_pos: AtomicU64,
    latest_rec_byte_pos: AtomicU64,
    write_pkt_seq: AtomicU64,
    codec_id: AtomicU32,
    reserved: u32,
}

const _: () = assert!(size_of::<PacketShmHeader>() <= HEADER_BYTES);

#[repr(C)]
#[derive(Clone, Copy)]
struct PacketRecordHdr {
    tag: u32,
    codec: u32,
    ts_us: u64,
    payload_len: u32,
    seq_lo: u32,
}

const _: () = assert!(size_of::<PacketRecordHdr>() == 24);

#[derive(Default, Clone, Debug)]
pub struct PacketReadCursor {
    pub session_id: u64,
    pub byte_pos: u64,
    pub initialized: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct CompressedPacketMeta {
    pub codec: u32,
    pub ts_us: u64,
    pub seq_lo: u32,
    pub session_id: u64,
}

pub struct ShmPacketWriter {
    map: ShmMapping,
}

impl ShmPacketWriter {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(PACKET_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, PACKET_SHM_TOTAL_BYTES)?;
        let writer = Self { map };
        writer.init_if_needed();
        Ok(writer)
    }

    #[inline]
    fn header(&self) -> &PacketShmHeader {
        unsafe { &*(self.map.base() as *const PacketShmHeader) }
    }

    fn init_if_needed(&self) {
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != PACKET_MAGIC {
            hdr.state.store(STATE_IDLE, Ordering::Release);
            hdr.heartbeat_ms.store(0, Ordering::Release);
            hdr.session_id.store(0, Ordering::Release);
            hdr.write_byte_pos.store(0, Ordering::Release);
            hdr.latest_rec_byte_pos.store(0, Ordering::Release);
            hdr.write_pkt_seq.store(0, Ordering::Release);
            hdr.codec_id.store(0, Ordering::Release);
            fence(Ordering::Release);
            hdr.magic.store(PACKET_MAGIC, Ordering::Release);
        }
    }

    pub fn write_packet(&self, codec: u32, ts_us: u64, payload: &[u8]) -> bool {
        if payload.is_empty() || payload.len() > MAX_COMPRESSED_PACKET_BYTES {
            return false;
        }
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != PACKET_MAGIC {
            self.init_if_needed();
        }
        if hdr.state.load(Ordering::Acquire) != STATE_STREAMING {
            let sid = unix_now_ms().max(1);
            hdr.session_id.store(sid, Ordering::Release);
        }

        let aligned_len = (payload.len() + 7) & !7;
        let rec_bytes = size_of::<PacketRecordHdr>() + aligned_len;
        let mut cur_pos = hdr.write_byte_pos.load(Ordering::Relaxed);
        let mut ring_off = (cur_pos as usize) & (PACKET_RING_BYTES - 1);
        let ring_base = unsafe { self.map.base().add(HEADER_BYTES) };

        if ring_off + rec_bytes > PACKET_RING_BYTES {
            let tail = PACKET_RING_BYTES - ring_off;
            if tail >= size_of::<PacketRecordHdr>() {
                let wrap_hdr = PacketRecordHdr {
                    tag: PKT_REC_WRAP,
                    codec: 0,
                    ts_us: 0,
                    payload_len: 0,
                    seq_lo: 0,
                };
                unsafe {
                    copy_nonoverlapping(
                        &wrap_hdr as *const PacketRecordHdr as *const u8,
                        ring_base.add(ring_off),
                        size_of::<PacketRecordHdr>(),
                    );
                }
            }
            cur_pos += tail as u64;
            ring_off = 0;
        }

        let seq_next = hdr.write_pkt_seq.load(Ordering::Relaxed).wrapping_add(1);
        let rec_hdr = PacketRecordHdr {
            tag: PKT_REC_DATA,
            codec,
            ts_us,
            payload_len: payload.len() as u32,
            seq_lo: seq_next as u32,
        };
        unsafe {
            copy_nonoverlapping(
                &rec_hdr as *const PacketRecordHdr as *const u8,
                ring_base.add(ring_off),
                size_of::<PacketRecordHdr>(),
            );
            copy_nonoverlapping(
                payload.as_ptr(),
                ring_base.add(ring_off + size_of::<PacketRecordHdr>()),
                payload.len(),
            );
        }

        fence(Ordering::Release);
        hdr.latest_rec_byte_pos.store(cur_pos, Ordering::Release);
        hdr.write_byte_pos.store(cur_pos + rec_bytes as u64, Ordering::Release);
        hdr.codec_id.store(codec, Ordering::Relaxed);
        hdr.write_pkt_seq.store(seq_next, Ordering::Release);
        hdr.heartbeat_ms.store(now_tick_ms(), Ordering::Release);
        hdr.state.store(STATE_STREAMING, Ordering::Release);
        true
    }

    pub fn mark_stopped(&self) {
        let hdr = self.header();
        hdr.state.store(STATE_IDLE, Ordering::Release);
        hdr.heartbeat_ms.store(0, Ordering::Release);
    }
}

pub struct ShmPacketReader {
    map: ShmMapping,
}

impl ShmPacketReader {
    pub fn open_default() -> Result<Self, String> {
        let name = default_object_name(PACKET_SHM_NAME);
        Self::open_named(&name)
    }

    pub fn open_named(name: &str) -> Result<Self, String> {
        let map = ShmMapping::open_or_create(name, PACKET_SHM_TOTAL_BYTES)?;
        Ok(Self { map })
    }

    #[inline]
    fn header(&self) -> &PacketShmHeader {
        unsafe { &*(self.map.base() as *const PacketShmHeader) }
    }

    pub fn is_active(&self) -> bool {
        let hdr = self.header();
        if hdr.magic.load(Ordering::Acquire) != PACKET_MAGIC {
            return false;
        }
        let state = hdr.state.load(Ordering::Acquire);
        let hb = hdr.heartbeat_ms.load(Ordering::Acquire);
        state == STATE_STREAMING
            && hb != 0
            && now_tick_ms().saturating_sub(hb) <= PACKET_HEARTBEAT_TIMEOUT_MS
    }

    pub fn read_next(
        &self,
        cursor: &mut PacketReadCursor,
        out_payload: &mut Vec<u8>,
    ) -> Option<CompressedPacketMeta> {
        if !self.is_active() {
            return None;
        }
        let hdr = self.header();
        let write_pos = hdr.write_byte_pos.load(Ordering::Acquire);
        if write_pos == 0 {
            return None;
        }
        let hdr_session = hdr.session_id.load(Ordering::Acquire);
        let lag_cap = (PACKET_RING_BYTES.saturating_sub(MAX_COMPRESSED_PACKET_BYTES + 2 * 1024 * 1024)) as u64;
        if !cursor.initialized
            || cursor.session_id != hdr_session
            || cursor.byte_pos > write_pos
            || write_pos.saturating_sub(cursor.byte_pos) > lag_cap
        {
            cursor.session_id = hdr_session;
            cursor.byte_pos = hdr.latest_rec_byte_pos.load(Ordering::Acquire);
            cursor.initialized = true;
        }

        let ring_base = unsafe { self.map.base().add(HEADER_BYTES) };
        for _ in 0..3 {
            let cur_write_pos = hdr.write_byte_pos.load(Ordering::Acquire);
            if cursor.byte_pos >= cur_write_pos {
                return None;
            }
            if cur_write_pos.saturating_sub(cursor.byte_pos) > lag_cap {
                cursor.byte_pos = hdr.latest_rec_byte_pos.load(Ordering::Acquire);
                continue;
            }
            let start_pos = cursor.byte_pos;
            let ring_off = (start_pos as usize) & (PACKET_RING_BYTES - 1);
            let rem_in_ring = PACKET_RING_BYTES - ring_off;
            if rem_in_ring < size_of::<PacketRecordHdr>() {
                cursor.byte_pos += rem_in_ring as u64;
                continue;
            }

            let mut rec_hdr = PacketRecordHdr {
                tag: 0,
                codec: 0,
                ts_us: 0,
                payload_len: 0,
                seq_lo: 0,
            };
            unsafe {
                copy_nonoverlapping(
                    ring_base.add(ring_off),
                    &mut rec_hdr as *mut PacketRecordHdr as *mut u8,
                    size_of::<PacketRecordHdr>(),
                );
            }
            if rec_hdr.tag == PKT_REC_WRAP {
                cursor.byte_pos += rem_in_ring as u64;
                continue;
            }
            if rec_hdr.tag != PKT_REC_DATA {
                cursor.byte_pos = cur_write_pos;
                return None;
            }
            let plen = rec_hdr.payload_len as usize;
            let aligned_len = (plen + 7) & !7;
            if plen == 0
                || plen > MAX_COMPRESSED_PACKET_BYTES
                || ring_off + size_of::<PacketRecordHdr>() + aligned_len > PACKET_RING_BYTES
            {
                cursor.byte_pos = cur_write_pos;
                return None;
            }

            out_payload.resize(plen, 0);
            unsafe {
                copy_nonoverlapping(
                    ring_base.add(ring_off + size_of::<PacketRecordHdr>()),
                    out_payload.as_mut_ptr(),
                    plen,
                );
            }
            fence(Ordering::Acquire);
            let post_write_pos = hdr.write_byte_pos.load(Ordering::Acquire);
            if post_write_pos.saturating_sub(start_pos) > lag_cap
                || hdr.session_id.load(Ordering::Acquire) != hdr_session
            {
                cursor.byte_pos = hdr.latest_rec_byte_pos.load(Ordering::Acquire);
                cursor.session_id = hdr.session_id.load(Ordering::Acquire);
                continue;
            }

            cursor.byte_pos = start_pos + (size_of::<PacketRecordHdr>() + aligned_len) as u64;
            return Some(CompressedPacketMeta {
                codec: rec_hdr.codec,
                ts_us: rec_hdr.ts_us,
                seq_lo: rec_hdr.seq_lo,
                session_id: hdr_session,
            });
        }
        None
    }
}

pub fn mark_all_shm_stopped() {
    if let Ok(v) = ShmVideoWriter::open_default() {
        v.mark_stopped();
    }
    if let Ok(a) = ShmAudioWriter::open_default() {
        a.mark_stopped();
    }
    if let Ok(p) = ShmPacketWriter::open_default() {
        p.mark_stopped();
    }
}

pub fn peek_default_video_telemetry() -> VideoTelemetry {
    match ShmVideoReader::open_default() {
        Ok(r) => r.peek_telemetry(),
        Err(_) => VideoTelemetry::default(),
    }
}

const DIAG_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub fn diag_events_file_path() -> std::path::PathBuf {
    diag_events_file_path_for_slot(profile_slot())
}

/// Diagnostic JSONL path for an explicit profile slot (1 = legacy name,
/// 2/3 = `_p2`/`_p3` suffix). Used by in-proc COM filters that know their slot
/// but do not inherit LANStream's environment.
pub fn diag_events_file_path_for_slot(slot: u8) -> std::path::PathBuf {
    let name = if (2..=MAX_PROFILE_SLOT).contains(&slot) {
        format!("diag_events_p{slot}.jsonl")
    } else {
        "diag_events.jsonl".to_owned()
    };
    std::env::temp_dir().join("LANStream").join(name)
}

pub fn diag_events_prev_file_path() -> std::path::PathBuf {
    diag_events_prev_file_path_for_slot(profile_slot())
}

pub fn diag_events_prev_file_path_for_slot(slot: u8) -> std::path::PathBuf {
    let name = if (2..=MAX_PROFILE_SLOT).contains(&slot) {
        format!("diag_events_p{slot}.prev.jsonl")
    } else {
        "diag_events.prev.jsonl".to_owned()
    };
    std::env::temp_dir().join("LANStream").join(name)
}

pub fn current_host_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown.exe".to_string())
}

pub fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn append_diag_event(
    source: &str,
    level: &str,
    event: &str,
    message: &str,
    details_json: &str,
) {
    let path = diag_events_file_path();
    let prev = diag_events_prev_file_path();
    append_diag_event_to_paths(&path, &prev, source, level, event, message, details_json);
}

/// Appends a diagnostic event to the file owned by an explicit profile slot.
pub fn append_diag_event_for_slot(
    source: &str,
    level: &str,
    event: &str,
    message: &str,
    details_json: &str,
    slot: u8,
) {
    let path = diag_events_file_path_for_slot(slot);
    let prev = diag_events_prev_file_path_for_slot(slot);
    append_diag_event_to_paths(&path, &prev, source, level, event, message, details_json);
}

pub fn append_diag_event_to_paths(
    path: &std::path::Path,
    prev_path: &std::path::Path,
    source: &str,
    level: &str,
    event: &str,
    message: &str,
    details_json: &str,
) {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= DIAG_MAX_FILE_BYTES {
            let _ = std::fs::remove_file(prev_path);
            let _ = std::fs::rename(path, prev_path);
        }
    }
    let trimmed_details = details_json.trim();
    let normalized_details = if trimmed_details.starts_with('{') && trimmed_details.ends_with('}') {
        trimmed_details.to_string()
    } else if trimmed_details.is_empty() {
        "{}".to_string()
    } else {
        format!("{{\"raw\":\"{}\"}}", json_escape_str(trimmed_details))
    };
    let line = format!(
        "{{\"ts_ms\":{},\"pid\":{},\"source\":\"{}\",\"host_process\":\"{}\",\"level\":\"{}\",\"event\":\"{}\",\"message\":\"{}\",\"details\":{}}}\n",
        unix_now_ms(),
        std::process::id(),
        json_escape_str(source),
        json_escape_str(&current_host_exe_name()),
        json_escape_str(level),
        json_escape_str(event),
        json_escape_str(message),
        normalized_details
    );
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_overlay_name(tag: &str) -> String {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("Local\\LANStream_Test_Overlay_{tag}_{}_{}", std::process::id(), n)
    }

    #[test]
    fn webcam_overlay_layout_matches_stream_resolutions() {
        assert_eq!(webcam_overlay_layout(1600, 900), (512, 288, 24));
        assert_eq!(webcam_overlay_layout(1920, 1080), (616, 346, 28));
        assert_eq!(webcam_overlay_layout(2560, 1440), (640, 360, 30));
        assert_eq!(webcam_overlay_layout(3840, 2160), (640, 360, 30));
    }

    #[test]
    fn webcam_overlay_blends_bottom_right_with_alpha_into_nv12() {
        let name = unique_overlay_name("blend");
        let writer = WebcamOverlayWriter::open_named(&name).unwrap();
        let reader = WebcamOverlayReader::open_named(&name).unwrap();
        assert!(!reader.is_active());

        let ow = 8u32;
        let oh = 4u32;
        let pixels = (ow * oh) as usize;
        let y = vec![200u8; pixels];
        let mut uv = vec![0u8; pixels / 2];
        for i in 0..uv.len() {
            uv[i] = if i % 2 == 0 { 100 } else { 150 };
        }
        let alpha = vec![255u8; pixels];
        assert!(unsafe {
            writer.write_nv12_overlay(ow, oh, 2, y.as_ptr(), uv.as_ptr(), alpha.as_ptr())
        });
        assert!(reader.is_active());

        let vw = 32u32;
        let vh = 16u32;
        let mut frame = vec![0u8; (vw * vh * 3 / 2) as usize];
        frame[..(vw * vh) as usize].fill(80);
        frame[(vw * vh) as usize..].fill(128);
        assert!(unsafe { reader.blend_into_nv12(frame.as_mut_ptr(), vw, vh) });
        let x = (vw - ow - 2) as usize;
        let y0 = (vh - oh - 2) as usize;
        assert_eq!(frame[0], 80);
        assert_eq!(frame[y0 * vw as usize + x - 1], 80);
        for row in 0..oh as usize {
            for col in 0..ow as usize {
                assert_eq!(frame[(y0 + row) * vw as usize + x + col], 200);
            }
        }
        let uv_off = (vw * vh) as usize + (y0 / 2) * vw as usize + x;
        assert_eq!(frame[uv_off], 100);
        assert_eq!(frame[uv_off + 1], 150);

        // Fully transparent mask (rounded-corner outside region) leaves the frame untouched.
        let alpha0 = vec![0u8; pixels];
        let y2 = vec![50u8; pixels];
        assert!(unsafe {
            writer.write_nv12_overlay(ow, oh, 2, y2.as_ptr(), uv.as_ptr(), alpha0.as_ptr())
        });
        let mut frame2 = vec![80u8; (vw * vh * 3 / 2) as usize];
        assert!(unsafe { reader.blend_into_nv12(frame2.as_mut_ptr(), vw, vh) });
        assert!(frame2[..(vw * vh) as usize].iter().all(|&v| v == 80));

        // Stopped overlay is ignored completely.
        writer.mark_stopped();
        assert!(!reader.is_active());
        let before = frame2.clone();
        assert!(!unsafe { reader.blend_into_nv12(frame2.as_mut_ptr(), vw, vh) });
        assert_eq!(frame2, before);
    }

    #[test]
    fn shm_video_writer_bakes_active_webcam_overlay_into_published_frames() {
        let overlay_name = unique_overlay_name("writer_overlay");
        let video_name = unique_overlay_name("writer_video");
        let ow = 8u32;
        let oh = 4u32;
        let pixels = (ow * oh) as usize;
        let margin = 2u32;
        let y = vec![180u8; pixels];
        let mut uv = vec![0u8; pixels / 2];
        for i in 0..uv.len() {
            uv[i] = if i % 2 == 0 { 90 } else { 160 };
        }
        let alpha = vec![255u8; pixels];
        let overlay_writer = WebcamOverlayWriter::open_named(&overlay_name).unwrap();
        assert!(unsafe {
            overlay_writer.write_nv12_overlay(ow, oh, margin, y.as_ptr(), uv.as_ptr(), alpha.as_ptr())
        });
        let video_writer =
            ShmVideoWriter::open_named_with_overlay(&video_name, &overlay_name).unwrap();
        let vw = 32u32;
        let vh = 16u32;
        let src_y = vec![80u8; (vw * vh) as usize];
        let src_uv = vec![128u8; (vw * vh / 2) as usize];
        assert!(unsafe {
            video_writer.write_nv12_planes(
                vw,
                vh,
                60,
                src_y.as_ptr(),
                vw as usize,
                src_uv.as_ptr(),
                vw as usize,
            )
        });
        let reader = ShmVideoReader::open_named(&video_name).unwrap();
        let (w, h, _seq, (_, _, frame)) = reader
            .with_latest_nv12(|slice, w, h| (w, h, slice.to_vec()))
            .expect("published frame");
        assert_eq!((w, h), (vw, vh));
        let x = (vw - ow - margin) as usize;
        let y0 = (vh - oh - margin) as usize;
        assert_eq!(frame[0], 80);
        assert_eq!(frame[y0 * vw as usize + x], 180);
        assert_eq!(frame[(y0 + 1) * vw as usize + x + 1], 180);
        let uv_off = (vw * vh) as usize + (y0 / 2) * vw as usize + x;
        assert_eq!(frame[uv_off], 90);
        assert_eq!(frame[uv_off + 1], 160);

        // Once the feed stops, the next published frame is clean again.
        overlay_writer.mark_stopped();
        assert!(unsafe {
            video_writer.write_nv12_planes(
                vw,
                vh,
                60,
                src_y.as_ptr(),
                vw as usize,
                src_uv.as_ptr(),
                vw as usize,
            )
        });
        let clean = reader
            .with_latest_nv12(|slice, _, _| slice.to_vec())
            .expect("second frame")
            .3;
        assert_eq!(clean[y0 * vw as usize + x], 80);
        assert_eq!(clean[uv_off], 128);
    }

    #[test]
    fn camera_reads_each_sequence_once_and_bounds_backlog() {
        let name = format!("Local\\LANStream_Test_Queue_{}", std::process::id());
        let writer = ShmVideoWriter::open_named(&name).unwrap();
        let reader = ShmVideoReader::open_named(&name).unwrap();
        let publish = |v:u8| {
            let y=[v;64];
            let uv=[128;32];
            assert!(unsafe { writer.write_nv12_planes(8,8,60,y.as_ptr(),8,uv.as_ptr(),8) });
        };
        let next=|last| reader.with_next_nv12(last,|data,_,_|data[0]).map(|(_,_,seq,y)|(seq,y));
        publish(1);
        assert_eq!(next(0),Some((1,1)));
        assert_eq!(next(1),None);
        for n in 2..=5 {publish(n);}
        for n in 2..=5 {assert_eq!(next(n-1),Some((n,n as u8)));}
        for n in 6..=14 {publish(n);}
        assert_eq!(next(5),Some((11,11)));
        assert_eq!(next(14),None);
    }

    #[test]
    fn video_shm_handles_stride_and_mark_stopped() {
        let name = format!("Local\\LANStream_Test_Vid_{}", std::process::id());
        let writer = ShmVideoWriter::open_named(&name).unwrap();
        let reader = ShmVideoReader::open_named(&name).unwrap();

        let w = 64u32;
        let h = 32u32;
        let y_stride = 80usize;
        let uv_stride = 96usize;
        let mut y_plane = vec![0u8; h as usize * y_stride];
        let mut uv_plane = vec![0u8; (h as usize / 2) * uv_stride];

        for r in 0..h as usize {
            for c in 0..w as usize {
                y_plane[r * y_stride + c] = ((r + c) & 0xFF) as u8;
            }
            // Put sentinel in padding bytes beyond `w`
            for c in w as usize..y_stride {
                y_plane[r * y_stride + c] = 0xAA;
            }
        }
        for r in 0..(h as usize / 2) {
            for c in 0..w as usize {
                uv_plane[r * uv_stride + c] = if (c & 1) == 0 { 110 } else { 145 };
            }
        }

        assert!(unsafe {
            writer.write_nv12_planes(w, h, 120, y_plane.as_ptr(), y_stride, uv_plane.as_ptr(), uv_stride)
        });

        let tel = reader.peek_telemetry();
        assert!(tel.active);
        assert_eq!(tel.width, 64);
        assert_eq!(tel.height, 32);
        assert_eq!(tel.fps, 120);
        assert_eq!(tel.seq, 1);

        let mut out = Vec::new();
        let (rw, rh, seq) = reader.read_latest_nv12(&mut out).expect("Should read NV12 frame");
        assert_eq!((rw, rh, seq), (64, 32, 1));
        assert_eq!(out.len(), (64 * 32 * 3) / 2);
        assert_eq!(out[0], 0);
        assert_eq!(out[63], 63);
        assert_eq!(out[64], 1); // row 1 col 0, not padding 0xAA!
        assert_eq!(out[64 * 32], 110);
        assert_eq!(out[64 * 32 + 1], 145);

        let zc = reader
            .with_latest_nv12(|slice, zw, zh| {
                assert_eq!((zw, zh), (64, 32));
                assert_eq!(slice.len(), out.len());
                assert_eq!(slice, out.as_slice());
                slice[0]
            })
            .expect("Zero-copy NV12 reader should succeed");
        assert_eq!(zc, (64, 32, 1, 0));

        writer.mark_stopped();
        assert!(!reader.peek_telemetry().active);
        assert!(reader.read_latest_nv12(&mut out).is_none());

        let mut freeze = Vec::new();
        assert!(reader.read_slot_by_seq(seq, 64, 32, &mut freeze));
        assert_eq!(freeze, out);
        assert!(!reader.read_slot_by_seq(seq + 10, 64, 32, &mut freeze));
    }

    #[test]
    fn network_audio_prevents_silent_legacy_overwrite() {
        let name = format!("Local\\LANStream_Priority_{}",std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let other = ShmAudioWriter::open_named(&name).unwrap();
        let mut scratch = Vec::new();
        writer.write_network_audio(&[1500,-1500]);
        other.write_pcm_converted(48000,2,false,&[0;16],&mut scratch);
        assert_eq!(writer.header().write_frame_pos.load(Ordering::Acquire),1);
        writer.header().network_audio_ms.store(0,Ordering::Release);
        other.write_pcm_converted(48000,2,false,&[0;16],&mut scratch);
        assert_eq!(writer.header().write_frame_pos.load(Ordering::Acquire),5);
    }

    #[test]
    fn audio_ring_wraps_cleanly_for_multiple_readers() {
        let name = format!("Local\\LANStream_Test_Aud_{}", std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let r1 = ShmAudioReader::open_named(&name).unwrap();
        let r2 = ShmAudioReader::open_named(&name).unwrap();

        // Advance near 65536 boundary so next write wraps across the end of ring buffer.
        let warmup = vec![123i16; (AUDIO_RING_FRAMES - 200) * 2];
        writer.write_s16_stereo(&warmup);

        let mut batch = Vec::with_capacity(480 * 2);
        for i in 0..480i16 {
            batch.push(i + 1);
            batch.push(-(i + 1));
        }
        writer.write_s16_stereo(&batch);

        let mut c1 = (AUDIO_RING_FRAMES - 200) as u64;
        let mut c2 = (AUDIO_RING_FRAMES - 200) as u64;
        let mut out1 = vec![0i16; 480 * 2];
        let mut out2 = vec![0i16; 480 * 2];
        assert!(r1.read_s16_stereo(&mut c1, &mut out1));
        assert!(r2.read_s16_stereo(&mut c2, &mut out2));
        assert_eq!(out1, batch);
        assert_eq!(out2, batch);

        // Next read after mark_stopped() returns false and zeros buffer.
        writer.mark_stopped();
        assert!(!r1.read_s16_stereo(&mut c1, &mut out1));
        assert!(out1.iter().all(|&s| s == 0));
    }

    #[test]
    fn audio_reader_handles_1024_frame_44k1_chunks_without_dropouts() {
        let name = format!("Local\\LANStream_Test_Aud44k_{}", std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let reader = ShmAudioReader::open_named(&name).unwrap();

        let mut seq_val = 1i16;
        let mut push_ramp = |frames: usize| {
            let mut buf = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                buf.push(seq_val);
                buf.push(-seq_val);
                seq_val = if seq_val >= 30_000 { 1 } else { seq_val + 1 };
            }
            writer.write_s16_stereo(&buf);
        };

        // Pre-fill 2400 stereo frames (~50ms at 48kHz), then read 1115-frame chunks (~23.22ms @ 44.1kHz).
        push_ramp(2400);
        let mut cursor = 0u64;
        let mut out = vec![0i16; 1115 * 2];

        assert!(reader.read_s16_stereo(&mut cursor, &mut out));
        let mut prev_l = out[0];
        assert!(prev_l > 0, "first chunk should start with live audio");
        for pair in out.chunks_exact(2).skip(1) {
            let expected = if prev_l >= 30_000 { 1 } else { prev_l + 1 };
            assert_eq!(pair[0], expected);
            assert_eq!(pair[1], -expected);
            prev_l = expected;
        }

        // Simulate real-time 10ms (480-frame) SDL audio producer pacing vs 23.22ms (1115-frame) reads.
        // Note: target_cushion (1115 + 960 = 2075) keeps >= 960 frames cushion across 960/1440 write beats.
        let mut prod_accum = 0usize;
        for _ in 0..30 {
            prod_accum += 1115;
            while prod_accum >= 480 {
                push_ramp(480);
                prod_accum -= 480;
            }
            assert!(reader.read_s16_stereo(&mut cursor, &mut out));
            for pair in out.chunks_exact(2) {
                let expected = if prev_l >= 30_000 { 1 } else { prev_l + 1 };
                assert_eq!(pair[0], expected, "continuous audio sample without zero dropout");
                assert_eq!(pair[1], -expected);
                prev_l = expected;
            }
        }
    }

    #[test]
    fn diag_events_write_and_escape_cleanly() {
        let dir = std::env::temp_dir().join(format!("lanstream_diag_test_{}", std::process::id()));
        let path = dir.join("diag_events.jsonl");
        let prev = dir.join("diag_events.prev.jsonl");
        let _ = std::fs::remove_dir_all(&dir);

        append_diag_event_to_paths(
            &path,
            &prev,
            "lanstream_test",
            "ERROR",
            "TestEvt",
            "Line \"1\"\nLine 2",
            "{\"hr\":\"0x887A0005\"}",
        );

        let content = std::fs::read_to_string(&path).expect("jsonl created");
        assert!(content.contains("\"source\":\"lanstream_test\""));
        assert!(content.contains("\"level\":\"ERROR\""));
        assert!(content.contains("\"event\":\"TestEvt\""));
        assert!(content.contains("Line \\\"1\\\"\\nLine 2"));
        assert!(content.contains("\"details\":{\"hr\":\"0x887A0005\"}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packet_ring_wraps_across_128mb_and_resyncs_on_overflow() {
        const { assert!(PACKET_RING_BYTES.is_power_of_two()); }
        let name = format!("Local\\LANStream_Test_Pkt128_{}", std::process::id());
        let writer = ShmPacketWriter::open_named(&name).unwrap();
        let reader = ShmPacketReader::open_named(&name).unwrap();

        let p1 = vec![0xAAu8; 10 * 1024 * 1024];
        assert!(writer.write_packet(VIDEO_CODEC_H264, 1000, &p1));

        let mut cursor = PacketReadCursor::default();
        let mut out = Vec::new();
        let meta1 = reader.read_next(&mut cursor, &mut out).expect("should read initial latest pkt");
        assert_eq!(meta1.codec, VIDEO_CODEC_H264);
        assert_eq!(out.len(), p1.len());

        // Write 14 more 10 MiB packets to wrap cleanly across the 128 MiB ring boundary
        for i in 2..=15u64 {
            let mut pkt = vec![i as u8; 10 * 1024 * 1024];
            pkt[0] = 0x55;
            assert!(writer.write_packet(VIDEO_CODEC_HEVC, i * 10_000, &pkt));
        }

        // Reader fell behind -> O(1) resyncs to latest without deadlock
        let meta_last = reader.read_next(&mut cursor, &mut out).expect("should resync after overflow");
        assert_eq!(meta_last.codec, VIDEO_CODEC_HEVC);
        assert_eq!(meta_last.ts_us, 150_000);
        assert_eq!(out[0], 0x55);
        assert_eq!(out[1], 15);

        // Next sequential write follows without resync skip
        assert!(writer.write_packet(VIDEO_CODEC_H264, 160_000, &[0x99; 64]));
        let meta_next = reader.read_next(&mut cursor, &mut out).expect("should read sequential next");
        assert_eq!(meta_next.ts_us, 160_000);
        assert_eq!(out, vec![0x99; 64]);

        writer.mark_stopped();
        assert!(!reader.is_active());
    }

    #[test]
    fn audio_smooth_reader_recovers_cushion_after_underrun_without_sawtooth_dropouts() {
        let name = format!("Local\\LANStream_Test_AudSmooth_{}", std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let reader = ShmAudioReader::open_named(&name).unwrap();

        let mut seq_val = 100i16;
        let mut push = |frames: usize| {
            let mut buf = Vec::with_capacity(frames * 2);
            for _ in 0..frames {
                buf.push(seq_val);
                buf.push(-seq_val);
                seq_val = if seq_val >= 28_000 { 100 } else { seq_val + 1 };
            }
            writer.write_s16_stereo(&buf);
        };

        // Initial ~45ms fill so first read succeeds cleanly with 20ms cushion
        push(2_200);
        let mut st = AudioSmoothState::default();
        let mut out = vec![0i16; 1_024 * 2];

        let (live, avail_after) = reader.read_s16_stereo_smooth(&mut st, &mut out);
        assert!(live);
        assert!(st.primed);
        assert!(avail_after >= 900);

        // Drain until forced underrun occurs
        for _ in 0..6 {
            let _ = reader.read_s16_stereo_smooth(&mut st, &mut out);
        }
        assert!(st.underruns >= 1, "expected at least 1 underrun on starvation");
        assert!(!st.primed, "underrun must drop primed so cushion recovers cleanly");

        // Next small push (< prime_threshold) waits silently with smooth decay, not sawtooth oscillation
        push(480);
        let (live_wait, _) = reader.read_s16_stereo_smooth(&mut st, &mut out);
        assert!(live_wait);
        assert!(!st.primed);

        // Refill cushion -> re-primes and streams continuously again without incrementing underruns
        push(1_600);
        let underruns_before = st.underruns;
        let (live_ok, avail_ok) = reader.read_s16_stereo_smooth(&mut st, &mut out);
        assert!(live_ok);
        assert!(st.primed);
        assert!(avail_ok >= 900);
        assert_eq!(st.underruns, underruns_before);
    }

    #[test]
    fn frame_ready_event_signals_and_auto_resets() {
        let name = format!("Local\\LANStream_Test_Evt_{}", std::process::id());
        let tx = FrameReadyEvent::open_or_create_named(&name).unwrap();
        let rx = FrameReadyEvent::open_or_create_named(&name).unwrap();

        assert!(!rx.wait_ms(0), "initially non-signaled");
        tx.signal();
        assert!(rx.wait_ms(100), "signal must wake consumer immediately");
        assert!(!rx.wait_ms(0), "auto-reset event must reset after wake");
    }

    #[test]
    fn try_read_exact_preserves_300ms_backlog_and_resyncs_past_ring_limit() {
        let name = format!("Local\\LANStream_Test_AudExact_{}", std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let reader = ShmAudioReader::open_named(&name).unwrap();

        let total_frames = 14_400usize; // 300ms @ 48kHz (> old 4800-frame drop cliff)
        let mut buf = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let v = (i % 20_000) as i16 + 1;
            buf.push(v);
            buf.push(-v);
        }
        writer.write_s16_stereo(&buf);

        let mut cursor = 1u64;
        let mut out = vec![0i16; 1_024 * 2];
        assert!(reader.try_read_exact_s16_stereo(&mut cursor, &mut out));
        // Cursor starts at 1, not jumped forward to total_frames - 1024.
        assert_eq!(cursor, 1 + 1_024);
        assert_eq!(out[0], 2);
        assert_eq!(out[1], -2);

        // Advance well past the ring safety cap -> must resync cleanly to tail.
        let overflow = vec![7i16; (AUDIO_RING_FRAMES - 4_096) * 2];
        writer.write_s16_stereo(&overflow);
        assert!(reader.try_read_exact_s16_stereo(&mut cursor, &mut out));
        assert_eq!(out[0], 7);
        assert_eq!(cursor, (total_frames + AUDIO_RING_FRAMES - 4_096) as u64);
    }

    #[test]
    fn vcam_pin_mute_heartbeat_toggles_without_clearing_audio_ring() {
        let name = format!("Local\\LANStream_Test_AudMute_{}", std::process::id());
        let writer = ShmAudioWriter::open_named(&name).unwrap();
        let reader = ShmAudioReader::open_named(&name).unwrap();

        assert!(!reader.is_vcam_pin_muted());
        reader.set_vcam_pin_muted(true);
        assert!(reader.is_vcam_pin_muted());

        // Re-opening writer after mute flag is already set must preserve the mute heartbeat.
        let writer2 = ShmAudioWriter::open_named(&name).unwrap();
        let pcm = vec![1234i16; 960 * 2];
        writer2.write_s16_stereo(&pcm);
        assert!(reader.is_vcam_pin_muted());

        let mut cur = 0u64;
        let mut out = vec![0i16; 480 * 2];
        assert!(reader.read_s16_stereo(&mut cur, &mut out));
        assert_eq!(out[0], 1234);

        reader.set_vcam_pin_muted(false);
        assert!(!reader.is_vcam_pin_muted());
        writer.mark_stopped();
    }

    #[test]
    fn profile_scoped_kernel_names_keep_legacy_and_isolate_slots_two_and_three() {
        assert_eq!(profile_scoped_name(VIDEO_SHM_NAME, 0), VIDEO_SHM_NAME);
        assert_eq!(profile_scoped_name(VIDEO_SHM_NAME, 1), VIDEO_SHM_NAME);
        assert_eq!(
            profile_scoped_name(VIDEO_SHM_NAME, 2),
            "Local\\LANStream_VCam_Video_v2_p2"
        );
        assert_eq!(
            profile_scoped_name(VIDEO_SHM_NAME, 3),
            "Local\\LANStream_VCam_Video_v2_p3"
        );
        assert_ne!(
            profile_scoped_name(AUDIO_SHM_NAME, 2),
            profile_scoped_name(AUDIO_SHM_NAME, 3)
        );
        assert_eq!(
            profile_scoped_name(VIDEO_FRAME_EVENT_NAME, 2),
            "Local\\LANStream_VCam_FrameReady_v1_p2"
        );
        assert_eq!(
            profile_scoped_name(PACKET_SHM_NAME, 3),
            "Local\\LANStream_VCam_Packet_v2_p3"
        );
        assert_eq!(profile_scoped_name(VIDEO_SHM_NAME, 99), VIDEO_SHM_NAME);
    }

    #[test]
    fn diagnostic_paths_follow_profile_slot_without_global_state() {
        let legacy = diag_events_file_path_for_slot(1);
        assert_eq!(legacy, diag_events_file_path_for_slot(0));
        assert_eq!(legacy.file_name().unwrap(), "diag_events.jsonl");
        let p2 = diag_events_file_path_for_slot(2);
        let p3 = diag_events_file_path_for_slot(3);
        assert_eq!(p2.file_name().unwrap(), "diag_events_p2.jsonl");
        assert_eq!(p3.file_name().unwrap(), "diag_events_p3.jsonl");
        assert_eq!(
            diag_events_prev_file_path_for_slot(2).file_name().unwrap(),
            "diag_events_p2.prev.jsonl"
        );
        assert_ne!(p2, p3);
        assert_ne!(p2, legacy);
    }

    /// Manual integration probe: feeds synthetic NV12 frames through the same
    /// profile-scoped writer path used by the Moonlight tap, so a running
    /// LANStream P2/P3 and its virtual camera can be verified without a second
    /// physical source PC. Requires `LANSTREAM_PROBE_SLOT=2|3` and optional
    /// `LANSTREAM_PROBE_SECS` (default 8). Not part of the normal test run.
    #[test]
    #[ignore]
    fn synthetic_profile_feed_probe() {
        let slot: u8 = std::env::var("LANSTREAM_PROBE_SLOT")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|s| (2..=MAX_PROFILE_SLOT).contains(s))
            .expect("set LANSTREAM_PROBE_SLOT=2 or 3");
        let secs: u64 = std::env::var("LANSTREAM_PROBE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8)
            .clamp(1, 60);
        set_profile_slot(slot);
        let writer = ShmVideoWriter::open_default().expect("open scoped video SHM");
        let (w, h, fps) = (1600u32, 900u32, 60u32);
        let y: Vec<u8> = (0..(w * h) as usize)
            .map(|i| {
                let x = i % w as usize;
                let row = i / w as usize;
                (48 + ((x * 90) / w as usize) + ((row * 60) / h as usize)).min(200) as u8
            })
            .collect();
        let uv = vec![128u8; (w * h / 2) as usize];
        let total = (fps as u64) * secs;
        println!(
            "feed slot {slot} name {} for {secs}s ({total} frames)",
            profile_scoped_name(VIDEO_SHM_NAME, slot)
        );
        for _ in 0..total {
            let ok = unsafe {
                writer.write_nv12_planes(w, h, fps, y.as_ptr(), w as usize, uv.as_ptr(), w as usize)
            };
            assert!(ok, "write_nv12_planes failed");
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        writer.mark_stopped();
        set_profile_slot(0);
        println!("synthetic feed stopped");
    }

    /// Manual integration probe for the audio side of a scoped profile. Writes a
    /// steady 440 Hz stereo tone into the profile's `Audio_v1_pN` ring so a live
    /// LANStream P2/P3 window (mic bridge) should show a non-zero dB reading.
    /// Run with `LANSTREAM_PROBE_SLOT=2|3` and optional `LANSTREAM_PROBE_SECS`.
    #[test]
    #[ignore]
    fn synthetic_profile_audio_probe() {
        let slot: u8 = std::env::var("LANSTREAM_PROBE_SLOT")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|s| (2..=MAX_PROFILE_SLOT).contains(s))
            .expect("set LANSTREAM_PROBE_SLOT=2 or 3");
        let secs: u64 = std::env::var("LANSTREAM_PROBE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8)
            .clamp(1, 60);
        set_profile_slot(slot);
        let writer = ShmAudioWriter::open_default().expect("open scoped audio SHM");
        let frames = 960usize; // 20 ms at 48 kHz
        let total = (secs * 50) as usize;
        let mut pcm = vec![0i16; frames * 2];
        println!(
            "audio feed slot {slot} name {} for {secs}s",
            profile_scoped_name(AUDIO_SHM_NAME, slot)
        );
        for chunk in 0..total {
            for i in 0..frames {
                let t = ((chunk * frames + i) as f32) / (AUDIO_SAMPLE_RATE as f32);
                let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                pcm[i * 2] = sample;
                pcm[i * 2 + 1] = sample;
            }
            writer.write_s16_stereo(&pcm);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        writer.mark_stopped();
        set_profile_slot(0);
        println!("synthetic audio stopped");
    }
}
