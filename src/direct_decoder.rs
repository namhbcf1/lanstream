//! Native Rust Media Foundation hardware video decoder for the certificate-free
//! LANStream direct video channel (zero Moonlight, zero FFmpeg).
//!
//! Pipeline:
//!   - `feed(au)` immediately forwards compressed Annex-B H.264/HEVC access units
//!     into the profile's `ShmPacketWriter` (`Packet_v2[_p2/_p3]`) so zero-reencode
//!     MP4 recording (`recorder.rs`) works identically on all TP Farm slots.
//!   - `feed(au)` enqueues the AU onto a bounded channel (non-blocking) for the
//!     dedicated decoder thread; overflow drops and triggers `on_request_keyframe`.
//!   - The decoder thread prefers a hardware MFT (`MFTEnumEx` `MFT_ENUM_FLAG_HARDWARE`
//!     + D3D11 DXGI Device Manager) and transparently falls back to Microsoft's
//!     software H.264/HEVC MFT when HW decode is disabled or unavailable.
//!   - Output NV12 frames are cropped to the visible display aperture (so 1920x1088
//!     coded H.264 surfaces become exact 1920x1080) and written to the profile's
//!     `ShmVideoWriter` (`Video_v2[_p2/_p3]`).

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{copy_nonoverlapping, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lanstream_shm::{
    ShmPacketWriter, ShmVideoWriter, VIDEO_CODEC_H264, VIDEO_CODEC_HEVC,
};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    CODECAPI_AVLowLatencyMode, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_TYPE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows_core::VARIANT;

use crate::direct::{VideoAu, CODEC_H264, CODEC_HEVC};

const MF_API_VERSION: u32 = 0x0002_0070;
const DECODE_QUEUE_CAP: usize = 8;

pub struct DirectDecoder {
    tx: mpsc::SyncSender<VideoAu>,
    running: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    decode_us: Arc<AtomicU64>,
    decoder_name: Arc<Mutex<String>>,
    active_codec: Arc<AtomicU8>,
    packet_writer: Arc<ShmPacketWriter>,
    on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl DirectDecoder {
    #[allow(dead_code)]
    pub fn start(
        codec: &str,
        width: u32,
        height: u32,
        fps: u32,
        hw_decode: bool,
        on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_shm(
            codec,
            width,
            height,
            fps,
            hw_decode,
            None,
            None,
            on_request_keyframe,
            on_log,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_shm(
        codec: &str,
        width: u32,
        height: u32,
        fps: u32,
        hw_decode: bool,
        video_shm_name: Option<String>,
        packet_shm_name: Option<String>,
        on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let initial_codec = if codec.eq_ignore_ascii_case("hevc") {
            CODEC_HEVC
        } else {
            CODEC_H264
        };
        let packet_writer = match &packet_shm_name {
            Some(name) => ShmPacketWriter::open_named(name)?,
            None => ShmPacketWriter::open_default()?,
        };
        let packet_writer = Arc::new(packet_writer);
        let (tx, rx) = mpsc::sync_channel::<VideoAu>(DECODE_QUEUE_CAP);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let running = Arc::new(AtomicBool::new(true));
        let frames = Arc::new(AtomicU64::new(0));
        let decode_us = Arc::new(AtomicU64::new(0));
        let decoder_name = Arc::new(Mutex::new("mf-init".to_owned()));
        let active_codec = Arc::new(AtomicU8::new(initial_codec));

        let run_flag = Arc::clone(&running);
        let frames_t = Arc::clone(&frames);
        let dec_us_t = Arc::clone(&decode_us);
        let dec_name_t = Arc::clone(&decoder_name);
        let codec_t = Arc::clone(&active_codec);
        let kf_cb = Arc::clone(&on_request_keyframe);
        let log_cb = Arc::clone(&on_log);
        let join = thread::Builder::new()
            .name("lanstream-direct-decode".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode_thread(
                        rx,
                        initial_codec,
                        width.max(2),
                        height.max(2),
                        fps.max(1),
                        hw_decode,
                        video_shm_name,
                        run_flag,
                        frames_t,
                        dec_us_t,
                        dec_name_t,
                        codec_t,
                        kf_cb,
                        ready_tx,
                        log_cb,
                    );
                }));
            })
            .map_err(|e| format!("Không tạo được luồng giải mã video: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                tx,
                running,
                frames,
                decode_us,
                decoder_name,
                active_codec,
                packet_writer,
                on_request_keyframe,
                join: Mutex::new(Some(join)),
            }),
            Ok(Err(e)) => {
                running.store(false, Ordering::Release);
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                let _ = join.join();
                Err("Khởi tạo bộ giải mã video Media Foundation quá thời gian chờ.".to_owned())
            }
        }
    }

    /// Non-blocking: writes compressed Annex-B packet into `Packet_v2` SHM (for zero-reencode
    /// MP4 recording) and queues the AU for hardware/software decode into `Video_v2` SHM.
    pub fn feed(&self, au: &VideoAu) {
        if au.data.is_empty() || !self.running.load(Ordering::Relaxed) {
            return;
        }
        let shm_codec = match au.normalized_codec() {
            CODEC_HEVC => VIDEO_CODEC_HEVC,
            _ => VIDEO_CODEC_H264,
        };
        let _ = self
            .packet_writer
            .write_packet(shm_codec, au.pts_ms.saturating_mul(1000), &au.data);
        if self.tx.try_send(au.clone()).is_err() {
            // Queue full -> ask sender for a fresh IDR rather than piling latency.
            (self.on_request_keyframe)();
        }
    }

    #[allow(dead_code)]
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn decode_us(&self) -> u64 {
        self.decode_us.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn decoder_name(&self) -> String {
        self.decoder_name
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "mf".to_owned())
    }

    #[allow(dead_code)]
    pub fn codec_label(&self) -> &'static str {
        if self.active_codec.load(Ordering::Acquire) == CODEC_HEVC {
            "hevc"
        } else {
            "h264"
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        let handle = self
            .join
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(h) = handle {
            let deadline = Instant::now() + Duration::from_millis(2_500);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        self.packet_writer.mark_stopped();
    }
}

impl Drop for DirectDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

struct D3dContext {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    staging: Option<ID3D11Texture2D>,
}

impl D3dContext {
    fn new() -> Result<Self, String> {
        unsafe {
            let levels = [D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(|e| format!("D3D11CreateDevice decode failed: {e}"))?;
            let device = device.ok_or("null d3d11 device")?;
            let ctx = ctx.ok_or("null d3d11 ctx")?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut reset_token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
                .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
            let manager = manager.ok_or("null dxgi device manager")?;
            manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| format!("ResetDevice: {e}"))?;
            Ok(Self {
                device,
                ctx,
                manager,
                staging: None,
            })
        }
    }

    unsafe fn copy_dxgi_surface_to_shm(
        &mut self,
        src_tex: &ID3D11Texture2D,
        subresource: u32,
        vis_w: u32,
        vis_h: u32,
        coded_h: u32,
        fps: u32,
        writer: &ShmVideoWriter,
    ) -> bool {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut src_desc);
        let tex_w = src_desc.Width;
        let tex_h = src_desc.Height;
        let need_new = self.staging.as_ref().map_or(true, |st| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            st.GetDesc(&mut d);
            d.Width != tex_w || d.Height != tex_h || d.Format != src_desc.Format
        });
        if need_new {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: tex_w,
                Height: tex_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: if src_desc.Format.0 == 0 { DXGI_FORMAT_NV12 } else { src_desc.Format },
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st: Option<ID3D11Texture2D> = None;
            if self.device.CreateTexture2D(&desc, None, Some(&mut st)).is_err() {
                return false;
            }
            self.staging = st;
        }
        let Some(staging) = self.staging.as_ref() else {
            return false;
        };
        let Ok(src_res) = src_tex.cast::<ID3D11Resource>() else {
            return false;
        };
        let Ok(stg_res) = staging.cast::<ID3D11Resource>() else {
            return false;
        };
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: tex_w,
            bottom: tex_h,
            back: 1,
        };
        self.ctx
            .CopySubresourceRegion(&stg_res, 0, 0, 0, 0, &src_res, subresource, Some(&src_box));
        let mut mapped = Default::default();
        if self
            .ctx
            .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .is_err()
        {
            return false;
        }
        let pitch = mapped.RowPitch as usize;
        let y_ptr = mapped.pData as *const u8;
        let uv_offset_rows = tex_h.max(coded_h) as usize;
        let uv_ptr = y_ptr.add(uv_offset_rows * pitch);
        let ok = writer.write_nv12_planes(vis_w, vis_h, fps, y_ptr, pitch, uv_ptr, pitch);
        self.ctx.Unmap(&stg_res, 0);
        ok
    }
}

struct MfVideoDecoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    provider_samples: bool,
    output_cb_size: u32,
    d3d: Option<D3dContext>,
    codec: u8,
    coded_w: u32,
    coded_h: u32,
    vis_w: u32,
    vis_h: u32,
    stride: usize,
    fps: u32,
    name: String,
}

impl MfVideoDecoder {
    fn open(codec: u8, width: u32, height: u32, fps: u32, hw_decode: bool) -> Result<Self, String> {
        let in_subtype = if codec == CODEC_HEVC {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: in_subtype,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let mut attempts: Vec<windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG> = Vec::new();
        if hw_decode {
            attempts.push(
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            );
            attempts.push(MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER);
        }
        attempts.push(MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER);

        let mut last_err = String::new();
        for flags in attempts {
            let is_hw = (flags.0 & MFT_ENUM_FLAG_HARDWARE.0) != 0;
            unsafe {
                let mut raw_ptr: *mut Option<IMFActivate> = null_mut();
                let mut count = 0u32;
                let res = MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER,
                    flags,
                    Some(&in_info),
                    Some(&out_info),
                    &mut raw_ptr,
                    &mut count,
                );
                if res.is_err() || raw_ptr.is_null() || count == 0 {
                    last_err = format!("MFTEnumEx no decoders for flags={flags:?}");
                    if !raw_ptr.is_null() {
                        CoTaskMemFree(Some(raw_ptr as *const c_void));
                    }
                    continue;
                }
                let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
                for slot in slice.iter_mut() {
                    let Some(act) = slot.take() else {
                        continue;
                    };
                    let friendly = read_friendly_name(&act).unwrap_or_else(|| "mf-video-dec".to_owned());
                    let label = if is_hw {
                        format!("hw:{friendly}")
                    } else {
                        format!("sw:{friendly}")
                    };
                    match activate_and_configure_decoder(
                        &act,
                        in_subtype,
                        codec,
                        width,
                        height,
                        fps,
                        is_hw,
                        hw_decode,
                        friendly.clone(),
                        label,
                    ) {
                        Ok(dec) => {
                            for rem in slice.iter_mut() {
                                let _ = rem.take();
                            }
                            CoTaskMemFree(Some(raw_ptr as *const c_void));
                            return Ok(dec);
                        }
                        Err(e) => last_err = format!("{friendly}: {e}"),
                    }
                }
                CoTaskMemFree(Some(raw_ptr as *const c_void));
            }
        }
        Err(if last_err.is_empty() {
            "Không tìm thấy bộ giải mã video Media Foundation phù hợp.".to_owned()
        } else {
            last_err
        })
    }

    unsafe fn refresh_output_geometry(&mut self) {
        let Ok(mt) = self.mft.GetOutputCurrentType(0) else {
            return;
        };
        if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
            let (cw, ch) = unpack_u32_pair(packed);
            if cw >= 2 && ch >= 2 {
                self.coded_w = cw;
                self.coded_h = ch;
                self.vis_w = cw;
                self.vis_h = ch;
                self.stride = cw as usize;
            }
        }
        if let Ok(raw_stride) = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
            let s = (raw_stride as i32).unsigned_abs() as usize;
            if s >= self.coded_w as usize {
                self.stride = s;
            }
        }
        let mut area = MFVideoArea::default();
        let area_bytes = std::slice::from_raw_parts_mut(
            (&mut area as *mut MFVideoArea) as *mut u8,
            std::mem::size_of::<MFVideoArea>(),
        );
        if mt
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_bytes, None)
            .is_ok()
            && area.Area.cx >= 2
            && area.Area.cy >= 2
        {
            self.vis_w = (area.Area.cx as u32).min(self.coded_w) & !1;
            self.vis_h = (area.Area.cy as u32).min(self.coded_h) & !1;
        }
        self.vis_w &= !1;
        self.vis_h &= !1;
    }

    unsafe fn select_nv12_output_type(&mut self) -> Result<(), String> {
        for idx in 0..32u32 {
            let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) else {
                break;
            };
            if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                self.mft
                    .SetOutputType(0, &mt, 0)
                    .map_err(|e| format!("SetOutputType NV12: {e}"))?;
                let out_info = self
                    .mft
                    .GetOutputStreamInfo(0)
                    .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
                self.provider_samples = (out_info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                self.output_cb_size = out_info.cbSize.max(self.coded_w * self.coded_h * 3 / 2);
                self.refresh_output_geometry();
                return Ok(());
            }
        }
        Err("Decoder MFT does not expose NV12 output".to_owned())
    }

    fn decode_au(&mut self, au: &VideoAu, writer: &ShmVideoWriter) -> Result<u64, String> {
        let mut emitted = 0u64;
        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(au.data.len() as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer dec in: {e}"))?;
            let mut ptr = null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("Buffer Lock dec in: {e}"))?;
            copy_nonoverlapping(au.data.as_ptr(), ptr, au.data.len());
            let _ = buf.Unlock();
            buf.SetCurrentLength(au.data.len() as u32)
                .map_err(|e| format!("SetCurrentLength dec in: {e}"))?;

            let sample: IMFSample = MFCreateSample()
                .map_err(|e| format!("MFCreateSample dec in: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer dec in: {e}"))?;
            let _ = sample.SetSampleTime((au.pts_ms as i64).saturating_mul(10_000));

            if self.is_async {
                let ev_gen = self
                    .event_gen
                    .clone()
                    .ok_or("Async decoder missing IMFMediaEventGenerator")?;
                for _ in 0..32 {
                    let ev = ev_gen
                        .GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| format!("dec GetEvent: {e}"))?;
                    let kind = MF_EVENT_TYPE(ev.GetType().map_err(|e| format!("dec ev.GetType: {e}"))? as i32);
                    if kind == METransformHaveOutput {
                        if self.pull_one_output(writer)? {
                            emitted += 1;
                        }
                    } else if kind == METransformNeedInput {
                        self.mft
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| format!("async dec ProcessInput: {e}"))?;
                        break;
                    }
                }
            } else {
                match self.mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => {}
                    Err(e) => return Err(format!("sync dec ProcessInput: {e}")),
                }
                for _ in 0..8 {
                    match self.pull_one_output(writer) {
                        Ok(true) => emitted += 1,
                        Ok(false) => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(emitted)
    }

    unsafe fn pull_one_output(&mut self, writer: &ShmVideoWriter) -> Result<bool, String> {
        for _attempt in 0..2 {
            let provided = if self.provider_samples {
                None
            } else {
                let out_buf: IMFMediaBuffer =
                    MFCreateMemoryBuffer(self.output_cb_size.max(self.coded_w * self.coded_h * 3 / 2))
                        .map_err(|e| format!("MFCreateMemoryBuffer dec out: {e}"))?;
                let out_sample: IMFSample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample dec out: {e}"))?;
                out_sample
                    .AddBuffer(&out_buf)
                    .map_err(|e| format!("AddBuffer dec out: {e}"))?;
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
                    if let Some(sample) = maybe_sample {
                        let ok = self.write_sample_to_shm(&sample, writer);
                        return Ok(ok);
                    }
                    return Ok(false);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_nv12_output_type()?;
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) => return Err(format!("dec ProcessOutput: {e}")),
            }
        }
        Ok(false)
    }

    unsafe fn write_sample_to_shm(&mut self, sample: &IMFSample, writer: &ShmVideoWriter) -> bool {
        let vis_w = self.vis_w.max(2) & !1;
        let vis_h = self.vis_h.max(2) & !1;
        let coded_h = self.coded_h.max(vis_h);

        // 1. Check DXGI GPU surface first (D3D11VA hardware decoder).
        if let Ok(buf) = sample.GetBufferByIndex(0) {
            if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
                let mut raw_tex: *mut c_void = null_mut();
                if dxgi_buf
                    .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                    .is_ok()
                    && !raw_tex.is_null()
                {
                    let tex = ID3D11Texture2D::from_raw(raw_tex);
                    if let Ok(subres) = dxgi_buf.GetSubresourceIndex() {
                        if let Some(ref mut d3d) = self.d3d {
                            return d3d.copy_dxgi_surface_to_shm(
                                &tex, subres, vis_w, vis_h, coded_h, self.fps, writer,
                            );
                        }
                    }
                }
            }
            // 2. Check IMF2DBuffer (common on software & system-memory MFT outputs).
            if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
                let mut ptr = null_mut();
                let mut pitch = 0i32;
                if buf2d.Lock2D(&mut ptr, &mut pitch).is_ok() && !ptr.is_null() && pitch > 0 {
                    let stride = pitch as usize;
                    let y_ptr = ptr as *const u8;
                    let uv_ptr = y_ptr.add((coded_h as usize) * stride);
                    let ok = writer.write_nv12_planes(vis_w, vis_h, self.fps, y_ptr, stride, uv_ptr, stride);
                    let _ = buf2d.Unlock2D();
                    return ok;
                }
            }
        }

        // 3. Fallback: contiguous buffer lock.
        if let Ok(contig) = sample.ConvertToContiguousBuffer() {
            let mut ptr = null_mut();
            let mut len = 0u32;
            if contig.Lock(&mut ptr, None, Some(&mut len)).is_ok() && !ptr.is_null() {
                let stride = self.stride.max(self.coded_w as usize).max(vis_w as usize);
                let needed = stride * ((coded_h as usize) + (vis_h as usize) / 2);
                let ok = if (len as usize) >= needed {
                    let y_ptr = ptr as *const u8;
                    let uv_ptr = y_ptr.add((coded_h as usize) * stride);
                    writer.write_nv12_planes(vis_w, vis_h, self.fps, y_ptr, stride, uv_ptr, stride)
                } else {
                    false
                };
                let _ = contig.Unlock();
                return ok;
            }
        }
        false
    }
}

impl Drop for MfVideoDecoder {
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
unsafe fn activate_and_configure_decoder(
    act: &IMFActivate,
    in_subtype: windows::core::GUID,
    codec: u8,
    width: u32,
    height: u32,
    fps: u32,
    is_hw: bool,
    want_d3d: bool,
    friendly: String,
    mut name: String,
) -> Result<MfVideoDecoder, String> {
    let mft: IMFTransform = act
        .ActivateObject()
        .map_err(|e| format!("ActivateObject: {e}"))?;

    let mut is_async = false;
    let mut d3d11_aware = false;
    if let Ok(attrs) = mft.GetAttributes() {
        if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            is_async = true;
        }
        d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
    }
    if let Ok(api) = mft.cast::<ICodecAPI>() {
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
    }
    let event_gen = if is_async {
        mft.cast::<IMFMediaEventGenerator>().ok()
    } else {
        None
    };

    let mut d3d = None;
    if want_d3d && (is_hw || d3d11_aware) {
        if let Ok(ctx) = D3dContext::new() {
            let raw_mgr = ctx.manager.as_raw() as usize;
            if mft
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                .is_ok()
            {
                d3d = Some(ctx);
                name = format!("d3d11va:{friendly}");
            }
        }
    }

    let in_mt: IMFMediaType = MFCreateMediaType().map_err(|e| format!("in MFCreateMediaType: {e}"))?;
    in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
    in_mt.SetGUID(&MF_MT_SUBTYPE, &in_subtype).map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
        .map_err(|e| e.to_string())?;
    in_mt
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| e.to_string())?;
    mft.SetInputType(0, &in_mt, 0)
        .map_err(|e| format!("dec SetInputType: {e}"))?;

    let mut dec = MfVideoDecoder {
        mft,
        event_gen,
        is_async,
        provider_samples: false,
        output_cb_size: (width * height * 3 / 2).max(1024 * 1024),
        d3d,
        codec,
        coded_w: width,
        coded_h: height,
        vis_w: width,
        vis_h: height,
        stride: width as usize,
        fps,
        name,
    };
    dec.select_nv12_output_type()?;
    let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    Ok(dec)
}

#[allow(clippy::too_many_arguments)]
fn decode_thread(
    rx: mpsc::Receiver<VideoAu>,
    initial_codec: u8,
    width: u32,
    height: u32,
    fps: u32,
    hw_decode: bool,
    video_shm_name: Option<String>,
    running: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    decode_us: Arc<AtomicU64>,
    decoder_name_slot: Arc<Mutex<String>>,
    active_codec_slot: Arc<AtomicU8>,
    on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let co_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    if let Err(e) = unsafe { MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET) } {
        let _ = ready_tx.send(Err(format!("MFStartup decode failed: {e}")));
        if co_ok {
            unsafe {
                CoUninitialize();
            }
        }
        return;
    }

    let writer = match &video_shm_name {
        Some(name) => ShmVideoWriter::open_named(name),
        None => ShmVideoWriter::open_default(),
    };
    let writer = match writer {
        Ok(w) => w,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("Không mở được Video SHM: {e}")));
            unsafe {
                let _ = MFShutdown();
                if co_ok {
                    CoUninitialize();
                }
            }
            return;
        }
    };

    let mut dec = match MfVideoDecoder::open(initial_codec, width, height, fps, hw_decode) {
        Ok(d) => d,
        Err(e) if initial_codec == CODEC_HEVC => {
            on_log(format!(
                "Máy nhận chưa có bộ giải mã HEVC ({e}); tự chuyển sang khởi tạo H.264."
            ));
            match MfVideoDecoder::open(CODEC_H264, width, height, fps, hw_decode) {
                Ok(d) => d,
                Err(e2) => {
                    let _ = ready_tx.send(Err(e2));
                    unsafe {
                        let _ = MFShutdown();
                        if co_ok {
                            CoUninitialize();
                        }
                    }
                    return;
                }
            }
        }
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
    if let Ok(mut g) = decoder_name_slot.lock() {
        *g = dec.name.clone();
    }
    active_codec_slot.store(dec.codec, Ordering::Release);
    on_log(format!(
        "Bộ giải mã video trực tiếp: {} ({}x{}@{}, không Moonlight, không FFmpeg)",
        dec.name, width, height, fps
    ));
    let _ = ready_tx.send(Ok(()));

    let mut waiting_for_idr = true;
    let mut last_kf_req = Instant::now() - Duration::from_secs(1);
    let mut announced = false;
    let mut hw_failed_fallback = false;

    while running.load(Ordering::Acquire) {
        let au = match rx.recv_timeout(Duration::from_millis(120)) {
            Ok(au) => au,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let au_codec = au.normalized_codec();
        if au_codec != dec.codec {
            if let Ok(new_dec) = MfVideoDecoder::open(
                au_codec,
                au.width.max(2) as u32,
                au.height.max(2) as u32,
                fps,
                hw_decode && !hw_failed_fallback,
            ) {
                on_log(format!("Chuyển bộ giải mã -> {}", new_dec.name));
                if let Ok(mut g) = decoder_name_slot.lock() {
                    *g = new_dec.name.clone();
                }
                active_codec_slot.store(new_dec.codec, Ordering::Release);
                dec = new_dec;
                waiting_for_idr = true;
            }
        }
        if waiting_for_idr {
            if !au.keyframe {
                if last_kf_req.elapsed() >= Duration::from_millis(500) {
                    last_kf_req = Instant::now();
                    (on_request_keyframe)();
                }
                continue;
            }
            waiting_for_idr = false;
        }
        let dec_t0 = Instant::now();
        match dec.decode_au(&au, &writer) {
            Ok(count) => {
                if count > 0 {
                    let us = dec_t0.elapsed().as_micros() as u64;
                    let prev = decode_us.load(Ordering::Relaxed);
                    let next = if prev == 0 { us } else { (prev * 7 + us) / 8 };
                    decode_us.store(next, Ordering::Relaxed);
                    frames.fetch_add(count, Ordering::Relaxed);
                    if !announced {
                        announced = true;
                        on_log(format!(
                            "Video trực tiếp đã giải mã: {}x{}@{} ({} -> Video SHM)",
                            dec.vis_w, dec.vis_h, fps, dec.name
                        ));
                    }
                }
            }
            Err(e) => {
                // Mid-stream resolution change on a keyframe: reopen decoder at the new dimensions and retry once.
                let new_w = au.width as u32;
                let new_h = au.height as u32;
                if au.keyframe && new_w >= 2 && new_h >= 2 && (new_w != dec.vis_w || new_h != dec.vis_h) {
                    if let Ok(mut resized_dec) = MfVideoDecoder::open(
                        au_codec,
                        new_w,
                        new_h,
                        fps,
                        hw_decode && !hw_failed_fallback,
                    ) {
                        if let Ok(count) = resized_dec.decode_au(&au, &writer) {
                            on_log(format!(
                                "Đổi độ phân giải luồng -> {}x{} ({})",
                                new_w, new_h, resized_dec.name
                            ));
                            if let Ok(mut g) = decoder_name_slot.lock() {
                                *g = resized_dec.name.clone();
                            }
                            active_codec_slot.store(resized_dec.codec, Ordering::Release);
                            dec = resized_dec;
                            if count > 0 {
                                frames.fetch_add(count, Ordering::Relaxed);
                            }
                            continue;
                        }
                    }
                }
                if hw_decode
                    && !hw_failed_fallback
                    && (dec.name.starts_with("hw:") || dec.name.starts_with("d3d11va:"))
                {
                    on_log(format!(
                        "HW decode gặp lỗi ({e}); chuyển sang giải mã phần mềm Media Foundation."
                    ));
                    hw_failed_fallback = true;
                    if let Ok(sw_dec) = MfVideoDecoder::open(
                        au_codec,
                        au.width.max(2) as u32,
                        au.height.max(2) as u32,
                        fps,
                        false,
                    ) {
                        if let Ok(mut g) = decoder_name_slot.lock() {
                            *g = sw_dec.name.clone();
                        }
                        active_codec_slot.store(sw_dec.codec, Ordering::Release);
                        dec = sw_dec;
                        waiting_for_idr = true;
                        (on_request_keyframe)();
                    }
                } else {
                    on_log(format!("Lỗi giải mã video trực tiếp: {e}"));
                    waiting_for_idr = true;
                    if last_kf_req.elapsed() >= Duration::from_millis(500) {
                        last_kf_req = Instant::now();
                        (on_request_keyframe)();
                    }
                }
            }
        }
    }

    drop(dec);
    writer.mark_stopped();
    unsafe {
        let _ = MFShutdown();
        if co_ok {
            CoUninitialize();
        }
    }
}

#[cfg(all(test, feature = "sender"))]
mod tests {
    use super::*;
    use crate::direct::{DirectClient, DirectServer};
    use crate::direct_encoder::{DirectEncoder, DirectEncoderOpts};
    use lanstream_shm::{PacketReadCursor, ShmPacketReader, ShmVideoReader};

    #[test]
    fn direct_end_to_end_native_gpu_pipeline() {
        let pid = std::process::id();
        let video_shm = format!("Local\\LANStream_Test_Video_{pid}");
        let packet_shm = format!("Local\\LANStream_Test_Packet_{pid}");

        let video_reader = ShmVideoReader::open_named(&video_shm).expect("open test video shm");
        let packet_reader = ShmPacketReader::open_named(&packet_shm).expect("open test packet shm");
        let mut pkt_cursor = PacketReadCursor::default();

        let enc_kf = Arc::new(AtomicBool::new(true));
        let srv_kf = Arc::clone(&enc_kf);
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let log_srv = Arc::clone(&logs);
        let server = DirectServer::start_with_keyframe_cb(
            0,
            Arc::new(move || {
                srv_kf.store(true, Ordering::Release);
            }),
            Arc::new(move |m| {
                log_srv.lock().unwrap().push(m);
            }),
        )
        .expect("start direct server");
        let port = server.local_port();

        let opts = DirectEncoderOpts {
            display_name: String::new(),
            encoder_gpu: String::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 12_000,
            codec: "h264",
            prefer_hardware: true,
        };
        let is_ci = std::env::var_os("CI").is_some();
        let log_enc = Arc::clone(&logs);
        let mut encoder = match DirectEncoder::start_with_keyframe_flag(
            &opts,
            server.publisher(),
            enc_kf,
            Arc::new(move |m| {
                log_enc.lock().unwrap().push(m);
            }),
        ) {
            Ok(enc) => enc,
            Err(e) if is_ci => {
                eprintln!("[CI] skipping native MF GPU E2E (encoder unavailable): {e}");
                server.stop();
                return;
            }
            Err(e) => panic!("start native MF encoder: {e}"),
        };

        let cli_kf = Arc::new(AtomicBool::new(false));
        let dec_kf = Arc::clone(&cli_kf);
        let log_dec = Arc::clone(&logs);
        let decoder = match DirectDecoder::start_with_shm(
            "h264",
            1920,
            1080,
            60,
            true,
            Some(video_shm.clone()),
            Some(packet_shm.clone()),
            Arc::new(move || {
                dec_kf.store(true, Ordering::Release);
            }),
            Arc::new(move |m| {
                log_dec.lock().unwrap().push(m);
            }),
        ) {
            Ok(dec) => Arc::new(dec),
            Err(e) if is_ci => {
                eprintln!("[CI] skipping native MF GPU E2E (decoder unavailable): {e}");
                encoder.stop();
                server.stop();
                return;
            }
            Err(e) => panic!("start native MF decoder: {e}"),
        };

        let dec_au = Arc::clone(&decoder);
        let client = DirectClient::start_with_keyframe_flag(
            "127.0.0.1".to_owned(),
            port,
            cli_kf,
            Arc::new(move |au| {
                dec_au.feed(&au);
            }),
        );

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut pkt_buf = Vec::new();
        let mut pkt_count = 0u64;
        while Instant::now() < deadline {
            while let Some(_meta) = packet_reader.read_next(&mut pkt_cursor, &mut pkt_buf) {
                pkt_count += 1;
            }
            if decoder.frames() >= 30 && pkt_count >= 15 {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        // Request an explicit keyframe mid-stream and wait for a few more frames.
        let before_frames = decoder.frames();
        client.request_keyframe();
        let kf_deadline = Instant::now() + Duration::from_secs(2);
        while decoder.frames() <= before_frames && Instant::now() < kf_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        while let Some(_meta) = packet_reader.read_next(&mut pkt_cursor, &mut pkt_buf) {
            pkt_count += 1;
        }

        let tel = video_reader.peek_telemetry();
        let enc_frames = encoder.frames_encoded();
        let dec_frames = decoder.frames();
        let enc_name = encoder.encoder_name();
        let zero_copy = encoder.is_gpu_zero_copy();
        let udp_active = client.is_udp_active();
        let fec_sent = server.fec_packets_sent();
        let rtt_ms = client.rtt_ms();
        let diag = logs.lock().unwrap().join("\n");

        client.stop();
        decoder.stop();
        encoder.stop();
        server.stop();

        assert!(
            udp_active,
            "expected UDP+FEC direct transport to activate on loopback (enc={enc_name}, zc={zero_copy}, fec_sent={fec_sent}, rtt={rtt_ms}ms)\nlogs:\n{diag}"
        );
        assert!(
            enc_frames >= 15,
            "encoder '{enc_name}' (zc={zero_copy}) produced too few frames: {enc_frames}\nlogs:\n{diag}"
        );
        assert!(
            pkt_count >= 15,
            "packet SHM received too few packets: {pkt_count}\nlogs:\n{diag}"
        );
        assert!(
            dec_frames >= 15 && tel.active,
            "decoder produced {dec_frames} frames, telemetry={tel:?}\nlogs:\n{diag}"
        );
        assert_eq!(tel.width, 1920, "unexpected decoded width: {tel:?}");
        assert_eq!(tel.height, 1080, "unexpected decoded height: {tel:?}");
        assert!(
            !video_reader.peek_telemetry().active,
            "test video SHM should be marked stopped after shutdown"
        );
    }
}
