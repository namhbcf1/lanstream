#![allow(non_snake_case, non_camel_case_types, dead_code)]

use lanstream_shm::{AudioSmoothState, ShmAudioReader, AUDIO_SAMPLE_RATE};
use std::ffi::c_void;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C, packed(2))]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    wFormatTag: u16,
    nChannels: u16,
    nSamplesPerSec: u32,
    nAvgBytesPerSec: u32,
    nBlockAlign: u16,
    wBitsPerSample: u16,
    cbSize: u16,
}

const CLSID_MMDEVICE_ENUMERATOR: Guid = Guid {
    data1: 0xbcde0395,
    data2: 0xe52f,
    data3: 0x467c,
    data4: [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e],
};
const IID_IMMDEVICE_ENUMERATOR: Guid = Guid {
    data1: 0xa95664d2,
    data2: 0x9614,
    data3: 0x4f35,
    data4: [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
};
const IID_IAUDIO_CLIENT: Guid = Guid {
    data1: 0x1cb9ad4c,
    data2: 0xdbfa,
    data3: 0x4c32,
    data4: [0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2],
};
const IID_IAUDIO_RENDER_CLIENT: Guid = Guid {
    data1: 0xf294acfc,
    data2: 0x3146,
    data3: 0x4483,
    data4: [0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2],
};

const CLSCTX_ALL: u32 = 0x17;
const COINIT_MULTITHREADED: u32 = 0x0;
const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
const AUDCLNT_E_DEVICE_INVALIDATED: i32 = -2004287484; // 0x88890004
const WASAPI_BUFFER_100NS: i64 = 500_000; // 50 ms shared ring
const WASAPI_TARGET_QUEUE_FRAMES: u32 = 960; // 20 ms at 48 kHz
const MAX_TICK_FRAMES: usize = 2_400; // 50 ms cap

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pvReserved: *const c_void, dwCoInit: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const Guid,
        pUnkOuter: *const c_void,
        dwClsContext: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

struct TimePeriodGuard(u32);
impl TimePeriodGuard {
    fn new(period_ms: u32) -> Self {
        unsafe {
            let _ = timeBeginPeriod(period_ms);
        }
        Self(period_ms)
    }
}
impl Drop for TimePeriodGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(self.0);
        }
    }
}

unsafe fn com_release(ptr: *mut c_void) {
    if !ptr.is_null() {
        let vt = *(ptr as *const *const *const c_void);
        let rel: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vt.add(2));
        let _ = rel(ptr);
    }
}

fn to_wide_z(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    w
}

/// Applies gain (`0..=300%`) or mute with gentle soft-limiting above ~0.90 FS
/// so quiet Machine 1 game audio can be boosted safely into the virtual mic.
/// Returns peak level scaled to `0..=1000` (permille of full scale).
pub fn apply_gain_and_peak_i16(samples: &mut [i16], gain_pct: u32, muted: bool) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    if muted || gain_pct == 0 {
        samples.fill(0);
        return 0;
    }
    let gain = (gain_pct.min(300) as f32) / 100.0;
    let mut peak = 0i32;
    if gain_pct == 100 {
        for &s in samples.iter() {
            let a = (s as i32).abs();
            if a > peak {
                peak = a;
            }
        }
    } else {
        for s in samples.iter_mut() {
            let scaled = (*s as f32) * gain;
            let out_f = if scaled.abs() > 29_490.0 {
                let sign = scaled.signum();
                let excess = (scaled.abs() - 29_490.0) / 3_277.0;
                sign * (29_490.0 + 3_277.0 * excess.tanh())
            } else {
                scaled
            };
            let v = out_f.round().clamp(-32_767.0, 32_767.0) as i16;
            *s = v;
            let a = (v as i32).abs();
            if a > peak {
                peak = a;
            }
        }
    }
    ((peak as u32).saturating_mul(1000) / 32_767).min(1000)
}

pub fn peak_permille_to_db(permille: u32) -> f32 {
    if permille == 0 {
        return -96.0;
    }
    let lin = (permille.min(1000) as f32) / 1000.0;
    (20.0 * lin.log10()).max(-96.0)
}

struct SharedState {
    stop: AtomicBool,
    target_gen: AtomicU64,
    gain_pct: AtomicU32,
    muted: AtomicBool,
    peak_permille: AtomicU32,
    active_output: AtomicBool,
    target_id: Mutex<Option<String>>,
    status_line: Mutex<String>,
}

pub struct MicBridgeHandle {
    shared: Arc<SharedState>,
    worker: Option<JoinHandle<()>>,
}

impl MicBridgeHandle {
    pub fn spawn(initial_target_id: Option<String>, gain_pct: u32, muted: bool) -> Self {
        let shared = Arc::new(SharedState {
            stop: AtomicBool::new(false),
            target_gen: AtomicU64::new(1),
            gain_pct: AtomicU32::new(gain_pct.clamp(0, 300)),
            muted: AtomicBool::new(muted),
            peak_permille: AtomicU32::new(0),
            active_output: AtomicBool::new(false),
            target_id: Mutex::new(initial_target_id),
            status_line: Mutex::new("Chờ cáp ảo rảnh".to_owned()),
        });
        let st = Arc::clone(&shared);
        let worker = thread::spawn(move || run_bridge_thread(st));
        Self {
            shared,
            worker: Some(worker),
        }
    }

    pub fn set_target_id(&self, new_id: Option<String>) {
        if let Ok(mut g) = self.shared.target_id.lock() {
            if *g != new_id {
                *g = new_id;
                self.shared.target_gen.fetch_add(1, Ordering::Release);
            }
        }
    }

    pub fn set_gain_pct(&self, gain_pct: u32) {
        self.shared
            .gain_pct
            .store(gain_pct.clamp(0, 300), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn peak_permille(&self) -> u32 {
        self.shared.peak_permille.load(Ordering::Relaxed)
    }

    pub fn is_output_active(&self) -> bool {
        self.shared.active_output.load(Ordering::Relaxed)
    }

    pub fn status_line(&self) -> String {
        self.shared
            .status_line
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for MicBridgeHandle {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn set_status(st: &SharedState, msg: &str) {
    if let Ok(mut g) = st.status_line.lock() {
        if *g != msg {
            *g = msg.to_owned();
        }
    }
}

struct WasapiRenderSink {
    client: *mut c_void,
    render: *mut c_void,
    buffer_frames: u32,
}

impl WasapiRenderSink {
    unsafe fn open_by_id(endpoint_id: &str) -> Result<Self, i32> {
        let mut enumerator: *mut c_void = null_mut();
        let hr = CoCreateInstance(
            &CLSID_MMDEVICE_ENUMERATOR,
            null(),
            CLSCTX_ALL,
            &IID_IMMDEVICE_ENUMERATOR,
            &mut enumerator,
        );
        if hr < 0 || enumerator.is_null() {
            return Err(hr);
        }

        let e_vt = *(enumerator as *const *const *const c_void);
        let get_device: extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32 =
            std::mem::transmute(*e_vt.add(5));
        let id_w = to_wide_z(endpoint_id);
        let mut device: *mut c_void = null_mut();
        let hr_dev = get_device(enumerator, id_w.as_ptr(), &mut device);
        com_release(enumerator);
        if hr_dev < 0 || device.is_null() {
            return Err(hr_dev);
        }

        let d_vt = *(device as *const *const *const c_void);
        let activate: extern "system" fn(
            *mut c_void,
            *const Guid,
            u32,
            *const c_void,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(*d_vt.add(3));
        let mut client: *mut c_void = null_mut();
        let hr_act = activate(device, &IID_IAUDIO_CLIENT, CLSCTX_ALL, null(), &mut client);
        com_release(device);
        if hr_act < 0 || client.is_null() {
            return Err(hr_act);
        }

        let wfx = WaveFormatEx {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: AUDIO_SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let c_vt = *(client as *const *const *const c_void);
        let init: extern "system" fn(
            *mut c_void,
            u32,
            u32,
            i64,
            i64,
            *const WaveFormatEx,
            *const Guid,
        ) -> i32 = std::mem::transmute(*c_vt.add(3));
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let hr_init = init(
            client,
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            WASAPI_BUFFER_100NS,
            0,
            &wfx,
            null(),
        );
        if hr_init < 0 {
            com_release(client);
            return Err(hr_init);
        }

        let get_buf_size: extern "system" fn(*mut c_void, *mut u32) -> i32 =
            std::mem::transmute(*c_vt.add(4));
        let mut buffer_frames = 0u32;
        let hr_sz = get_buf_size(client, &mut buffer_frames);
        if hr_sz < 0 || buffer_frames == 0 {
            com_release(client);
            return Err(hr_sz);
        }

        let get_svc: extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
            std::mem::transmute(*c_vt.add(14));
        let mut render: *mut c_void = null_mut();
        let hr_svc = get_svc(client, &IID_IAUDIO_RENDER_CLIENT, &mut render);
        if hr_svc < 0 || render.is_null() {
            com_release(client);
            return Err(hr_svc);
        }

        let start: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*c_vt.add(10));
        let hr_st = start(client);
        if hr_st < 0 {
            com_release(render);
            com_release(client);
            return Err(hr_st);
        }

        Ok(Self {
            client,
            render,
            buffer_frames,
        })
    }

    unsafe fn current_padding(&self) -> Result<u32, i32> {
        let c_vt = *(self.client as *const *const *const c_void);
        let get_pad: extern "system" fn(*mut c_void, *mut u32) -> i32 =
            std::mem::transmute(*c_vt.add(6));
        let mut pad = 0u32;
        let hr = get_pad(self.client, &mut pad);
        if hr < 0 {
            Err(hr)
        } else {
            Ok(pad)
        }
    }

    unsafe fn write_frames(&self, frames: u32, pcm_stereo_i16: &[i16], silent: bool) -> Result<(), i32> {
        if frames == 0 {
            return Ok(());
        }
        let r_vt = *(self.render as *const *const *const c_void);
        let get_buf: extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32 =
            std::mem::transmute(*r_vt.add(3));
        let rel_buf: extern "system" fn(*mut c_void, u32, u32) -> i32 =
            std::mem::transmute(*r_vt.add(4));
        let mut dst: *mut u8 = null_mut();
        let hr = get_buf(self.render, frames, &mut dst);
        if hr < 0 {
            return Err(hr);
        }
        let flags = if silent || dst.is_null() {
            AUDCLNT_BUFFERFLAGS_SILENT
        } else {
            let copy_samples = (frames as usize) * 2;
            let bytes = copy_samples * 2;
            if pcm_stereo_i16.len() >= copy_samples {
                copy_nonoverlapping(pcm_stereo_i16.as_ptr() as *const u8, dst, bytes);
                0
            } else {
                AUDCLNT_BUFFERFLAGS_SILENT
            }
        };
        let hr_rel = rel_buf(self.render, frames, flags);
        if hr_rel < 0 {
            Err(hr_rel)
        } else {
            Ok(())
        }
    }
}

impl Drop for WasapiRenderSink {
    fn drop(&mut self) {
        unsafe {
            if !self.client.is_null() {
                let c_vt = *(self.client as *const *const *const c_void);
                let stop: extern "system" fn(*mut c_void) -> i32 =
                    std::mem::transmute(*c_vt.add(11));
                let _ = stop(self.client);
            }
            com_release(self.render);
            com_release(self.client);
            self.render = null_mut();
            self.client = null_mut();
        }
    }
}

fn run_bridge_thread(shared: Arc<SharedState>) {
    let _timer_guard = TimePeriodGuard::new(1);
    let co = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED) };
    let need_uninit = co == 0 || co == 1;

    let mut shm = ShmAudioReader::open_default().ok();
    let mut audio_st = AudioSmoothState::default();
    let mut scratch = vec![0i16; MAX_TICK_FRAMES * 2];
    let mut sink: Option<WasapiRenderSink> = None;
    let mut opened_gen = 0u64;
    let mut retry_after_ms = 0u64;
    let mut last_mute_hb_ms = 0u64;
    let mut pin_mute_active = false;
    let mut smoothed_peak = 0.0f32;

    while !shared.stop.load(Ordering::Acquire) {
        let cur_gen = shared.target_gen.load(Ordering::Acquire);
        let target = shared.target_id.lock().ok().and_then(|g| g.clone());
        if shm.is_none() {
            shm = ShmAudioReader::open_default().ok();
        }
        let hb_now = lanstream_shm::now_tick_ms();
        if let Some(ref r) = shm {
            if target.is_some() {
                if !pin_mute_active || hb_now.saturating_sub(last_mute_hb_ms) >= 250 {
                    r.set_vcam_pin_muted(true);
                    last_mute_hb_ms = hb_now;
                    pin_mute_active = true;
                }
            } else if pin_mute_active {
                r.set_vcam_pin_muted(false);
                pin_mute_active = false;
                last_mute_hb_ms = 0;
            }
        }

        if target.is_none() {
            if sink.take().is_some() {
                audio_st = AudioSmoothState::default();
            }
            opened_gen = cur_gen;
            shared.active_output.store(false, Ordering::Relaxed);
            shared.peak_permille.store(0, Ordering::Relaxed);
            smoothed_peak = 0.0;
            set_status(&shared, "Chưa chọn cáp ảo đầu ra");
            thread::sleep(Duration::from_millis(80));
            continue;
        }

        let target_id = target.unwrap();
        let now_ms = lanstream_shm::now_tick_ms();
        if sink.is_none() || opened_gen != cur_gen {
            if opened_gen != cur_gen {
                sink = None;
                retry_after_ms = 0;
                audio_st = AudioSmoothState::default();
            }
            if now_ms >= retry_after_ms {
                match unsafe { WasapiRenderSink::open_by_id(&target_id) } {
                    Ok(s) => {
                        opened_gen = cur_gen;
                        sink = Some(s);
                        shared.active_output.store(true, Ordering::Relaxed);
                        set_status(&shared, "Đang đẩy tiếng Máy 1 vào Micro");
                    }
                    Err(hr) => {
                        opened_gen = cur_gen;
                        retry_after_ms = now_ms + 750;
                        shared.active_output.store(false, Ordering::Relaxed);
                        set_status(
                            &shared,
                            &format!("Lỗi mở cáp ảo (hr=0x{:08X}), đang thử lại...", hr as u32),
                        );
                    }
                }
            }
            if sink.is_none() {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        }

        if shm.is_none() {
            shm = ShmAudioReader::open_default().ok();
        }

        let mut drop_sink = false;
        if let Some(ref s) = sink {
            match unsafe { s.current_padding() } {
                Ok(pad) => {
                    let target_q = WASAPI_TARGET_QUEUE_FRAMES.min(s.buffer_frames);
                    let free = s.buffer_frames.saturating_sub(pad);
                    let want = target_q.saturating_sub(pad).min(free).min(MAX_TICK_FRAMES as u32);
                    if want > 0 {
                        let sample_cnt = (want as usize) * 2;
                        let is_live = if let Some(ref r) = shm {
                            r.read_s16_stereo_smooth(&mut audio_st, &mut scratch[..sample_cnt]).0
                        } else {
                            scratch[..sample_cnt].fill(0);
                            false
                        };
                        let muted = shared.muted.load(Ordering::Relaxed);
                        let gain_pct = shared.gain_pct.load(Ordering::Relaxed);
                        let tick_peak = if is_live {
                            apply_gain_and_peak_i16(&mut scratch[..sample_cnt], gain_pct, muted)
                        } else {
                            scratch[..sample_cnt].fill(0);
                            0
                        };
                        let tp = tick_peak as f32;
                        if tp >= smoothed_peak {
                            smoothed_peak = tp;
                        } else {
                            smoothed_peak = (smoothed_peak * 0.82).max(tp);
                        }
                        shared
                            .peak_permille
                            .store(smoothed_peak.round() as u32, Ordering::Relaxed);
                        let silent = !is_live || muted || gain_pct == 0;
                        if let Err(hr) = unsafe { s.write_frames(want, &scratch[..sample_cnt], silent) } {
                            if hr == AUDCLNT_E_DEVICE_INVALIDATED || hr < 0 {
                                drop_sink = true;
                            }
                        }
                    }
                }
                Err(hr) => {
                    if hr == AUDCLNT_E_DEVICE_INVALIDATED || hr < 0 {
                        drop_sink = true;
                    }
                }
            }
        }

        if drop_sink {
            sink = None;
            retry_after_ms = lanstream_shm::now_tick_ms() + 500;
            shared.active_output.store(false, Ordering::Relaxed);
            shared.peak_permille.store(0, Ordering::Relaxed);
            smoothed_peak = 0.0;
            set_status(&shared, "Thiết bị cáp ảo vừa đổi, đang kết nối lại...");
        } else {
            thread::sleep(Duration::from_millis(8));
        }
    }

    drop(sink);
    if let Some(ref r) = shm {
        r.set_vcam_pin_muted(false);
    }
    shared.active_output.store(false, Ordering::Relaxed);
    shared.peak_permille.store(0, Ordering::Relaxed);
    if need_uninit {
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_soft_clip_and_mute_behave_safely() {
        let mut s = vec![1000i16, -1000, 0, 0];
        let p_unity = apply_gain_and_peak_i16(&mut s, 100, false);
        assert_eq!(s, vec![1000, -1000, 0, 0]);
        assert!((29..=32).contains(&p_unity));

        let mut boost = vec![1000i16, -2000, 20_000, -20_000];
        let p_boost = apply_gain_and_peak_i16(&mut boost, 250, false);
        assert_eq!(boost[0], 2500);
        assert_eq!(boost[1], -5000);
        // 20_000 * 2.5 = 50_000 -> soft limited cleanly under i16::MAX
        assert!(boost[2] > 29_490);
        assert!(boost[3] < -29_490);
        assert!(p_boost >= 900 && p_boost <= 1000);

        apply_gain_and_peak_i16(&mut boost, 200, true);
        assert!(boost.iter().all(|&x| x == 0));
        assert_eq!(peak_permille_to_db(0), -96.0);
        assert!((peak_permille_to_db(1000) - 0.0).abs() < 0.01);
        assert!((peak_permille_to_db(500) - (-6.02)).abs() < 0.1);
    }
}
