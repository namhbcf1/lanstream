//! Native Rust GPU screen capture + Media Foundation hardware video encoder
//! for the certificate-free LANStream direct video channel (zero Sunshine, zero FFmpeg).
//!
//! Capture pipeline:
//!   1. Primary: DXGI Desktop Duplication (`IDXGIOutputDuplication`) on the adapter
//!      that owns the target display + D3D11 GPU Video Processor (`VideoProcessorBlt`)
//!      for hardware scaling and BGRA -> NV12 conversion.
//!   2. Fallback within DXGI: D3D11 staging copy of BGRA + BT.709 CPU BGRA -> NV12.
//!   3. Fallback when DXGI is unavailable (headless/UAC/RDP): GDI `BitBlt` + BT.709.
//!
//! Encoder pipeline:
//!   1. Hardware Media Foundation Transform (`MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE`:
//!      automatically selects Intel QSV, NVIDIA NVENC, or AMD AMF MFT).
//!   2. Software Media Foundation Transform fallback (Microsoft H.264/HEVC encoder).
//!   Handles both Sync and Async MFTs (`MF_TRANSFORM_ASYNC_UNLOCK` + event loop),
//!   configures low-latency CBR with zero B-frames via `ICodecAPI`, supports on-demand
//!   IDR keyframes (`request_keyframe()`), and caches SPS/PPS(/VPS) so every IDR AU
//!   is self-contained.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{copy_nonoverlapping, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTPUT_DESC,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, SRCCOPY,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_EVENT_TYPE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFT_ENUM_ADAPTER_LUID,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows_core::VARIANT;

use crate::direct::{DirectPublisher, VideoAu, CODEC_H264, CODEC_HEVC};

const MF_API_VERSION: u32 = 0x0002_0070;

/// Encoder profile selected for the sender.
#[derive(Clone, Debug)]
pub struct DirectEncoderOpts {
    pub display_name: String,
    pub encoder_gpu: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// `"h264"` or `"hevc"`.
    pub codec: &'static str,
    pub prefer_hardware: bool,
}

impl Default for DirectEncoderOpts {
    fn default() -> Self {
        Self {
            display_name: String::new(),
            encoder_gpu: String::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            codec: "h264",
            prefer_hardware: true,
        }
    }
}

pub struct DirectEncoder {
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    target_bitrate_kbps: Arc<AtomicU32>,
    frames_encoded: Arc<AtomicU64>,
    encode_us: Arc<AtomicU64>,
    measured_fps_x10: Arc<AtomicU32>,
    display_rect: Arc<Mutex<(i32, i32, i32, i32)>>,
    gpu_zero_copy: Arc<AtomicBool>,
    actual_codec: Arc<AtomicU8>,
    encoder_name: Arc<Mutex<String>>,
    width: u32,
    height: u32,
    fps: u32,
    join: Option<JoinHandle<()>>,
}

impl DirectEncoder {
    #[allow(dead_code)]
    pub fn start_with_publisher(
        opts: &DirectEncoderOpts,
        publisher: DirectPublisher,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_controls(
            opts,
            publisher,
            Arc::new(AtomicBool::new(true)),
            None,
            on_log,
        )
    }

    #[allow(dead_code)]
    pub fn start_with_keyframe_flag(
        opts: &DirectEncoderOpts,
        publisher: DirectPublisher,
        force_keyframe: Arc<AtomicBool>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_controls(opts, publisher, force_keyframe, None, on_log)
    }

    pub fn start_with_controls(
        opts: &DirectEncoderOpts,
        publisher: DirectPublisher,
        force_keyframe: Arc<AtomicBool>,
        congestion_counter: Option<Arc<AtomicU64>>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let mut opts = opts.clone();
        opts.width = (opts.width.max(64)) & !1;
        opts.height = (opts.height.max(64)) & !1;
        opts.fps = opts.fps.clamp(1, 240);
        opts.bitrate_kbps = opts.bitrate_kbps.max(500);

        let running = Arc::new(AtomicBool::new(true));
        let target_bitrate_kbps = Arc::new(AtomicU32::new(opts.bitrate_kbps));
        let frames_encoded = Arc::new(AtomicU64::new(0));
        let encode_us = Arc::new(AtomicU64::new(0));
        let measured_fps_x10 = Arc::new(AtomicU32::new(0));
        let display_rect = Arc::new(Mutex::new((0, 0, opts.width as i32, opts.height as i32)));
        let gpu_zero_copy = Arc::new(AtomicBool::new(false));
        let actual_codec = Arc::new(AtomicU8::new(if opts.codec.eq_ignore_ascii_case("hevc") {
            CODEC_HEVC
        } else {
            CODEC_H264
        }));
        let encoder_name = Arc::new(Mutex::new("mf-init".to_owned()));
        let width = opts.width;
        let height = opts.height;
        let fps = opts.fps;

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<String, String>>(1);

        let run_flag = Arc::clone(&running);
        let kf_flag = Arc::clone(&force_keyframe);
        let br_flag = Arc::clone(&target_bitrate_kbps);
        let frames_flag = Arc::clone(&frames_encoded);
        let enc_us_flag = Arc::clone(&encode_us);
        let fps_x10_flag = Arc::clone(&measured_fps_x10);
        let drect_slot = Arc::clone(&display_rect);
        let zc_flag = Arc::clone(&gpu_zero_copy);
        let codec_flag = Arc::clone(&actual_codec);
        let name_slot = Arc::clone(&encoder_name);
        let join = thread::Builder::new()
            .name("lanstream-direct-enc".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    encoder_thread(
                        opts,
                        publisher,
                        run_flag,
                        kf_flag,
                        br_flag,
                        frames_flag,
                        enc_us_flag,
                        fps_x10_flag,
                        drect_slot,
                        zc_flag,
                        codec_flag,
                        congestion_counter,
                        name_slot,
                        ready_tx,
                        on_log,
                    );
                }));
            })
            .map_err(|e| format!("Không tạo được luồng mã hoá video: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(name)) => {
                if let Ok(mut g) = encoder_name.lock() {
                    *g = name;
                }
                Ok(Self {
                    running,
                    force_keyframe,
                    target_bitrate_kbps,
                    frames_encoded,
                    encode_us,
                    measured_fps_x10,
                    display_rect,
                    gpu_zero_copy,
                    actual_codec,
                    encoder_name,
                    width,
                    height,
                    fps,
                    join: Some(join),
                })
            }
            Ok(Err(e)) => {
                running.store(false, Ordering::Release);
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                let _ = join.join();
                Err("Khởi tạo bộ mã hoá video Media Foundation quá thời gian chờ.".to_owned())
            }
        }
    }

    pub fn is_gpu_zero_copy(&self) -> bool {
        self.gpu_zero_copy.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn encode_us(&self) -> u64 {
        self.encode_us.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn measured_fps(&self) -> f64 {
        self.measured_fps_x10.load(Ordering::Relaxed) as f64 / 10.0
    }

    pub fn display_rect(&self) -> (i32, i32, i32, i32) {
        self.display_rect
            .lock()
            .map(|g| *g)
            .unwrap_or((0, 0, self.width as i32, self.height as i32))
    }

    #[allow(dead_code)]
    pub fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn keyframe_trigger(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.force_keyframe)
    }

    pub fn encoder_name(&self) -> String {
        self.encoder_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "mf".to_owned())
    }

    #[allow(dead_code)]
    pub fn set_bitrate_kbps(&self, kbps: u32) {
        self.target_bitrate_kbps
            .store(kbps.max(500), Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn frames_encoded(&self) -> u64 {
        self.frames_encoded.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[allow(dead_code)]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[allow(dead_code)]
    pub fn fps(&self) -> u32 {
        self.fps
    }

    #[allow(dead_code)]
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn codec_label(&self) -> &'static str {
        if self.actual_codec.load(Ordering::Acquire) == CODEC_HEVC {
            "HEVC"
        } else {
            "H.264"
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.join.take() {
            let deadline = Instant::now() + Duration::from_millis(2_500);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for DirectEncoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// ---------- BT.709 CPU BGRA -> NV12 conversion (fallback path) ----------

pub fn bgra_to_nv12_bt709(
    src_bgra: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_nv12: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    let dst_w = dst_w & !1;
    let dst_h = dst_h & !1;
    if dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 {
        return;
    }
    let y_size = dst_w * dst_h;
    if dst_nv12.len() < y_size + y_size / 2 {
        return;
    }
    let (y_plane, uv_plane) = dst_nv12.split_at_mut(y_size);
    let same_size = src_w == dst_w && src_h == dst_h;

    if same_size {
        for row in 0..dst_h {
            let srow = &src_bgra[row * src_stride..row * src_stride + dst_w * 4];
            let yrow = &mut y_plane[row * dst_w..(row + 1) * dst_w];
            for x in 0..dst_w {
                let p = x * 4;
                let b = srow[p] as i32;
                let g = srow[p + 1] as i32;
                let r = srow[p + 2] as i32;
                // BT.709 limited range Y
                yrow[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
            }
        }
        let uv_rows = dst_h / 2;
        for row in 0..uv_rows {
            let s0 = &src_bgra[(row * 2) * src_stride..(row * 2) * src_stride + dst_w * 4];
            let s1 = &src_bgra[(row * 2 + 1) * src_stride..(row * 2 + 1) * src_stride + dst_w * 4];
            let uvrow = &mut uv_plane[row * dst_w..(row + 1) * dst_w];
            for cx in 0..(dst_w / 2) {
                let p = cx * 8;
                let b = (s0[p] as i32 + s0[p + 4] as i32 + s1[p] as i32 + s1[p + 4] as i32 + 2) >> 2;
                let g = (s0[p + 1] as i32
                    + s0[p + 5] as i32
                    + s1[p + 1] as i32
                    + s1[p + 5] as i32
                    + 2)
                    >> 2;
                let r = (s0[p + 2] as i32
                    + s0[p + 6] as i32
                    + s1[p + 2] as i32
                    + s1[p + 6] as i32
                    + 2)
                    >> 2;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uvrow[cx * 2] = u.clamp(16, 240) as u8;
                uvrow[cx * 2 + 1] = v.clamp(16, 240) as u8;
            }
        }
    } else {
        // Nearest-neighbor fast scaling fallback when D3D11 VideoProcessor isn't available.
        let mut x_map = Vec::with_capacity(dst_w);
        for x in 0..dst_w {
            x_map.push(((x * src_w) / dst_w).min(src_w - 1) * 4);
        }
        for row in 0..dst_h {
            let sy = ((row * src_h) / dst_h).min(src_h - 1);
            let srow = &src_bgra[sy * src_stride..sy * src_stride + src_w * 4];
            let yrow = &mut y_plane[row * dst_w..(row + 1) * dst_w];
            for x in 0..dst_w {
                let p = x_map[x];
                let b = srow[p] as i32;
                let g = srow[p + 1] as i32;
                let r = srow[p + 2] as i32;
                yrow[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
            }
        }
        let uv_rows = dst_h / 2;
        for row in 0..uv_rows {
            let sy = ((row * 2 * src_h) / dst_h).min(src_h - 1);
            let srow = &src_bgra[sy * src_stride..sy * src_stride + src_w * 4];
            let uvrow = &mut uv_plane[row * dst_w..(row + 1) * dst_w];
            for cx in 0..(dst_w / 2) {
                let p = x_map[cx * 2];
                let b = srow[p] as i32;
                let g = srow[p + 1] as i32;
                let r = srow[p + 2] as i32;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uvrow[cx * 2] = u.clamp(16, 240) as u8;
                uvrow[cx * 2 + 1] = v.clamp(16, 240) as u8;
            }
        }
    }
}

// ---------- Screen Capture: DXGI Desktop Duplication (+ GPU VideoProcessor) / GDI ----------

struct CursorState {
    visible: bool,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    raw_scratch: Vec<u8>,
    gpu_tex: Option<ID3D11Texture2D>,
    gpu_view: Option<ID3D11VideoProcessorInputView>,
    gpu_w: u32,
    gpu_h: u32,
    gpu_dirty: bool,
    two_stream_ok: bool,
}

impl Default for CursorState {
    fn default() -> Self {
        Self {
            visible: false,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            bgra: Vec::new(),
            raw_scratch: Vec::new(),
            gpu_tex: None,
            gpu_view: None,
            gpu_w: 0,
            gpu_h: 0,
            gpu_dirty: false,
            two_stream_ok: true,
        }
    }
}

impl CursorState {
    unsafe fn update(&mut self, dupl: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.LastMouseUpdateTime != 0 {
            self.visible = info.PointerPosition.Visible.as_bool();
            self.x = info.PointerPosition.Position.x;
            self.y = info.PointerPosition.Position.y;
        }
        let buf_size = info.PointerShapeBufferSize as usize;
        if buf_size == 0 {
            return;
        }
        if self.raw_scratch.len() < buf_size {
            self.raw_scratch.resize(buf_size, 0);
        }
        let mut required = 0u32;
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        if dupl
            .GetFramePointerShape(
                buf_size as u32,
                self.raw_scratch.as_mut_ptr() as *mut c_void,
                &mut required,
                &mut shape,
            )
            .is_err()
        {
            return;
        }
        let w = shape.Width as usize;
        let pitch = shape.Pitch as usize;
        if w == 0 || pitch == 0 || shape.Height == 0 {
            return;
        }
        let raw = &self.raw_scratch[..(required as usize).min(buf_size)];
        if shape.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
            let h = shape.Height as usize;
            let needed = w * h * 4;
            self.bgra.clear();
            self.bgra.resize(needed, 0);
            for row in 0..h {
                let src_off = row * pitch;
                let dst_off = row * w * 4;
                if src_off + w * 4 <= raw.len() {
                    self.bgra[dst_off..dst_off + w * 4]
                        .copy_from_slice(&raw[src_off..src_off + w * 4]);
                }
            }
            self.width = w as u32;
            self.height = h as u32;
            self.gpu_dirty = true;
        } else if shape.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
            let h = shape.Height as usize;
            let needed = w * h * 4;
            self.bgra.clear();
            self.bgra.resize(needed, 0);
            for row in 0..h {
                let src_off = row * pitch;
                if src_off + w * 4 > raw.len() {
                    break;
                }
                for col in 0..w {
                    let sp = src_off + col * 4;
                    let dp = (row * w + col) * 4;
                    let b = raw[sp];
                    let g = raw[sp + 1];
                    let r = raw[sp + 2];
                    let a = raw[sp + 3];
                    if a == 0 {
                        self.bgra[dp] = b;
                        self.bgra[dp + 1] = g;
                        self.bgra[dp + 2] = r;
                        self.bgra[dp + 3] = 255;
                    } else if (r | g | b) == 0 {
                        self.bgra[dp + 3] = 0;
                    } else {
                        self.bgra[dp] = b;
                        self.bgra[dp + 1] = g;
                        self.bgra[dp + 2] = r;
                        self.bgra[dp + 3] = 255;
                    }
                }
            }
            self.width = w as u32;
            self.height = h as u32;
            self.gpu_dirty = true;
        } else if shape.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            let h = (shape.Height as usize) / 2;
            if h == 0 {
                return;
            }
            let needed = w * h * 4;
            self.bgra.clear();
            self.bgra.resize(needed, 0);
            for row in 0..h {
                let and_row = row * pitch;
                let xor_row = (row + h) * pitch;
                for col in 0..w {
                    let byte_idx = col / 8;
                    let bit = 7 - (col % 8);
                    let and_bit = raw
                        .get(and_row + byte_idx)
                        .map(|b| (b >> bit) & 1)
                        .unwrap_or(1);
                    let xor_bit = raw
                        .get(xor_row + byte_idx)
                        .map(|b| (b >> bit) & 1)
                        .unwrap_or(0);
                    let dp = (row * w + col) * 4;
                    match (and_bit, xor_bit) {
                        (1, 0) => {}
                        (0, 0) => {
                            self.bgra[dp + 3] = 255;
                        }
                        _ => {
                            self.bgra[dp] = 255;
                            self.bgra[dp + 1] = 255;
                            self.bgra[dp + 2] = 255;
                            self.bgra[dp + 3] = 255;
                        }
                    }
                }
            }
            self.width = w as u32;
            self.height = h as u32;
            self.gpu_dirty = true;
        }
    }

    fn blend_onto_bgra(&self, dst_bgra: &mut [u8], frame_w: usize, frame_h: usize, stride: usize) {
        if !self.visible || self.width == 0 || self.height == 0 || self.bgra.is_empty() {
            return;
        }
        let cw = self.width as usize;
        let ch = self.height as usize;
        for ry in 0..ch {
            let dy = self.y + ry as i32;
            if dy < 0 || dy >= frame_h as i32 {
                continue;
            }
            for rx in 0..cw {
                let dx = self.x + rx as i32;
                if dx < 0 || dx >= frame_w as i32 {
                    continue;
                }
                let sp = (ry * cw + rx) * 4;
                let a = self.bgra[sp + 3] as u32;
                if a == 0 {
                    continue;
                }
                let dp = (dy as usize) * stride + (dx as usize) * 4;
                if dp + 3 >= dst_bgra.len() {
                    continue;
                }
                if a == 255 {
                    dst_bgra[dp] = self.bgra[sp];
                    dst_bgra[dp + 1] = self.bgra[sp + 1];
                    dst_bgra[dp + 2] = self.bgra[sp + 2];
                    dst_bgra[dp + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst_bgra[dp] = ((self.bgra[sp] as u32 * a + dst_bgra[dp] as u32 * inv) / 255) as u8;
                    dst_bgra[dp + 1] = ((self.bgra[sp + 1] as u32 * a + dst_bgra[dp + 1] as u32 * inv) / 255) as u8;
                    dst_bgra[dp + 2] = ((self.bgra[sp + 2] as u32 * a + dst_bgra[dp + 2] as u32 * inv) / 255) as u8;
                    dst_bgra[dp + 3] = 255;
                }
            }
        }
    }
}

struct DxgiCapturer {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dxgi_mgr: Option<IMFDXGIDeviceManager>,
    adapter_luid: u64,
    display_rect: (i32, i32, i32, i32),
    output1: IDXGIOutput1,
    dupl: Option<IDXGIOutputDuplication>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    fps: u32,
    cursor: CursorState,
    // GPU Video Processor path with an 8-surface NV12 ring (zero-copy into HW MFT).
    vp_device: Option<ID3D11VideoDevice>,
    vp_ctx: Option<ID3D11VideoContext>,
    vp_enum: Option<ID3D11VideoProcessorEnumerator>,
    vp: Option<ID3D11VideoProcessor>,
    vp_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    vp_ring_idx: usize,
    last_gpu_tex: Option<ID3D11Texture2D>,
    nv12_staging: Option<ID3D11Texture2D>,
    // BGRA staging fallback if VideoProcessor is unavailable on a driver.
    bgra_staging: Option<ID3D11Texture2D>,
    bgra_buf: Vec<u8>,
    has_frame: bool,
}

impl DxgiCapturer {
    fn open(display_name: &str, dst_w: u32, dst_h: u32, fps: u32) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
            let mut chosen: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> = None;
            let mut first: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> = None;
            let want = display_name.trim().to_ascii_lowercase();

            for ai in 0..16u32 {
                let adapter = match factory.EnumAdapters1(ai) {
                    Ok(a) => a,
                    Err(_) => break,
                };
                for oi in 0..16u32 {
                    let output = match adapter.EnumOutputs(oi) {
                        Ok(o) => o,
                        Err(_) => break,
                    };
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let Ok(out1) = output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    let name = wide_to_string(&desc.DeviceName).to_ascii_lowercase();
                    if first.is_none() {
                        first = Some((adapter.clone(), out1.clone(), desc));
                    }
                    if !want.is_empty() && name == want {
                        chosen = Some((adapter, out1, desc));
                        break;
                    }
                }
                if chosen.is_some() {
                    break;
                }
            }

            let (adapter, output1, desc) =
                chosen.or(first).ok_or_else(|| "Không tìm thấy màn hình DXGI nào.".to_owned())?;
            let adapter_luid = adapter
                .GetDesc1()
                .map(|d| ((d.AdapterLuid.HighPart as u64) << 32) | (d.AdapterLuid.LowPart as u64))
                .unwrap_or(0);
            let display_rect = (
                desc.DesktopCoordinates.left,
                desc.DesktopCoordinates.top,
                desc.DesktopCoordinates.right,
                desc.DesktopCoordinates.bottom,
            );
            let src_w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(2) as u32;
            let src_h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(2) as u32;

            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            let device = device.ok_or("D3D11CreateDevice returned null device")?;
            let ctx = ctx.ok_or("D3D11CreateDevice returned null context")?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut reset_token = 0u32;
            let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
            let dxgi_mgr = if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt).is_ok() {
                if let Some(mgr) = mgr_opt {
                    if mgr.ResetDevice(&device, reset_token).is_ok() {
                        Some(mgr)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let dupl = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput failed: {e}"))?;

            let (vp_device, vp_ctx, vp_enum, vp, vp_ring, nv12_staging) =
                init_video_processor(&device, &ctx, src_w, src_h, dst_w, dst_h, fps)
                    .map(|t| (Some(t.0), Some(t.1), Some(t.2), Some(t.3), t.4, Some(t.5)))
                    .unwrap_or((None, None, None, None, Vec::new(), None));

            Ok(Self {
                device,
                ctx,
                dxgi_mgr,
                adapter_luid,
                display_rect,
                output1,
                dupl: Some(dupl),
                src_w,
                src_h,
                dst_w,
                dst_h,
                fps,
                cursor: CursorState::default(),
                vp_device,
                vp_ctx,
                vp_enum,
                vp,
                vp_ring,
                vp_ring_idx: 0,
                last_gpu_tex: None,
                nv12_staging,
                bgra_staging: None,
                bgra_buf: Vec::new(),
                has_frame: false,
            })
        }
    }

    fn backend_label(&self) -> &'static str {
        if self.vp.is_some() && !self.vp_ring.is_empty() {
            "dxgi-dda-gpu-vp-ring8"
        } else {
            "dxgi-dda-cpu-nv12"
        }
    }

    fn supports_gpu_nv12(&self) -> bool {
        self.vp.is_some() && !self.vp_ring.is_empty() && self.dxgi_mgr.is_some()
    }

    unsafe fn rebuild_video_processor(&mut self, new_w: u32, new_h: u32) {
        self.src_w = new_w.max(2);
        self.src_h = new_h.max(2);
        self.last_gpu_tex = None;
        self.cursor.gpu_view = None;
        self.cursor.gpu_dirty = true;
        self.vp_ring_idx = 0;
        match init_video_processor(
            &self.device,
            &self.ctx,
            self.src_w,
            self.src_h,
            self.dst_w,
            self.dst_h,
            self.fps,
        ) {
            Ok(t) => {
                self.vp_device = Some(t.0);
                self.vp_ctx = Some(t.1);
                self.vp_enum = Some(t.2);
                self.vp = Some(t.3);
                self.vp_ring = t.4;
                self.nv12_staging = Some(t.5);
            }
            Err(_) => {
                self.vp = None;
                self.vp_ring.clear();
            }
        }
    }

    unsafe fn run_vp_blt(&mut self, src_tex: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut src_desc);
        let sw = src_desc.Width;
        let sh = src_desc.Height;
        if sw != self.src_w || sh != self.src_h {
            self.rebuild_video_processor(sw, sh);
        }
        if self.vp.is_none() || self.vp_ring.is_empty() {
            return Err("D3D11 VideoProcessor unavailable".to_owned());
        }
        let vp_dev = self.vp_device.as_ref().unwrap();
        let vp_ctx = self.vp_ctx.as_ref().unwrap();
        let vp_enum = self.vp_enum.as_ref().unwrap();
        let vp = self.vp.as_ref().unwrap();

        let idx = self.vp_ring_idx % self.vp_ring.len();
        self.vp_ring_idx = self.vp_ring_idx.wrapping_add(1);
        let (out_tex, out_view) = &self.vp_ring[idx];

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        vp_dev
            .CreateVideoProcessorInputView(src_tex, vp_enum, &in_desc, Some(&mut in_view))
            .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
        let in_view = in_view.ok_or("null VideoProcessorInputView")?;

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: sw as i32,
            bottom: sh as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: self.dst_w as i32,
            bottom: self.dst_h as i32,
        };
        vp_ctx.VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src_rect));
        vp_ctx.VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst_rect));
        vp_ctx.VideoProcessorSetOutputTargetRect(vp, true, Some(&dst_rect));

        // Explicit color-space conversion (fixes washed-out colors when Windows HDR scRGB is on).
        if let Ok(vp_ctx1) = vp_ctx.cast::<ID3D11VideoContext1>() {
            let in_cs = if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            vp_ctx1.VideoProcessorSetStreamColorSpace1(vp, 0, in_cs);
            vp_ctx1.VideoProcessorSetOutputColorSpace1(
                vp,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
        }

        // Optionally composite DXGI hardware cursor as stream 1 with per-pixel alpha.
        let mut cursor_stream_view: Option<ID3D11VideoProcessorInputView> = None;
        if self.cursor.visible
            && self.cursor.width > 0
            && self.cursor.height > 0
            && !self.cursor.bgra.is_empty()
            && self.cursor.two_stream_ok
        {
            let cw = self.cursor.width;
            let ch = self.cursor.height;
            let need_alloc = self.cursor.gpu_tex.is_none()
                || self.cursor.gpu_w != cw
                || self.cursor.gpu_h != ch;
            if need_alloc {
                let cdesc = D3D11_TEXTURE2D_DESC {
                    Width: cw,
                    Height: ch,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: self.cursor.bgra.as_ptr() as *const c_void,
                    SysMemPitch: cw * 4,
                    SysMemSlicePitch: 0,
                };
                let mut ctex: Option<ID3D11Texture2D> = None;
                if self
                    .device
                    .CreateTexture2D(&cdesc, Some(&init), Some(&mut ctex))
                    .is_ok()
                {
                    if let Some(tex) = ctex {
                        let mut cview: Option<ID3D11VideoProcessorInputView> = None;
                        if vp_dev
                            .CreateVideoProcessorInputView(&tex, vp_enum, &in_desc, Some(&mut cview))
                            .is_ok()
                        {
                            self.cursor.gpu_tex = Some(tex);
                            self.cursor.gpu_view = cview;
                            self.cursor.gpu_w = cw;
                            self.cursor.gpu_h = ch;
                            self.cursor.gpu_dirty = false;
                        }
                    }
                }
            } else if self.cursor.gpu_dirty {
                if let Some(ref tex) = self.cursor.gpu_tex {
                    if let Ok(res) = tex.cast::<ID3D11Resource>() {
                        self.ctx.UpdateSubresource(
                            &res,
                            0,
                            None,
                            self.cursor.bgra.as_ptr() as *const c_void,
                            cw * 4,
                            0,
                        );
                    }
                }
                self.cursor.gpu_dirty = false;
            }
            if let Some(ref view) = self.cursor.gpu_view {
                let x0 = self.cursor.x.max(0);
                let y0 = self.cursor.y.max(0);
                let x1 = (self.cursor.x + cw as i32).min(sw as i32);
                let y1 = (self.cursor.y + ch as i32).min(sh as i32);
                if x1 > x0 && y1 > y0 {
                    let c_src = RECT {
                        left: x0 - self.cursor.x,
                        top: y0 - self.cursor.y,
                        right: x1 - self.cursor.x,
                        bottom: y1 - self.cursor.y,
                    };
                    let sx = self.dst_w as f64 / sw as f64;
                    let sy = self.dst_h as f64 / sh as f64;
                    let c_dst = RECT {
                        left: ((x0 as f64) * sx).round() as i32,
                        top: ((y0 as f64) * sy).round() as i32,
                        right: (((x1 as f64) * sx).round() as i32).max(((x0 as f64) * sx).round() as i32 + 1),
                        bottom: (((y1 as f64) * sy).round() as i32).max(((y0 as f64) * sy).round() as i32 + 1),
                    };
                    vp_ctx.VideoProcessorSetStreamSourceRect(vp, 1, true, Some(&c_src));
                    vp_ctx.VideoProcessorSetStreamDestRect(vp, 1, true, Some(&c_dst));
                    vp_ctx.VideoProcessorSetStreamAlpha(vp, 1, true, 1.0);
                    if let Ok(vp_ctx1) = vp_ctx.cast::<ID3D11VideoContext1>() {
                        vp_ctx1.VideoProcessorSetStreamColorSpace1(
                            vp,
                            1,
                            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        );
                    }
                    cursor_stream_view = Some(view.clone());
                }
            }
        }

        let blt_res = if let Some(cview) = cursor_stream_view {
            let mut streams2 = [
                D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: null_mut(),
                    pInputSurface: ManuallyDrop::new(Some(in_view.clone())),
                    ppFutureSurfaces: null_mut(),
                    ppPastSurfacesRight: null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: null_mut(),
                },
                D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: null_mut(),
                    pInputSurface: ManuallyDrop::new(Some(cview)),
                    ppFutureSurfaces: null_mut(),
                    ppPastSurfacesRight: null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: null_mut(),
                },
            ];
            let r2 = vp_ctx.VideoProcessorBlt(vp, out_view, 0, &streams2);
            let _ = ManuallyDrop::take(&mut streams2[0].pInputSurface);
            let _ = ManuallyDrop::take(&mut streams2[0].pInputSurfaceRight);
            let _ = ManuallyDrop::take(&mut streams2[1].pInputSurface);
            let _ = ManuallyDrop::take(&mut streams2[1].pInputSurfaceRight);
            if r2.is_err() {
                self.cursor.two_stream_ok = false;
                let mut streams1 = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: null_mut(),
                    pInputSurface: ManuallyDrop::new(Some(in_view)),
                    ppFutureSurfaces: null_mut(),
                    ppPastSurfacesRight: null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: null_mut(),
                }];
                let r1 = vp_ctx.VideoProcessorBlt(vp, out_view, 0, &streams1);
                let _ = ManuallyDrop::take(&mut streams1[0].pInputSurface);
                let _ = ManuallyDrop::take(&mut streams1[0].pInputSurfaceRight);
                r1
            } else {
                r2
            }
        } else {
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: null_mut(),
                pInputSurface: ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: null_mut(),
                ppPastSurfacesRight: null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: null_mut(),
            }];
            let r1 = vp_ctx.VideoProcessorBlt(vp, out_view, 0, &streams);
            let _ = ManuallyDrop::take(&mut streams[0].pInputSurface);
            let _ = ManuallyDrop::take(&mut streams[0].pInputSurfaceRight);
            r1
        };
        blt_res.map_err(|e| format!("VideoProcessorBlt failed: {e}"))?;
        self.ctx.Flush();
        Ok(out_tex.clone())
    }

    /// Zero-copy GPU capture: returns an NV12 `ID3D11Texture2D` owned by the shared device.
    fn capture_gpu_nv12(&mut self, timeout_ms: u32) -> Result<Option<ID3D11Texture2D>, String> {
        if self.dupl.is_none() {
            self.reopen_duplication()?;
        }
        let dupl = self.dupl.as_ref().unwrap().clone();
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<windows::Win32::Graphics::Dxgi::IDXGIResource> = None;
            match dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {
                    self.cursor.update(&dupl, &info);
                    let result = (|| -> Result<ID3D11Texture2D, String> {
                        let res_obj = resource.ok_or("AcquireNextFrame returned null resource")?;
                        let tex: ID3D11Texture2D = res_obj
                            .cast()
                            .map_err(|e| format!("cast ID3D11Texture2D failed: {e}"))?;
                        self.run_vp_blt(&tex)
                    })();
                    let _ = dupl.ReleaseFrame();
                    let gpu_tex = result?;
                    self.last_gpu_tex = Some(gpu_tex.clone());
                    self.has_frame = true;
                    Ok(Some(gpu_tex))
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if let Some(ref prev) = self.last_gpu_tex {
                        if !self.vp_ring.is_empty() {
                            let mut idx = self.vp_ring_idx % self.vp_ring.len();
                            self.vp_ring_idx = self.vp_ring_idx.wrapping_add(1);
                            if self.vp_ring[idx].0.as_raw() == prev.as_raw() && self.vp_ring.len() > 1
                            {
                                idx = self.vp_ring_idx % self.vp_ring.len();
                                self.vp_ring_idx = self.vp_ring_idx.wrapping_add(1);
                            }
                            let dst_tex = self.vp_ring[idx].0.clone();
                            if let (Ok(src_res), Ok(dst_res)) =
                                (prev.cast::<ID3D11Resource>(), dst_tex.cast::<ID3D11Resource>())
                            {
                                self.ctx.CopyResource(&dst_res, &src_res);
                                self.ctx.Flush();
                                return Ok(Some(dst_tex));
                            }
                        }
                    }
                    Ok(None)
                }
                Err(e)
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED
                        || e.code() == DXGI_ERROR_DEVICE_RESET =>
                {
                    self.dupl = None;
                    Err(format!("DXGI_DEVICE_RESET: {e}"))
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => {
                    self.dupl = None;
                    Err(format!("DXGI duplication lost: {e}"))
                }
                Err(e) => Err(format!("AcquireNextFrame failed: {e}")),
            }
        }
    }

    fn reopen_duplication(&mut self) -> Result<(), String> {
        self.dupl = None;
        unsafe {
            let dupl = self
                .output1
                .DuplicateOutput(&self.device)
                .map_err(|e| format!("DuplicateOutput reopen failed: {e}"))?;
            self.dupl = Some(dupl);
            Ok(())
        }
    }

    /// Captures into `dst_nv12` (tightly packed `dst_w * dst_h * 3 / 2` bytes).
    /// Returns `Ok(true)` if a frame is ready (new or reused after timeout).
    fn capture_nv12(&mut self, timeout_ms: u32, dst_nv12: &mut [u8]) -> Result<bool, String> {
        if self.dupl.is_none() {
            self.reopen_duplication()?;
        }
        let dupl = self.dupl.as_ref().unwrap().clone();
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<windows::Win32::Graphics::Dxgi::IDXGIResource> = None;
            let res = dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource);
            match res {
                Ok(()) => {
                    self.cursor.update(&dupl, &info);
                    let result = (|| -> Result<(), String> {
                        let res_obj = resource.ok_or("AcquireNextFrame returned null resource")?;
                        let tex: ID3D11Texture2D = res_obj
                            .cast()
                            .map_err(|e| format!("cast ID3D11Texture2D failed: {e}"))?;
                        self.copy_texture_to_nv12(&tex, dst_nv12)
                    })();
                    let _ = dupl.ReleaseFrame();
                    result?;
                    self.has_frame = true;
                    Ok(true)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(self.has_frame),
                Err(e)
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED
                        || e.code() == DXGI_ERROR_DEVICE_RESET =>
                {
                    self.dupl = None;
                    Err(format!("DXGI_DEVICE_RESET: {e}"))
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => {
                    self.dupl = None;
                    Err(format!("DXGI duplication lost: {e}"))
                }
                Err(e) => Err(format!("AcquireNextFrame failed: {e}")),
            }
        }
    }

    unsafe fn copy_texture_to_nv12(
        &mut self,
        src_tex: &ID3D11Texture2D,
        dst_nv12: &mut [u8],
    ) -> Result<(), String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut src_desc);
        let sw = src_desc.Width;
        let sh = src_desc.Height;

        if self.vp.is_some() {
            if let Ok(out_tex) = self.run_vp_blt(src_tex) {
                if let Some(ref staging) = self.nv12_staging {
                    let out_res: ID3D11Resource = out_tex
                        .cast()
                        .map_err(|e| format!("cast out_tex resource: {e}"))?;
                    let stg_res: ID3D11Resource = staging
                        .cast()
                        .map_err(|e| format!("cast staging resource: {e}"))?;
                    self.ctx.CopyResource(&stg_res, &out_res);

                    let mut mapped = Default::default();
                    self.ctx
                        .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| format!("Map NV12 staging failed: {e}"))?;
                    let pitch = mapped.RowPitch as usize;
                    let w = self.dst_w as usize;
                    let h = self.dst_h as usize;
                    let src_ptr = mapped.pData as *const u8;
                    let y_size = w * h;
                    let uv_rows = h / 2;
                    if pitch == w {
                        copy_nonoverlapping(src_ptr, dst_nv12.as_mut_ptr(), y_size + w * uv_rows);
                    } else {
                        for r in 0..h {
                            copy_nonoverlapping(
                                src_ptr.add(r * pitch),
                                dst_nv12.as_mut_ptr().add(r * w),
                                w,
                            );
                        }
                        let src_uv = src_ptr.add(h * pitch);
                        let dst_uv = dst_nv12.as_mut_ptr().add(y_size);
                        for r in 0..uv_rows {
                            copy_nonoverlapping(src_uv.add(r * pitch), dst_uv.add(r * w), w);
                        }
                    }
                    self.ctx.Unmap(&stg_res, 0);
                    return Ok(());
                }
            }
        }

        // BGRA staging fallback (works even if VideoProcessor is unavailable or display resized).
        let need_new = self.bgra_staging.as_ref().map_or(true, |st| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            st.GetDesc(&mut d);
            d.Width != sw || d.Height != sh
        });
        if need_new {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut st))
                .map_err(|e| format!("CreateTexture2D BGRA staging failed: {e}"))?;
            self.bgra_staging = st;
        }
        let staging = self.bgra_staging.as_ref().unwrap();
        let src_res: ID3D11Resource = src_tex.cast().map_err(|e| format!("cast src: {e}"))?;
        let stg_res: ID3D11Resource = staging.cast().map_err(|e| format!("cast stg: {e}"))?;
        self.ctx.CopyResource(&stg_res, &src_res);

        let mut mapped = Default::default();
        self.ctx
            .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("Map BGRA staging failed: {e}"))?;
        let pitch = mapped.RowPitch as usize;
        let tight_stride = (sw as usize) * 4;
        let total = tight_stride * (sh as usize);
        if self.bgra_buf.len() < total {
            self.bgra_buf.resize(total, 0);
        }
        let src_ptr = mapped.pData as *const u8;
        if pitch == tight_stride {
            copy_nonoverlapping(src_ptr, self.bgra_buf.as_mut_ptr(), total);
        } else {
            for r in 0..(sh as usize) {
                copy_nonoverlapping(
                    src_ptr.add(r * pitch),
                    self.bgra_buf.as_mut_ptr().add(r * tight_stride),
                    tight_stride,
                );
            }
        }
        self.ctx.Unmap(&stg_res, 0);
        self.cursor
            .blend_onto_bgra(&mut self.bgra_buf[..total], sw as usize, sh as usize, tight_stride);
        bgra_to_nv12_bt709(
            &self.bgra_buf[..total],
            sw as usize,
            sh as usize,
            tight_stride,
            dst_nv12,
            self.dst_w as usize,
            self.dst_h as usize,
        );
        Ok(())
    }
}

type VideoProcessorBundle = (
    ID3D11VideoDevice,
    ID3D11VideoContext,
    ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessor,
    Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    ID3D11Texture2D,
);

const GPU_NV12_RING_LEN: usize = 8;

unsafe fn init_video_processor(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    fps: u32,
) -> Result<VideoProcessorBundle, String> {
    let vp_dev: ID3D11VideoDevice = device
        .cast()
        .map_err(|e| format!("no ID3D11VideoDevice: {e}"))?;
    let vp_ctx: ID3D11VideoContext = ctx
        .cast()
        .map_err(|e| format!("no ID3D11VideoContext: {e}"))?;

    let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
        InputWidth: src_w,
        InputHeight: src_h,
        OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
        OutputWidth: dst_w,
        OutputHeight: dst_h,
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    let vp_enum = vp_dev
        .CreateVideoProcessorEnumerator(&content)
        .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
    let vp = vp_dev
        .CreateVideoProcessor(&vp_enum, 0)
        .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

    let mut out_desc = D3D11_TEXTURE2D_DESC {
        Width: dst_w,
        Height: dst_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut ring = Vec::with_capacity(GPU_NV12_RING_LEN);
    for _ in 0..GPU_NV12_RING_LEN {
        let mut out_tex: Option<ID3D11Texture2D> = None;
        if device
            .CreateTexture2D(&out_desc, None, Some(&mut out_tex))
            .is_err()
        {
            out_desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            out_tex = None;
            device
                .CreateTexture2D(&out_desc, None, Some(&mut out_tex))
                .map_err(|e| format!("CreateTexture2D NV12 ring: {e}"))?;
        }
        let out_tex = out_tex.ok_or("null NV12 out tex")?;
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        vp_dev
            .CreateVideoProcessorOutputView(&out_tex, &vp_enum, &ov_desc, Some(&mut out_view))
            .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
        let out_view = out_view.ok_or("null out_view")?;
        ring.push((out_tex, out_view));
    }

    let stg_desc = D3D11_TEXTURE2D_DESC {
        Width: dst_w,
        Height: dst_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&stg_desc, None, Some(&mut staging))
        .map_err(|e| format!("CreateTexture2D NV12 staging: {e}"))?;
    let staging = staging.ok_or("null staging tex")?;

    // Check BGRA format hint is supported (best effort).
    let _ = vp_enum.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM);
    let _ = vp_enum.CheckVideoProcessorFormat(DXGI_FORMAT_NV12);

    Ok((vp_dev, vp_ctx, vp_enum, vp, ring, staging))
}

struct GdiCapturer {
    src_w: i32,
    src_h: i32,
    dst_w: usize,
    dst_h: usize,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
}

impl GdiCapturer {
    fn open(dst_w: u32, dst_h: u32) -> Result<Self, String> {
        unsafe {
            let src_w = GetSystemMetrics(SM_CXSCREEN).max(2);
            let src_h = GetSystemMetrics(SM_CYSCREEN).max(2);
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err("GetDC(desktop) failed".to_owned());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return Err("CreateCompatibleDC failed".to_owned());
            }
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: src_w,
                    biHeight: -src_h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                    format!("CreateDIBSection failed: {e}")
                })?;
            let _ = ReleaseDC(HWND::default(), screen_dc);
            if bits.is_null() {
                let _ = DeleteObject(dib);
                let _ = DeleteDC(mem_dc);
                return Err("CreateDIBSection returned null bits".to_owned());
            }
            let old_obj = SelectObject(mem_dc, dib);
            Ok(Self {
                src_w,
                src_h,
                dst_w: dst_w as usize,
                dst_h: dst_h as usize,
                mem_dc,
                dib,
                old_obj,
                bits: bits as *mut u8,
            })
        }
    }

    fn capture_nv12(&mut self, dst_nv12: &mut [u8]) -> Result<bool, String> {
        unsafe {
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err("GetDC failed".to_owned());
            }
            let ok = BitBlt(
                self.mem_dc,
                0,
                0,
                self.src_w,
                self.src_h,
                screen_dc,
                0,
                0,
                SRCCOPY,
            );
            let _ = ReleaseDC(HWND::default(), screen_dc);
            if ok.is_err() {
                return Err("BitBlt failed".to_owned());
            }
            let stride = (self.src_w as usize) * 4;
            let total = stride * (self.src_h as usize);
            let bgra = std::slice::from_raw_parts(self.bits, total);
            bgra_to_nv12_bt709(
                bgra,
                self.src_w as usize,
                self.src_h as usize,
                stride,
                dst_nv12,
                self.dst_w,
                self.dst_h,
            );
            Ok(true)
        }
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

enum ScreenCapturer {
    Dxgi(Box<DxgiCapturer>),
    Gdi(GdiCapturer),
}

impl ScreenCapturer {
    fn open(display_name: &str, dst_w: u32, dst_h: u32, fps: u32, on_log: &dyn Fn(String)) -> Result<Self, String> {
        match DxgiCapturer::open(display_name, dst_w, dst_h, fps) {
            Ok(dxgi) => {
                on_log(format!(
                    "Capture: {} ({}x{} -> {}x{}@{})",
                    dxgi.backend_label(),
                    dxgi.src_w,
                    dxgi.src_h,
                    dst_w,
                    dst_h,
                    fps
                ));
                Ok(Self::Dxgi(Box::new(dxgi)))
            }
            Err(e) => {
                on_log(format!("DXGI Desktop Duplication unavailable ({e}); falling back to GDI BitBlt."));
                let gdi = GdiCapturer::open(dst_w, dst_h)?;
                Ok(Self::Gdi(gdi))
            }
        }
    }

    fn dxgi_device_manager(&self) -> Option<IMFDXGIDeviceManager> {
        match self {
            Self::Dxgi(dxgi) => dxgi.dxgi_mgr.clone(),
            Self::Gdi(_) => None,
        }
    }

    fn capture_luid(&self) -> Option<u64> {
        match self {
            Self::Dxgi(dxgi) => Some(dxgi.adapter_luid),
            Self::Gdi(_) => None,
        }
    }

    fn display_rect(&self) -> (i32, i32, i32, i32) {
        match self {
            Self::Dxgi(dxgi) => dxgi.display_rect,
            Self::Gdi(gdi) => (0, 0, gdi.src_w, gdi.src_h),
        }
    }

    fn supports_gpu_nv12(&self) -> bool {
        match self {
            Self::Dxgi(dxgi) => dxgi.supports_gpu_nv12(),
            Self::Gdi(_) => false,
        }
    }

    fn capture_gpu_nv12(&mut self, timeout_ms: u32) -> Result<Option<ID3D11Texture2D>, String> {
        match self {
            Self::Dxgi(dxgi) => match dxgi.capture_gpu_nv12(timeout_ms) {
                Ok(tex) => Ok(tex),
                Err(_) => {
                    let _ = dxgi.reopen_duplication();
                    dxgi.capture_gpu_nv12(timeout_ms)
                }
            },
            Self::Gdi(_) => Err("GDI capture does not produce GPU textures".to_owned()),
        }
    }

    fn capture_nv12(&mut self, timeout_ms: u32, dst_nv12: &mut [u8]) -> Result<bool, String> {
        match self {
            Self::Dxgi(dxgi) => {
                match dxgi.capture_nv12(timeout_ms, dst_nv12) {
                    Ok(ok) => Ok(ok),
                    Err(_) => {
                        // One inline reopen attempt before bubbling up.
                        let _ = dxgi.reopen_duplication();
                        dxgi.capture_nv12(timeout_ms, dst_nv12)
                    }
                }
            }
            Self::Gdi(gdi) => gdi.capture_nv12(dst_nv12),
        }
    }
}

// ---------- Media Foundation Video Encoder (HW first -> SW fallback) ----------

struct MfVideoEncoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    gpu_zero_copy: bool,
    provider_samples: bool,
    output_cb_size: u32,
    width: u32,
    height: u32,
    fps: u32,
    codec: u8,
    name: String,
    frame_idx: u64,
    cached_param_sets: Vec<u8>,
}

impl MfVideoEncoder {
    fn open(
        opts: &DirectEncoderOpts,
        d3d_mgr: Option<&IMFDXGIDeviceManager>,
        capture_luid: Option<u64>,
    ) -> Result<Self, String> {
        let want_hevc = opts.codec.eq_ignore_ascii_case("hevc");
        if want_hevc {
            match Self::open_for_codec(opts, true, d3d_mgr, capture_luid) {
                Ok(enc) => Ok(enc),
                Err(_hevc_err) => Self::open_for_codec(opts, false, d3d_mgr, capture_luid),
            }
        } else {
            Self::open_for_codec(opts, false, d3d_mgr, capture_luid)
        }
    }

    fn open_for_codec(
        opts: &DirectEncoderOpts,
        is_hevc: bool,
        d3d_mgr: Option<&IMFDXGIDeviceManager>,
        capture_luid: Option<u64>,
    ) -> Result<Self, String> {
        let out_subtype = if is_hevc {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        };
        let codec_id = if is_hevc { CODEC_HEVC } else { CODEC_H264 };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: out_subtype,
        };

        let mut attempts: Vec<windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG> = Vec::new();
        if opts.prefer_hardware {
            attempts.push(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER);
        }
        attempts.push(MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER);

        let want_gpu = opts.encoder_gpu.trim().to_ascii_lowercase();
        let score_candidate = |friendly: &str, mft_luid: Option<u64>| -> i32 {
            let fl = friendly.to_ascii_lowercase();
            let mut score = 0i32;
            if !want_gpu.is_empty() {
                let want_nv = want_gpu.contains("nvidia") || want_gpu.contains("geforce") || want_gpu.contains("rtx") || want_gpu.contains("gtx");
                let want_intel = want_gpu.contains("intel") || want_gpu.contains("arc") || want_gpu.contains("iris") || want_gpu.contains("uhd");
                let want_amd = want_gpu.contains("amd") || want_gpu.contains("radeon");
                let is_nv = fl.contains("nvidia") || fl.contains("nvenc");
                let is_intel = fl.contains("intel") || fl.contains("quick sync");
                let is_amd = fl.contains("amd") || fl.contains("amf");
                if (want_nv && is_nv) || (want_intel && is_intel) || (want_amd && is_amd) {
                    score += 100;
                }
            }
            if capture_luid.is_some() && capture_luid != Some(0) && mft_luid == capture_luid {
                score += 50;
            }
            if fl.contains("nvidia") || fl.contains("nvenc") {
                score += 20;
            } else if fl.contains("intel") || fl.contains("quick sync") {
                score += 10;
            } else if fl.contains("amd") || fl.contains("amf") {
                score += 5;
            }
            score
        };

        let mut last_err = String::new();
        for flags in attempts {
            unsafe {
                let mut raw_ptr: *mut Option<IMFActivate> = null_mut();
                let mut count = 0u32;
                let res = MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    Some(&in_info),
                    Some(&out_info),
                    &mut raw_ptr,
                    &mut count,
                );
                if res.is_err() || raw_ptr.is_null() || count == 0 {
                    last_err = format!("MFTEnumEx no encoders for flags={flags:?}");
                    if !raw_ptr.is_null() {
                        CoTaskMemFree(Some(raw_ptr as *const c_void));
                    }
                    continue;
                }
                let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
                let mut candidates: Vec<(i32, IMFActivate, String, Option<u64>)> =
                    Vec::with_capacity(slice.len());
                for slot in slice.iter_mut() {
                    if let Some(act) = slot.take() {
                        let friendly =
                            read_friendly_name(&act).unwrap_or_else(|| "mf-video-enc".to_owned());
                        let mft_luid = act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                        let sc = score_candidate(&friendly, mft_luid);
                        candidates.push((sc, act, friendly, mft_luid));
                    }
                }
                CoTaskMemFree(Some(raw_ptr as *const c_void));
                candidates.sort_by(|a, b| b.0.cmp(&a.0));

                let is_hw = (flags.0 & MFT_ENUM_FLAG_HARDWARE.0) != 0;
                for (_sc, act, friendly, mft_luid) in candidates {
                    let label = if is_hw {
                        format!("hw:{friendly}")
                    } else {
                        format!("sw:{friendly}")
                    };
                    let use_mgr = if mft_luid.is_none()
                        || capture_luid.is_none()
                        || capture_luid == Some(0)
                        || mft_luid == capture_luid
                    {
                        d3d_mgr
                    } else {
                        None
                    };
                    match activate_and_configure_encoder(
                        &act,
                        opts,
                        out_subtype,
                        codec_id,
                        is_hw,
                        use_mgr,
                        friendly.clone(),
                        label.clone(),
                    ) {
                        Ok(enc) => return Ok(enc),
                        Err(e) => {
                            if use_mgr.is_some() {
                                match activate_and_configure_encoder(
                                    &act,
                                    opts,
                                    out_subtype,
                                    codec_id,
                                    is_hw,
                                    None,
                                    friendly.clone(),
                                    label,
                                ) {
                                    Ok(enc) => return Ok(enc),
                                    Err(e2) => {
                                        last_err = format!("{friendly}: {e} (CPU retry: {e2})");
                                    }
                                }
                            } else {
                                last_err = format!("{friendly}: {e}");
                            }
                        }
                    }
                }
            }
        }
        Err(if last_err.is_empty() {
            "Không tìm thấy bộ mã hoá video Media Foundation phù hợp.".to_owned()
        } else {
            last_err
        })
    }

    fn set_bitrate_kbps(&self, kbps: u32) {
        if let Some(ref api) = self.codec_api {
            let bps = kbps.saturating_mul(1000);
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bps));
            }
        }
    }

    fn force_keyframe_now(&self) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
    }

    fn encode_gpu_texture(
        &mut self,
        tex: &ID3D11Texture2D,
        force_kf: bool,
        out_aus: &mut Vec<VideoAu>,
    ) -> Result<(), String> {
        if force_kf {
            self.force_keyframe_now();
        }
        let pts_hns = (self.frame_idx as i64) * 10_000_000 / (self.fps as i64);
        let dur_hns = 10_000_000i64 / (self.fps as i64);
        self.frame_idx = self.frame_idx.wrapping_add(1);

        unsafe {
            let buf: IMFMediaBuffer =
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)
                    .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
            let len = buf
                .cast::<IMF2DBuffer>()
                .ok()
                .and_then(|b2d| b2d.GetContiguousLength().ok())
                .unwrap_or(self.width * self.height * 3 / 2);
            let _ = buf.SetCurrentLength(len);

            let sample: IMFSample = MFCreateSample()
                .map_err(|e| format!("MFCreateSample zc in: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer zc in: {e}"))?;
            let _ = sample.SetSampleTime(pts_hns);
            let _ = sample.SetSampleDuration(dur_hns);
            self.submit_sample(&sample, out_aus)
        }
    }

    unsafe fn submit_sample(
        &mut self,
        sample: &IMFSample,
        out_aus: &mut Vec<VideoAu>,
    ) -> Result<(), String> {
        if self.is_async {
            let ev_gen = self
                .event_gen
                .clone()
                .ok_or("Async MFT missing IMFMediaEventGenerator")?;
            for _ in 0..32 {
                let ev = ev_gen
                    .GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                    .map_err(|e| format!("MFT GetEvent: {e}"))?;
                let kind = MF_EVENT_TYPE(ev.GetType().map_err(|e| format!("ev.GetType: {e}"))? as i32);
                if kind == METransformHaveOutput {
                    self.pull_one_output(out_aus)?;
                } else if kind == METransformNeedInput {
                    self.mft
                        .ProcessInput(0, sample, 0)
                        .map_err(|e| format!("Async MFT ProcessInput: {e}"))?;
                    break;
                }
            }
        } else {
            self.mft
                .ProcessInput(0, sample, 0)
                .map_err(|e| format!("Sync MFT ProcessInput: {e}"))?;
            for _ in 0..8 {
                match self.pull_one_output(out_aus) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    fn encode_nv12(
        &mut self,
        nv12: &[u8],
        force_kf: bool,
        out_aus: &mut Vec<VideoAu>,
    ) -> Result<(), String> {
        let frame_bytes = (self.width as usize) * (self.height as usize) * 3 / 2;
        if nv12.len() < frame_bytes {
            return Err("NV12 input buffer too small".to_owned());
        }
        if force_kf {
            self.force_keyframe_now();
        }
        let pts_hns = (self.frame_idx as i64) * 10_000_000 / (self.fps as i64);
        let dur_hns = 10_000_000i64 / (self.fps as i64);
        self.frame_idx = self.frame_idx.wrapping_add(1);

        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(frame_bytes as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer enc in: {e}"))?;
            let mut ptr = null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("Buffer Lock enc in: {e}"))?;
            copy_nonoverlapping(nv12.as_ptr(), ptr, frame_bytes);
            let _ = buf.Unlock();
            buf.SetCurrentLength(frame_bytes as u32)
                .map_err(|e| format!("SetCurrentLength enc in: {e}"))?;

            let sample: IMFSample = MFCreateSample()
                .map_err(|e| format!("MFCreateSample enc in: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer enc in: {e}"))?;
            let _ = sample.SetSampleTime(pts_hns);
            let _ = sample.SetSampleDuration(dur_hns);

            self.submit_sample(&sample, out_aus)
        }
    }

    unsafe fn pull_one_output(&mut self, out_aus: &mut Vec<VideoAu>) -> Result<bool, String> {
        for _attempt in 0..2 {
            let provided = if self.provider_samples {
                None
            } else {
                let out_buf: IMFMediaBuffer =
                    MFCreateMemoryBuffer(self.output_cb_size.max(1024 * 1024))
                        .map_err(|e| format!("MFCreateMemoryBuffer enc out: {e}"))?;
                let out_sample: IMFSample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample enc out: {e}"))?;
                out_sample
                    .AddBuffer(&out_buf)
                    .map_err(|e| format!("AddBuffer enc out: {e}"))?;
                Some(out_sample)
            };
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = self.mft.ProcessOutput(0, &mut bufs, &mut status);
            let maybe_sample = ManuallyDrop::take(&mut bufs[0].pSample);
            let _ = ManuallyDrop::take(&mut bufs[0].pEvents);
            match res {
                Ok(()) => {
                    if let Some(samp) = maybe_sample {
                        if let Ok(contig) = samp.ConvertToContiguousBuffer() {
                            let mut ptr = null_mut();
                            let mut len = 0u32;
                            if contig.Lock(&mut ptr, None, Some(&mut len)).is_ok()
                                && !ptr.is_null()
                                && len > 0
                            {
                                let raw = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                                let _ = contig.Unlock();
                                let mut data = raw;
                                update_param_sets(&data, self.codec, &mut self.cached_param_sets);
                                let keyframe = contains_idr(&data, self.codec);
                                if keyframe
                                    && !contains_param_sets(&data, self.codec)
                                    && !self.cached_param_sets.is_empty()
                                {
                                    let mut combined = Vec::with_capacity(
                                        self.cached_param_sets.len() + data.len(),
                                    );
                                    combined.extend_from_slice(&self.cached_param_sets);
                                    combined.extend_from_slice(&data);
                                    data = combined;
                                }
                                out_aus.push(VideoAu {
                                    seq: 0,
                                    keyframe,
                                    pts_ms: now_ms(),
                                    width: self.width as u16,
                                    height: self.height as u16,
                                    data,
                                    codec: self.codec,
                                });
                            }
                        }
                    }
                    return Ok(true);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let new_mt = self
                        .mft
                        .GetOutputAvailableType(0, 0)
                        .map_err(|err| format!("enc renegotiate GetOutputAvailableType: {err}"))?;
                    self.mft
                        .SetOutputType(0, &new_mt, 0)
                        .map_err(|err| format!("enc renegotiate SetOutputType: {err}"))?;
                    if let Ok(out_info) = self.mft.GetOutputStreamInfo(0) {
                        self.provider_samples = (out_info.dwFlags
                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                            != 0;
                        self.output_cb_size = out_info.cbSize.max(1024 * 1024);
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) => return Err(format!("MFT ProcessOutput: {e}")),
            }
        }
        Ok(false)
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

unsafe fn read_friendly_name(act: &IMFActivate) -> Option<String> {
    let mut ptr = windows::core::PWSTR::null();
    let mut len = 0u32;
    if act
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
        .is_ok()
        && !ptr.is_null()
    {
        let s = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0 as *const c_void));
        return s;
    }
    None
}

#[allow(clippy::too_many_arguments)]
unsafe fn activate_and_configure_encoder(
    act: &IMFActivate,
    opts: &DirectEncoderOpts,
    out_subtype: windows::core::GUID,
    codec_id: u8,
    is_hw: bool,
    d3d_mgr: Option<&IMFDXGIDeviceManager>,
    friendly: String,
    mut name: String,
) -> Result<MfVideoEncoder, String> {
    let mft: IMFTransform = act
        .ActivateObject()
        .map_err(|e| format!("ActivateObject: {e}"))?;

    // Check and unlock Async MFT BEFORE setting media types.
    let mut is_async = false;
    let mut d3d11_aware = false;
    if let Ok(attrs) = mft.GetAttributes() {
        if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            is_async = true;
        }
        d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
    }
    let event_gen = if is_async {
        mft.cast::<IMFMediaEventGenerator>().ok()
    } else {
        None
    };

    // Attach shared D3D11 device manager for zero-copy GPU NV12 input before setting media types.
    let mut gpu_zero_copy = false;
    if is_hw && d3d_mgr.is_some() && d3d11_aware {
        if let Some(mgr) = d3d_mgr {
            if mft
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .is_ok()
            {
                gpu_zero_copy = true;
                name = format!("gpu-zc:{friendly}");
            }
        }
    }

    let mut eff_bitrate_kbps = if is_hw {
        opts.bitrate_kbps
    } else {
        opts.bitrate_kbps.min(20_000)
    };
    let codec_api = mft.cast::<ICodecAPI>().ok();
    if let Some(ref api) = codec_api {
        let bps = eff_bitrate_kbps.saturating_mul(1000);
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        let _ = api.SetValue(
            &CODECAPI_AVEncCommonRateControlMode,
            &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
        );
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bps));
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(opts.fps * 2));
        let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(0u32));
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
    }

    // Configure OutputType FIRST, then InputType.
    let out_mt: IMFMediaType = MFCreateMediaType().map_err(|e| format!("out MFCreateMediaType: {e}"))?;
    out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
    out_mt.SetGUID(&MF_MT_SUBTYPE, &out_subtype).map_err(|e| e.to_string())?;
    out_mt
        .SetUINT32(&MF_MT_AVG_BITRATE, eff_bitrate_kbps.saturating_mul(1000))
        .map_err(|e| e.to_string())?;
    out_mt
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(opts.width, opts.height))
        .map_err(|e| e.to_string())?;
    out_mt
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(opts.fps, 1))
        .map_err(|e| e.to_string())?;
    out_mt
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
        .map_err(|e| e.to_string())?;
    out_mt
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| e.to_string())?;
    if codec_id == CODEC_H264 {
        let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
    }
    if let Err(e) = mft.SetOutputType(0, &out_mt, 0) {
        if eff_bitrate_kbps > 20_000 {
            eff_bitrate_kbps = 20_000;
            let bps = eff_bitrate_kbps.saturating_mul(1000);
            if let Some(ref api) = codec_api {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
                let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bps));
            }
            let _ = out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bps);
            mft.SetOutputType(0, &out_mt, 0)
                .map_err(|e2| format!("SetOutputType: {e} (20 Mbps retry: {e2})"))?;
        } else {
            return Err(format!("SetOutputType: {e}"));
        }
    }

    let in_mt: IMFMediaType = MFCreateMediaType().map_err(|e| format!("in MFCreateMediaType: {e}"))?;
    in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
    in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(opts.width, opts.height))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(opts.fps, 1))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| e.to_string())?;
    let _ = in_mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, opts.width);
    mft.SetInputType(0, &in_mt, 0)
        .map_err(|e| format!("SetInputType: {e}"))?;

    let out_info = mft
        .GetOutputStreamInfo(0)
        .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
    let provider_samples = (out_info.dwFlags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
        != 0;
    let output_cb_size = out_info.cbSize.max(1024 * 1024);

    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

    Ok(MfVideoEncoder {
        mft,
        codec_api,
        event_gen,
        is_async,
        gpu_zero_copy,
        provider_samples,
        output_cb_size,
        width: opts.width,
        height: opts.height,
        fps: opts.fps,
        codec: codec_id,
        name,
        frame_idx: 0,
        cached_param_sets: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn encoder_thread(
    opts: DirectEncoderOpts,
    publisher: DirectPublisher,
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    target_bitrate_kbps: Arc<AtomicU32>,
    frames_encoded: Arc<AtomicU64>,
    encode_us_flag: Arc<AtomicU64>,
    measured_fps_x10_flag: Arc<AtomicU32>,
    display_rect_slot: Arc<Mutex<(i32, i32, i32, i32)>>,
    gpu_zero_copy_flag: Arc<AtomicBool>,
    actual_codec_flag: Arc<AtomicU8>,
    congestion_counter: Option<Arc<AtomicU64>>,
    name_slot: Arc<Mutex<String>>,
    ready_tx: std::sync::mpsc::SyncSender<Result<String, String>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let co_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let mf_res = unsafe { MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET) };
    if let Err(e) = mf_res {
        let _ = ready_tx.send(Err(format!("MFStartup failed: {e}")));
        if co_ok {
            unsafe {
                CoUninitialize();
            }
        }
        return;
    }

    // Open capturer FIRST so its D3D11 device manager can be shared with the HW encoder.
    let capturer = match ScreenCapturer::open(&opts.display_name, opts.width, opts.height, opts.fps, on_log.as_ref()) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            unsafe {
                let _ = MFShutdown();
                if co_ok {
                    CoUninitialize();
                }
            }
            return;
        }
    };
    let d3d_mgr = capturer.dxgi_device_manager();
    let capture_luid = capturer.capture_luid();
    if let Ok(mut dr) = display_rect_slot.lock() {
        *dr = capturer.display_rect();
    }

    let enc = match MfVideoEncoder::open(&opts, d3d_mgr.as_ref(), capture_luid) {
        Ok(e) => e,
        Err(e) => {
            drop(capturer);
            let _ = ready_tx.send(Err(e));
            unsafe {
                let _ = MFShutdown();
                if co_ok {
                    CoUninitialize();
                }
            }
            return;
        }
    };

    let mut use_zero_copy = enc.gpu_zero_copy && capturer.supports_gpu_nv12();
    gpu_zero_copy_flag.store(use_zero_copy, Ordering::Release);
    actual_codec_flag.store(enc.codec, Ordering::Release);
    let enc_label = enc.name.clone();
    if let Ok(mut g) = name_slot.lock() {
        *g = enc_label.clone();
    }
    let codec_name = if enc.codec == CODEC_HEVC { "HEVC" } else { "H.264" };
    let fallback_note = if opts.codec.eq_ignore_ascii_case("hevc") && enc.codec != CODEC_HEVC {
        " (tự chuyển từ HEVC -> H.264)"
    } else {
        ""
    };
    on_log(format!(
        "Kênh video trực tiếp: {} ({}{}){} {}x{}@{} {} kbps (zero_copy={}, không Sunshine, không FFmpeg)",
        enc_label, codec_name, fallback_note, "", opts.width, opts.height, opts.fps, opts.bitrate_kbps, use_zero_copy
    ));
    let _ = ready_tx.send(Ok(enc_label));

    let nv12_size = (opts.width as usize) * (opts.height as usize) * 3 / 2;
    let mut nv12 = if use_zero_copy {
        Vec::new()
    } else {
        vec![0u8; nv12_size]
    };
    let mut out_aus: Vec<VideoAu> = Vec::with_capacity(4);
    let mut seq = 0u32;
    let max_bitrate = opts.bitrate_kbps;
    let mut last_bitrate = max_bitrate;
    let mut last_abr_tick = Instant::now();
    let mut last_congestion = congestion_counter
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(0);
    let mut clean_windows = 0u32;

    let frame_period = Duration::from_micros(1_000_000 / opts.fps.max(1) as u64);
    let mut next_deadline = Instant::now();
    let mut announced = false;
    let mut fps_window_start = Instant::now();
    let mut fps_window_frames: u64 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut capturer_opt = Some(capturer);
    let mut enc_opt = Some(enc);

    while running.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next_deadline {
            let wait = next_deadline - now;
            if wait > Duration::from_millis(2) {
                thread::sleep(wait - Duration::from_millis(1));
            } else {
                thread::yield_now();
            }
            continue;
        }
        next_deadline += frame_period;
        if next_deadline + frame_period < now {
            next_deadline = now + frame_period;
        }

        // Congestion-driven ABR every 2 seconds (steps down 20% floor 6000 kbps, recovers +2000 kbps).
        if let Some(ref cc) = congestion_counter {
            if now.duration_since(last_abr_tick) >= Duration::from_secs(2) {
                last_abr_tick = now;
                let cur_cong = cc.load(Ordering::Relaxed);
                let delta = cur_cong.saturating_sub(last_congestion);
                last_congestion = cur_cong;
                if delta > 0 {
                    clean_windows = 0;
                    let cur_br = target_bitrate_kbps.load(Ordering::Relaxed);
                    let reduced = ((cur_br as f64) * 0.8).round() as u32;
                    let floor = 6_000u32.min(max_bitrate);
                    let next_br = reduced.max(floor);
                    if next_br < cur_br {
                        target_bitrate_kbps.store(next_br, Ordering::Release);
                        on_log(format!(
                            "ABR: phát hiện nghẽn ({delta} sự kiện) -> hạ bitrate {cur_br} -> {next_br} kbps"
                        ));
                    }
                } else {
                    clean_windows = clean_windows.saturating_add(1);
                    if clean_windows >= 3 {
                        clean_windows = 0;
                        let cur_br = target_bitrate_kbps.load(Ordering::Relaxed);
                        if cur_br < max_bitrate {
                            let next_br = (cur_br + 2_000).min(max_bitrate);
                            target_bitrate_kbps.store(next_br, Ordering::Release);
                            on_log(format!(
                                "ABR: mạng ổn định -> tăng bitrate {cur_br} -> {next_br} kbps"
                            ));
                        }
                    }
                }
            }
        }

        if capturer_opt.is_none() || enc_opt.is_none() {
            let new_cap = match ScreenCapturer::open(
                &opts.display_name,
                opts.width,
                opts.height,
                opts.fps,
                on_log.as_ref(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    on_log(format!("Thử khôi phục capture thất bại ({e}); thử lại sau 1s."));
                    thread::sleep(Duration::from_millis(1000));
                    continue;
                }
            };
            let new_mgr = new_cap.dxgi_device_manager();
            let new_luid = new_cap.capture_luid();
            if let Ok(mut dr) = display_rect_slot.lock() {
                *dr = new_cap.display_rect();
            }
            let new_enc = match MfVideoEncoder::open(&opts, new_mgr.as_ref(), new_luid) {
                Ok(e) => e,
                Err(e) => {
                    drop(new_cap);
                    on_log(format!("Thử khôi phục bộ mã hoá thất bại ({e}); thử lại sau 1s."));
                    thread::sleep(Duration::from_millis(1000));
                    continue;
                }
            };
            use_zero_copy = new_enc.gpu_zero_copy && new_cap.supports_gpu_nv12();
            gpu_zero_copy_flag.store(use_zero_copy, Ordering::Release);
            actual_codec_flag.store(new_enc.codec, Ordering::Release);
            if let Ok(mut g) = name_slot.lock() {
                *g = new_enc.name.clone();
            }
            if !use_zero_copy && nv12.len() < nv12_size {
                nv12.resize(nv12_size, 0);
            }
            force_keyframe.store(true, Ordering::Release);
            consecutive_errors = 0;
            on_log(format!(
                "Đã tự khôi phục capture + bộ mã hoá: {} (zero_copy={use_zero_copy})",
                new_enc.name
            ));
            capturer_opt = Some(new_cap);
            enc_opt = Some(new_enc);
        }

        let desired_br = target_bitrate_kbps.load(Ordering::Relaxed);
        if desired_br != last_bitrate {
            last_bitrate = desired_br;
            if let Some(ref enc) = enc_opt {
                enc.set_bitrate_kbps(desired_br);
            }
        }

        let timeout_ms = (frame_period.as_millis() as u32).clamp(1, 16);
        let force_kf = force_keyframe.swap(false, Ordering::AcqRel);
        out_aus.clear();
        let mut need_full_reset = false;

        if use_zero_copy {
            let gpu_tex = match capturer_opt.as_mut().unwrap().capture_gpu_nv12(timeout_ms) {
                Ok(Some(t)) => Some(t),
                Ok(None) => continue,
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if e.contains("DXGI_DEVICE_RESET") || consecutive_errors >= 8 {
                        need_full_reset = true;
                        None
                    } else {
                        on_log(format!("Lỗi capture GPU frame: {e}"));
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
            };
            if let Some(gpu_tex) = gpu_tex {
                let enc_t0 = Instant::now();
                let res = enc_opt
                    .as_mut()
                    .unwrap()
                    .encode_gpu_texture(&gpu_tex, force_kf, &mut out_aus);
                if let Err(e) = res {
                    on_log(format!(
                        "Zero-copy GPU encode gặp lỗi ({e}); chuyển mượt sang đường NV12 staging."
                    ));
                    use_zero_copy = false;
                    gpu_zero_copy_flag.store(false, Ordering::Release);
                    if nv12.len() < nv12_size {
                        nv12.resize(nv12_size, 0);
                    }
                    let old_enc = enc_opt.take();
                    drop(old_enc);
                    if let Ok(fresh) = MfVideoEncoder::open(&opts, None, capture_luid) {
                        actual_codec_flag.store(fresh.codec, Ordering::Release);
                        if let Ok(mut g) = name_slot.lock() {
                            *g = fresh.name.clone();
                        }
                        enc_opt = Some(fresh);
                    }
                    continue;
                } else {
                    let us = enc_t0.elapsed().as_micros() as u64;
                    let prev = encode_us_flag.load(Ordering::Relaxed);
                    let next = if prev == 0 { us } else { (prev * 7 + us) / 8 };
                    encode_us_flag.store(next, Ordering::Relaxed);
                    consecutive_errors = 0;
                }
            }
        } else {
            if nv12.len() < nv12_size {
                nv12.resize(nv12_size, 0);
            }
            let got_frame = match capturer_opt.as_mut().unwrap().capture_nv12(timeout_ms, &mut nv12) {
                Ok(b) => b,
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if e.contains("DXGI_DEVICE_RESET") || consecutive_errors >= 8 {
                        need_full_reset = true;
                        false
                    } else {
                        on_log(format!("Lỗi capture frame: {e}"));
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
            };
            if !need_full_reset {
                if !got_frame {
                    continue;
                }
                let enc_t0 = Instant::now();
                let res = enc_opt
                    .as_mut()
                    .unwrap()
                    .encode_nv12(&nv12, force_kf, &mut out_aus);
                if let Err(e) = res {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    on_log(format!("Lỗi mã hoá frame: {e}"));
                    if consecutive_errors >= 8 {
                        need_full_reset = true;
                    } else {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                } else {
                    let us = enc_t0.elapsed().as_micros() as u64;
                    let prev = encode_us_flag.load(Ordering::Relaxed);
                    let next = if prev == 0 { us } else { (prev * 7 + us) / 8 };
                    encode_us_flag.store(next, Ordering::Relaxed);
                    consecutive_errors = 0;
                }
            }
        }

        if need_full_reset {
            on_log("Phát hiện reset GPU/màn hình; đang tự khôi phục capture + bộ mã hoá...".to_owned());
            drop(enc_opt.take());
            drop(capturer_opt.take());
            thread::sleep(Duration::from_millis(250));
            continue;
        }
        for mut au in out_aus.drain(..) {
            seq = seq.wrapping_add(1);
            au.seq = seq;
            if !announced {
                announced = true;
                on_log(format!(
                    "Video trực tiếp bắt đầu: {}x{} {} - AU đầu {} B keyframe={}",
                    au.width,
                    au.height,
                    au.codec_str(),
                    au.data.len(),
                    au.keyframe
                ));
            }
            frames_encoded.fetch_add(1, Ordering::Relaxed);
            fps_window_frames = fps_window_frames.saturating_add(1);
            let fps_elapsed = fps_window_start.elapsed();
            if fps_elapsed >= Duration::from_secs(1) {
                let x10 = ((fps_window_frames as f64 / fps_elapsed.as_secs_f64()) * 10.0).round() as u32;
                measured_fps_x10_flag.store(x10, Ordering::Release);
                fps_window_start = Instant::now();
                fps_window_frames = 0;
            }
            publisher.publish(au);
        }
    }

    drop(enc_opt);
    drop(capturer_opt);
    unsafe {
        let _ = MFShutdown();
        if co_ok {
            CoUninitialize();
        }
    }
}

// ---------- Annex-B NAL helpers ----------

fn for_each_nal<'a>(data: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    let mut i = 0usize;
    let mut start: Option<usize> = None;
    while i + 3 <= data.len() {
        let sc = if i + 4 <= data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            i += 1;
            continue;
        };
        if let Some(s) = start {
            if i > s {
                f(&data[s..i]);
            }
        }
        start = Some(i + sc);
        i += sc;
    }
    if let Some(s) = start {
        if s < data.len() {
            f(&data[s..]);
        }
    }
}

fn nal_type(nal: &[u8], codec: u8) -> Option<u8> {
    let first = *nal.first()?;
    if codec == CODEC_HEVC {
        Some((first >> 1) & 0x3F)
    } else {
        Some(first & 0x1F)
    }
}

fn is_param_set_nal(t: u8, codec: u8) -> bool {
    if codec == CODEC_HEVC {
        matches!(t, 32 | 33 | 34) // VPS, SPS, PPS
    } else {
        matches!(t, 7 | 8) // SPS, PPS
    }
}

fn is_idr_nal(t: u8, codec: u8) -> bool {
    if codec == CODEC_HEVC {
        matches!(t, 19 | 20 | 21)
    } else {
        t == 5
    }
}

pub fn contains_idr(au: &[u8], codec: u8) -> bool {
    let mut found = false;
    for_each_nal(au, |nal| {
        if let Some(t) = nal_type(nal, codec) {
            if is_idr_nal(t, codec) {
                found = true;
            }
        }
    });
    found
}

fn contains_param_sets(au: &[u8], codec: u8) -> bool {
    let mut found = false;
    for_each_nal(au, |nal| {
        if let Some(t) = nal_type(nal, codec) {
            if is_param_set_nal(t, codec) {
                found = true;
            }
        }
    });
    found
}

fn update_param_sets(au: &[u8], codec: u8, cache: &mut Vec<u8>) {
    let mut fresh = Vec::new();
    for_each_nal(au, |nal| {
        if let Some(t) = nal_type(nal, codec) {
            if is_param_set_nal(t, codec) {
                fresh.extend_from_slice(&[0, 0, 0, 1]);
                fresh.extend_from_slice(nal);
            }
        }
    });
    if !fresh.is_empty() {
        *cache = fresh;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_bt709_outputs_expected_plane_size() {
        let w = 16usize;
        let h = 16usize;
        // Solid red BGRA pixels
        let mut bgra = vec![0u8; w * h * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 0; // B
            px[1] = 0; // G
            px[2] = 255; // R
            px[3] = 255; // A
        }
        let mut nv12 = vec![0u8; w * h * 3 / 2];
        bgra_to_nv12_bt709(&bgra, w, h, w * 4, &mut nv12, w, h);
        // Limited-range BT.709 pure red: Y~63, U~102, V~240
        assert!((nv12[0] as i32 - 63).abs() <= 2, "Y={}", nv12[0]);
        assert!((nv12[w * h] as i32 - 102).abs() <= 3, "U={}", nv12[w * h]);
        assert!(
            (nv12[w * h + 1] as i32 - 240).abs() <= 3,
            "V={}",
            nv12[w * h + 1]
        );
    }

    #[test]
    fn annexb_param_set_caching_and_idr_detection() {
        let sps_idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS (type 7)
            0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80, // PPS (type 8)
            0, 0, 0, 1, 0x65, 0x88, 0x84, // IDR (type 5)
        ];
        assert!(contains_idr(&sps_idr, CODEC_H264));
        assert!(contains_param_sets(&sps_idr, CODEC_H264));
        let mut cache = Vec::new();
        update_param_sets(&sps_idr, CODEC_H264, &mut cache);
        assert_eq!(cache.len(), 16);
        let p_only = [0, 0, 0, 1, 0x41, 0x9A, 0x22];
        assert!(!contains_idr(&p_only, CODEC_H264));
        assert!(!contains_param_sets(&p_only, CODEC_H264));
    }
}
