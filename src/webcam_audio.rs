//! Webcam microphone capture for the sender (Máy 1).
//!
//! Finds the WASAPI input device that belongs to the selected webcam (never the
//! laptop/default mic), captures it with cpal 0.15, down-mixes to mono, resamples
//! to 48 kHz, runs the voice-only DSP chain (`voice_dsp::VoiceChain`) on exact
//! 480-sample frames and delivers the processed frames through `on_voice`.
//!
//! The cpal stream lives on a dedicated thread so [`WebcamMic`] is `Send` and
//! `stop()` never blocks the UI thread for more than ~1 s.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::voice_dsp::{VoiceChain, VoiceDspParams, VOICE_FRAME, VOICE_SR};

/// Input frames fed to the resampler per chunk (bounds the resampler scratch).
const INPUT_CHUNK: usize = 512;

/// List all capture device names from the default host (WASAPI on Windows).
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut names: Vec<String> = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

/// Words in a webcam's friendly name that do NOT identify the device model.
const GENERIC_WEBCAM_TOKENS: &[&str] = &[
    "streamcamera", "stream", "camera", "cam", "webcam", "web", "usb", "usb2", "usb3", "2k", "4k",
    "5k", "1080p", "720p", "hd", "fhd", "uhd", "uvc", "video", "pc", "full", "high", "definition",
    "digital", "integrated", "internal", "builtin", "built", "in", "laptop", "notebook", "for",
    "and", "with", "the", "new", "edition", "fps", "60fps", "30fps",
];

/// Model-identifying tokens of a webcam name (lowercase, generic words removed).
fn significant_tokens(webcam_name_lower: &str) -> Vec<String> {
    webcam_name_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2 && !t.chars().all(|c| c.is_ascii_digit()))
        .filter(|t| !GENERIC_WEBCAM_TOKENS.contains(t))
        .map(str::to_owned)
        .collect()
}

/// Match the selected webcam's friendly name to one of the capture device names.
///
/// * OBSBOT / Meet SE cameras expose their microphone as `ME6S` (or `OBSBOT`).
/// * UGREEN cameras expose `Microphone (UGREEN ...)`.
/// * Other cameras: the significant tokens of the webcam name must appear in the
///   input device name (all of them, or at least two and all but one for long
///   names such as "Logitech BRIO Ultra HD Pro Webcam" vs "Microphone (Logitech BRIO)").
///
/// Returns `None` when there is no confident match — callers must NEVER fall
/// back to the system default / laptop microphone.
pub fn match_webcam_mic(webcam_name: &str, inputs: &[String]) -> Option<String> {
    let cam = webcam_name.trim().to_lowercase();
    if cam.is_empty() || inputs.is_empty() {
        return None;
    }
    let lowered: Vec<String> = inputs.iter().map(|n| n.trim().to_lowercase()).collect();
    // 1) Known webcam families whose WASAPI mic name differs from the camera name.
    if cam.contains("obsbot") || cam.contains("meet se") {
        return lowered
            .iter()
            .position(|low| {
                low.contains("me6s") || low.contains("obsbot") || low.contains("meet se")
            })
            .map(|i| inputs[i].clone());
    }
    if cam.contains("ugreen") {
        return lowered
            .iter()
            .position(|low| low.contains("ugreen"))
            .map(|i| inputs[i].clone());
    }
    // 2) Generic token match against the input device names.
    let tokens = significant_tokens(&cam);
    if tokens.is_empty() {
        return None;
    }
    if let Some(i) = lowered
        .iter()
        .position(|low| tokens.iter().all(|t| low.contains(t.as_str())))
    {
        return Some(inputs[i].clone());
    }
    if tokens.len() >= 3 {
        // Long camera names carry marketing words that the microphone name
        // often drops (e.g. "Logitech BRIO Ultra HD Pro Webcam" vs
        // "Microphone (Logitech BRIO)"): accept the best input when at least
        // two tokens match and at least half of the significant tokens match.
        let mut best: Option<(usize, usize)> = None; // (score, input index)
        for (i, low) in lowered.iter().enumerate() {
            let score = tokens.iter().filter(|t| low.contains(t.as_str())).count();
            if score >= 2 && score * 2 >= tokens.len() {
                if best.map_or(true, |(bs, _)| score > bs) {
                    best = Some((score, i));
                }
            }
        }
        if let Some((_, i)) = best {
            return Some(inputs[i].clone());
        }
    }
    None
}

/// Linear-interpolation streaming resampler for mono audio.
///
/// `prev` is the last input sample of the previous block; coordinates are
/// `prev = -1`, `inp[i] = i`, and `t` is the next output position. The phase
/// carries across blocks so there is no per-block drift or discontinuity.
#[derive(Clone, Debug)]
struct LinearResampler {
    /// Input frames per output frame (`in_rate / out_rate`).
    step: f64,
    t: f64,
    prev: f32,
    have_prev: bool,
    passthrough: bool,
}

impl LinearResampler {
    fn new(in_rate: f64, out_rate: f64) -> Self {
        let valid = in_rate.is_finite() && out_rate.is_finite() && in_rate > 0.0 && out_rate > 0.0;
        let step = if valid { in_rate / out_rate } else { 1.0 };
        Self {
            step,
            t: 0.0,
            prev: 0.0,
            have_prev: false,
            passthrough: (step - 1.0).abs() < 1e-9,
        }
    }

    /// Resample mono `inp` (at `in_rate`) to 48 kHz mono samples appended to `out`.
    fn resample_into(&mut self, inp: &[f32], out: &mut Vec<f32>) {
        let n = inp.len();
        if n == 0 {
            return;
        }
        if !self.step.is_finite() || self.step <= 0.0 {
            self.step = 1.0;
            self.passthrough = true;
        }
        if self.passthrough {
            for &s in inp {
                out.push(if s.is_finite() { s } else { 0.0 });
            }
            return;
        }
        if !self.t.is_finite() {
            self.t = 0.0;
            self.have_prev = false;
        }
        if !self.have_prev {
            self.prev = if inp[0].is_finite() { inp[0] } else { 0.0 };
            self.have_prev = true;
        }
        let last = n as i64 - 1;
        loop {
            let i0 = self.t.floor() as i64;
            // Need inp[i0 + 1] inside this block; i0 == -1 interpolates prev..inp[0].
            if i0 + 1 > last || i0 < -1 {
                break;
            }
            let frac = (self.t - i0 as f64) as f32;
            let s0 = if i0 < 0 { self.prev } else { inp[i0 as usize] };
            let s1 = inp[(i0 + 1) as usize];
            let v = s0 + (s1 - s0) * frac;
            out.push(if v.is_finite() { v } else { 0.0 });
            self.t += self.step;
        }
        // Shift coordinates for the next block: its `prev` (inp[n-1]) becomes -1,
        // so everything moves left by n input frames.
        self.t -= n as f64;
        if self.t < -1.0 {
            self.t = -1.0;
        }
        self.prev = if inp[n - 1].is_finite() { inp[n - 1] } else { 0.0 };
    }
}

/// Resampler + DSP chain + 480-frame assembly. Pure (no cpal), unit-testable.
struct VoicePipeline {
    chain: VoiceChain,
    resampler: LinearResampler,
    frame: [f32; VOICE_FRAME],
    fill: usize,
    scratch: Vec<f32>,
}

impl VoicePipeline {
    fn new(in_rate: f64, params: VoiceDspParams) -> Self {
        Self {
            chain: VoiceChain::new(params),
            resampler: LinearResampler::new(in_rate, f64::from(VOICE_SR)),
            frame: [0.0; VOICE_FRAME],
            fill: 0,
            scratch: Vec::with_capacity(4096),
        }
    }

    /// Feed mono samples at the input rate; `on_frame` is called with each
    /// processed 480-sample 48 kHz frame as soon as it is complete.
    fn push_mono(&mut self, mono: &[f32], mut on_frame: impl FnMut(&[f32])) {
        self.scratch.clear();
        self.resampler.resample_into(mono, &mut self.scratch);
        for &s in &self.scratch {
            self.frame[self.fill] = s;
            self.fill += 1;
            if self.fill == VOICE_FRAME {
                let _ = self.chain.process_mono_frame(&mut self.frame);
                on_frame(&self.frame);
                self.fill = 0;
            }
        }
    }
}

/// State owned exclusively by the cpal data callback.
struct CaptureState {
    pipeline: VoicePipeline,
    mono: Vec<f32>,
    on_voice: Arc<dyn Fn(&[f32]) + Send + Sync>,
    stop: Arc<AtomicBool>,
}

fn handle_input<T: cpal::SizedSample>(
    state: &mut CaptureState,
    in_ch: usize,
    data: &[T],
    conv: fn(T) -> f32,
) {
    if state.stop.load(Ordering::Relaxed) || in_ch == 0 {
        return;
    }
    let frames = data.len() / in_ch;
    if frames == 0 {
        return;
    }
    let mut done = 0usize;
    while done < frames {
        let n = (frames - done).min(INPUT_CHUNK);
        state.mono.clear();
        for f in 0..n {
            let base = (done + f) * in_ch;
            let mut acc = 0.0f32;
            for c in 0..in_ch {
                let v = conv(data[base + c]);
                if v.is_finite() {
                    acc += v;
                }
            }
            // Down-mix channels to mono by averaging; non-finite -> silence.
            let m = acc / in_ch as f32;
            state.mono.push(if m.is_finite() { m } else { 0.0 });
        }
        done += n;
        let pipeline = &mut state.pipeline;
        let mono = &state.mono[..];
        let on_voice = &state.on_voice;
        pipeline.push_mono(mono, |frame| on_voice(frame));
    }
}

fn build_typed_stream<T: cpal::SizedSample + Send + 'static>(
    device: &cpal::Device,
    cfg: &StreamConfig,
    mut state: CaptureState,
    in_ch: usize,
    conv: fn(T) -> f32,
    mut on_err: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<Stream, cpal::BuildStreamError> {
    device.build_input_stream(
        cfg,
        move |data: &[T], _info| {
            // Never let a callback panic unwind into cpal's audio thread.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_input(&mut state, in_ch, data, conv);
            }));
        },
        move |e| on_err(e),
        None,
    )
}

fn find_input_device(wanted: &str) -> Option<cpal::Device> {
    let want = wanted.trim().to_lowercase();
    if want.is_empty() {
        return None;
    }
    let host = cpal::default_host();
    let devs = host.input_devices().ok()?;
    for d in devs {
        if let Ok(n) = d.name() {
            if n.trim().to_lowercase() == want {
                return Some(d);
            }
        }
    }
    None
}

/// Candidate (config, sample format) pairs: the device default first, then
/// every supported input config at its maximum sample rate.
fn input_config_candidates(device: &cpal::Device) -> Vec<(StreamConfig, SampleFormat)> {
    let mut out: Vec<(StreamConfig, SampleFormat)> = Vec::new();
    let mut push = |cfg: StreamConfig, fmt: SampleFormat| {
        let dup = out
            .iter()
            .any(|(c, f)| *f == fmt && c.channels == cfg.channels && c.sample_rate == cfg.sample_rate);
        if !dup {
            out.push((cfg, fmt));
        }
    };
    if let Ok(def) = device.default_input_config() {
        push(def.config(), def.sample_format());
    }
    if let Ok(ranges) = device.supported_input_configs() {
        for r in ranges {
            let cfg = StreamConfig {
                channels: r.channels(),
                sample_rate: r.max_sample_rate(),
                buffer_size: cpal::BufferSize::Default,
            };
            push(cfg, r.sample_format());
        }
    }
    out
}

/// Open the matched device and start its input stream. Runs on the capture thread.
fn open_device(
    matched: &str,
    on_voice: Arc<dyn Fn(&[f32]) + Send + Sync>,
    stop: Arc<AtomicBool>,
    stream_err: Arc<Mutex<Option<String>>>,
) -> Result<(Stream, String), String> {
    let device = find_input_device(matched).ok_or_else(|| format!("Không tìm thấy mic webcam: {matched}"))?;
    let candidates = input_config_candidates(&device);
    if candidates.is_empty() {
        return Err(format!("Mic webcam không cung cấp cấu hình thu hợp lệ: {matched}"));
    }
    let mut last_err = format!("Không mở được luồng thu mic webcam: {matched}");
    for (cfg, fmt) in &candidates {
        let in_ch = cfg.channels as usize;
        let in_rate = f64::from(cfg.sample_rate.0);
        let desc = format!("{fmt:?} {}Hz {in_ch}ch", cfg.sample_rate.0);
        let state = CaptureState {
            pipeline: VoicePipeline::new(in_rate, VoiceDspParams::default()),
            mono: Vec::with_capacity(INPUT_CHUNK),
            on_voice: Arc::clone(&on_voice),
            stop: Arc::clone(&stop),
        };
        let errs = Arc::clone(&stream_err);
        let on_err = move |e: cpal::StreamError| {
            // Remember only the first error; the capture thread logs it once.
            if let Ok(mut g) = errs.lock() {
                if g.is_none() {
                    *g = Some(e.to_string());
                }
            }
        };
        let built = match fmt {
            SampleFormat::F32 => {
                build_typed_stream::<f32>(&device, cfg, state, in_ch, |s| s, on_err)
            }
            SampleFormat::I16 => build_typed_stream::<i16>(
                &device,
                cfg,
                state,
                in_ch,
                |s| s as f32 / 32768.0,
                on_err,
            ),
            SampleFormat::U16 => build_typed_stream::<u16>(
                &device,
                cfg,
                state,
                in_ch,
                |s| (s as f32 - 32768.0) / 32768.0,
                on_err,
            ),
            other => {
                last_err = format!("Định dạng mẫu chưa hỗ trợ cho mic webcam: {other:?}");
                continue;
            }
        };
        match built {
            Ok(stream) => match stream.play() {
                Ok(()) => return Ok((stream, desc)),
                Err(e) => last_err = format!("Không phát được luồng mic webcam ({desc}): {e}"),
            },
            Err(e) => last_err = format!("Không mở được luồng mic webcam ({desc}): {e}"),
        }
    }
    Err(last_err)
}

/// Thread body: open the stream, report the init result, then keep the stream
/// alive until `stop` is requested or the host reports a stream error.
fn capture_thread(
    matched: String,
    on_voice: Arc<dyn Fn(&[f32]) + Send + Sync>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
    stop: Arc<AtomicBool>,
    wake_rx: Receiver<()>,
    init_tx: Sender<Result<String, String>>,
    _done_tx: Sender<()>,
) {
    let stream_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open_device(
            &matched,
            Arc::clone(&on_voice),
            Arc::clone(&stop),
            Arc::clone(&stream_err),
        )
    }));
    let (stream, _desc) = match opened {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            let _ = init_tx.send(Err(e));
            return;
        }
        Err(_) => {
            let _ = init_tx.send(Err(format!("Lỗi không mong đợi khi mở mic webcam: {matched}")));
            return;
        }
    };
    // If `start` already gave up (receiver dropped), tear the stream down at once.
    if init_tx.send(Ok(matched.clone())).is_err() {
        return;
    }
    let mut host_error = false;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match wake_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Ok(g) = stream_err.lock() {
            if g.is_some() {
                host_error = true;
                break;
            }
        }
    }
    drop(stream);
    let err_msg = stream_err.lock().ok().and_then(|mut g| g.take());
    if host_error || err_msg.is_some() {
        let detail = err_msg.unwrap_or_else(|| "không rõ nguyên nhân".to_owned());
        on_log(format!("Mic webcam bị lỗi và đã dừng: {detail}"));
    }
    // `_done_tx` is dropped here, signalling `stop()` that the thread is finished.
}

/// Running webcam microphone capture. `Send`; call [`WebcamMic::stop`] or drop it.
pub struct WebcamMic {
    stop: Arc<AtomicBool>,
    wake: Option<Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    done_rx: Option<Receiver<()>>,
    matched: Option<String>,
}

impl WebcamMic {
    /// Finds the matching input device (via [`list_input_devices`] +
    /// [`match_webcam_mic`]), builds a cpal input stream, resamples any
    /// rate/channels/sample format to 48 kHz mono f32, runs the auto voice-only
    /// [`VoiceChain`] on exact 480-frame chunks and calls `on_voice` with each
    /// processed 480 mono f32 frame continuously (gate outputs near-silence
    /// when nobody is speaking).
    ///
    /// Returns `Ok(None)` when no confident matching webcam mic device exists
    /// (silent — never falls back to the default/laptop mic). Returns `Err` only
    /// when a matching device exists but its stream can't be started.
    pub fn start(
        webcam_name: &str,
        on_voice: Arc<dyn Fn(&[f32]) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Option<WebcamMic>, String> {
        let inputs = list_input_devices();
        let Some(matched) = match_webcam_mic(webcam_name, &inputs) else {
            return Ok(None);
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = mpsc::channel::<Result<String, String>>();
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let matched_thread = matched.clone();
        let on_voice_thread = Arc::clone(&on_voice);
        let on_log_thread = Arc::clone(&on_log);
        let stop_thread = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("webcam-mic".to_owned())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    capture_thread(
                        matched_thread.clone(),
                        on_voice_thread,
                        Arc::clone(&on_log_thread),
                        stop_thread,
                        wake_rx,
                        init_tx,
                        done_tx,
                    );
                }));
                if res.is_err() {
                    on_log_thread(format!(
                        "Mic webcam gặp sự cố không mong đợi: {matched_thread}"
                    ));
                }
            })
            .map_err(|e| format!("Không tạo được luồng thu mic webcam: {e}"))?;
        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_)) => {
                on_log(format!(
                    "Đã bật mic webcam: {matched} (lọc ồn, chỉ giọng nói)"
                ));
                Ok(Some(WebcamMic {
                    stop,
                    wake: Some(wake_tx),
                    thread: Some(thread),
                    done_rx: Some(done_rx),
                    matched: Some(matched),
                }))
            }
            Ok(Err(e)) => {
                stop.store(true, Ordering::Release);
                let _ = wake_tx.send(());
                let _ = thread.join();
                // Startup failure is returned to the caller (which logs it);
                // runtime stream errors are logged exactly once via `on_log`.
                Err(e)
            }
            Err(RecvTimeoutError::Disconnected) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(format!("Luồng thu mic webcam dừng bất thường: {matched}"))
            }
            Err(RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Release);
                let _ = wake_tx.send(());
                let _ = thread.join();
                Err(format!("Hết thời gian khởi động mic webcam: {matched}"))
            }
        }
    }

    /// Name of the matched input device (cached; available until drop).
    pub fn matched_device(&self) -> Option<String> {
        self.matched.clone()
    }

    /// Stops capture and releases the microphone. Idempotent; the join waits at
    /// most ~0.9 s so the UI thread is never blocked for long.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(w) = self.wake.take() {
            let _ = w.send(());
        }
        // `done_rx` is disconnected when the capture thread drops its sender.
        let finished = match self.done_rx.take() {
            Some(rx) => !matches!(
                rx.recv_timeout(Duration::from_millis(900)),
                Err(RecvTimeoutError::Timeout)
            ),
            None => true,
        };
        if finished {
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        } else {
            // Driver did not return within the budget: detach; the thread still
            // observes `stop` and drops the stream as soon as the host returns.
            let _ = self.thread.take();
        }
    }
}

impl Drop for WebcamMic {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    const REAL_INPUTS: &[&str] = &[
        "Microphone (ME6S)",
        "Microphone (UGREEN Camera 2K)",
        "Microphone (SteelSeries Sonar - Microphone)",
        "Microphone (Realtek(R) Audio)",
    ];

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn obsbot_webcam_maps_to_me6s_mic() {
        let inputs = names(REAL_INPUTS);
        assert_eq!(
            match_webcam_mic("OBSBOT Meet SE StreamCamera", &inputs).as_deref(),
            Some("Microphone (ME6S)")
        );
        // The "2- ME6S" duplicate name is used when it is the one listed first.
        let dup_first = names(&[
            "Microphone (2- ME6S)",
            "Microphone (SteelSeries Sonar - Microphone)",
            "Microphone (UGREEN Camera 2K)",
        ]);
        assert_eq!(
            match_webcam_mic("OBSBOT Meet SE StreamCamera", &dup_first).as_deref(),
            Some("Microphone (2- ME6S)")
        );
        // Even if another mic has "Camera" in its name, OBSBOT picks the ME6S.
        let noisy = names(&[
            "Microphone (UGREEN Camera 2K)",
            "Microphone (SteelSeries Sonar - Microphone)",
            "Microphone (2- ME6S)",
        ]);
        assert_eq!(
            match_webcam_mic("OBSBOT Meet SE StreamCamera", &noisy).as_deref(),
            Some("Microphone (2- ME6S)")
        );
    }

    #[test]
    fn obsbot_never_falls_back_to_sonar_or_realtek() {
        let inputs = names(&[
            "Microphone (SteelSeries Sonar - Microphone)",
            "Microphone (Realtek(R) Audio)",
            "Microphone Array (Intel® Smart Sound Technology)",
            "Microphone (UGREEN Camera 2K)",
        ]);
        assert_eq!(match_webcam_mic("OBSBOT Meet SE StreamCamera", &inputs), None);
        assert_eq!(match_webcam_mic("OBSBOT Meet SE StreamCamera", &[]), None);
    }

    #[test]
    fn ugreen_webcam_maps_to_ugreen_mic() {
        let inputs = names(REAL_INPUTS);
        assert_eq!(
            match_webcam_mic("UGREEN Camera 2K", &inputs).as_deref(),
            Some("Microphone (UGREEN Camera 2K)")
        );
        let without = names(&[
            "Microphone (ME6S)",
            "Microphone (SteelSeries Sonar - Microphone)",
            "Microphone (Realtek(R) Audio)",
        ]);
        assert_eq!(match_webcam_mic("UGREEN Camera 2K", &without), None);
        // A UGREEN webcam must not grab the OBSBOT mic.
        let obsbot_only = names(&["Microphone (ME6S)", "Microphone (Realtek(R) Audio)"]);
        assert_eq!(match_webcam_mic("UGREEN Camera 4K", &obsbot_only), None);
    }

    #[test]
    fn generic_webcam_matches_significant_tokens() {
        let inputs = names(&[
            "Microphone (SteelSeries Sonar - Microphone)",
            "Microphone (Realtek(R) Audio)",
            "Microphone (Logitech BRIO)",
            "Microphone (Razer Kiyo Pro)",
        ]);
        assert_eq!(
            match_webcam_mic("Logitech BRIO", &inputs).as_deref(),
            Some("Microphone (Logitech BRIO)")
        );
        // Marketing words in the camera name are tolerated when the model tokens match.
        assert_eq!(
            match_webcam_mic("Logitech BRIO Ultra HD Pro Webcam", &inputs).as_deref(),
            Some("Microphone (Logitech BRIO)")
        );
        assert_eq!(
            match_webcam_mic("Razer Kiyo Pro", &inputs).as_deref(),
            Some("Microphone (Razer Kiyo Pro)")
        );
        // The Logitech camera must never pick the Razer mic.
        let no_brio = names(&[
            "Microphone (Realtek(R) Audio)",
            "Microphone (Razer Kiyo Pro)",
            "Microphone (Logitech StreamCam)",
        ]);
        assert_eq!(match_webcam_mic("Logitech BRIO", &no_brio), None);
    }

    #[test]
    fn generic_webcam_without_confident_match_returns_none() {
        let inputs = names(REAL_INPUTS);
        for cam in [
            "USB Camera",
            "USB2.0 HD UVC WebCam",
            "Full HD 1080P Webcam",
            "Generic 2K Webcam",
            "Integrated Webcam",
            "",
            "   ",
            "Some Unknown Camera",
        ] {
            assert_eq!(match_webcam_mic(cam, &inputs), None, "cam {cam:?} must not match");
        }
        let with_laptop = names(&[
            "Microphone (Realtek(R) Audio)",
            "Microphone (SteelSeries Sonar - Microphone)",
        ]);
        assert_eq!(match_webcam_mic("OBSBOT Meet SE StreamCamera", &with_laptop), None);
        assert_eq!(match_webcam_mic("Logitech BRIO", &with_laptop), None);
    }

    #[test]
    fn resampler_48k_passthrough_is_exact() {
        let mut rs = LinearResampler::new(48_000.0, 48_000.0);
        let inp: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.03).sin() * 0.4).collect();
        let mut out = Vec::new();
        rs.resample_into(&inp[..333], &mut out);
        rs.resample_into(&inp[333..], &mut out);
        assert_eq!(out.len(), inp.len());
        assert_eq!(out, inp);
    }

    #[test]
    fn resampler_44k1_to_48k_keeps_waveform_and_rate() {
        let mut rs = LinearResampler::new(44_100.0, 48_000.0);
        let mut out = Vec::new();
        let mut n = 0usize;
        for _ in 0..100 {
            let block: Vec<f32> = (0..441)
                .map(|i| {
                    let t = (n + i) as f32 / 44_100.0;
                    (std::f32::consts::TAU * 440.0 * t).sin() * 0.5
                })
                .collect();
            n += 441;
            rs.resample_into(&block, &mut out);
        }
        // 44 100 in -> ~48 000 out (one input-sample carry, so a few short).
        assert!(
            (47_990..=48_000).contains(&out.len()),
            "unexpected resampled length: {}",
            out.len()
        );
        let mut max_err = 0.0f32;
        for (k, &v) in out.iter().enumerate() {
            let expected = (std::f32::consts::TAU * 440.0 * k as f32 / 48_000.0).sin() * 0.5;
            max_err = max_err.max((v - expected).abs());
        }
        assert!(max_err < 0.02, "resampled waveform drifted/glitched: max err {max_err}");
    }

    #[test]
    fn resampler_16k_to_48k_triples_the_sample_count() {
        let mut rs = LinearResampler::new(16_000.0, 48_000.0);
        let mut out = Vec::new();
        let mut n = 0usize;
        for _ in 0..100 {
            let block: Vec<f32> = (0..160)
                .map(|i| {
                    let t = (n + i) as f32 / 16_000.0;
                    (std::f32::consts::TAU * 440.0 * t).sin() * 0.4
                })
                .collect();
            n += 160;
            rs.resample_into(&block, &mut out);
        }
        assert!(
            (47_970..=48_000).contains(&out.len()),
            "16k -> 48k should produce ~48000 samples, got {}",
            out.len()
        );
        let mut max_err = 0.0f32;
        for (k, &v) in out.iter().enumerate() {
            let expected = (std::f32::consts::TAU * 440.0 * k as f32 / 48_000.0).sin() * 0.4;
            max_err = max_err.max((v - expected).abs());
        }
        assert!(max_err < 0.02, "16k resampled waveform error too large: {max_err}");
    }

    #[test]
    fn resampler_96k_to_48k_halves_the_sample_count() {
        let mut rs = LinearResampler::new(96_000.0, 48_000.0);
        let mut out = Vec::new();
        let mut n = 0usize;
        for _ in 0..50 {
            let block: Vec<f32> = (0..192)
                .map(|i| {
                    let t = (n + i) as f32 / 96_000.0;
                    (std::f32::consts::TAU * 440.0 * t).sin() * 0.4
                })
                .collect();
            n += 192;
            rs.resample_into(&block, &mut out);
        }
        // 9600 input samples at 96 kHz = 0.1 s -> ~4800 output samples at 48 kHz.
        assert!(
            (4_795..=4_800).contains(&out.len()),
            "96k -> 48k should produce ~4800 samples, got {}",
            out.len()
        );
        let mut max_err = 0.0f32;
        for (k, &v) in out.iter().enumerate() {
            let expected = (std::f32::consts::TAU * 440.0 * k as f32 / 48_000.0).sin() * 0.4;
            max_err = max_err.max((v - expected).abs());
        }
        assert!(max_err < 0.02, "96k resampled waveform error too large: {max_err}");
    }

    #[test]
    fn pipeline_emits_exact_480_sample_frames() {
        // 48 kHz input: every 480 samples pushed produce exactly one callback.
        let mut pipe = VoicePipeline::new(48_000.0, VoiceDspParams::default());
        let mut frames: Vec<Vec<f32>> = Vec::new();
        let block: Vec<f32> = (0..1200).map(|i| (i as f32 * 0.01).sin() * 0.2).collect();
        for chunk in block.chunks(256) {
            pipe.push_mono(chunk, |f| frames.push(f.to_vec()));
        }
        assert_eq!(frames.len(), 2, "1200 samples at 48 kHz = 2 full frames + 240 held");
        assert!(frames.iter().all(|f| f.len() == VOICE_FRAME));
        assert!(frames.iter().flatten().all(|s| s.is_finite() && s.abs() <= 1.0));
        let rest: Vec<f32> = (0..240).map(|i| (i as f32 * 0.01).sin() * 0.2).collect();
        pipe.push_mono(&rest, |f| frames.push(f.to_vec()));
        assert_eq!(frames.len(), 3);

        // 44.1 kHz input: 100 blocks of 441 samples -> ~48000 output -> 99 frames.
        let mut pipe = VoicePipeline::new(44_100.0, VoiceDspParams::default());
        let mut frames: Vec<Vec<f32>> = Vec::new();
        let mut n = 0usize;
        for _ in 0..100 {
            let block: Vec<f32> = (0..441)
                .map(|i| {
                    let t = (n + i) as f32 / 44_100.0;
                    (std::f32::consts::TAU * 300.0 * t).sin() * 0.2
                })
                .collect();
            n += 441;
            pipe.push_mono(&block, |f| frames.push(f.to_vec()));
        }
        assert!(
            (98..=99).contains(&frames.len()),
            "44.1 kHz stream should produce ~99 frames of 480 at 48 kHz, got {}",
            frames.len()
        );
        assert!(frames.iter().all(|f| f.len() == VOICE_FRAME));
        assert!(frames.iter().flatten().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn pipeline_silence_stays_near_silent() {
        let mut pipe = VoicePipeline::new(44_100.0, VoiceDspParams::default());
        let mut frames: Vec<Vec<f32>> = Vec::new();
        for _ in 0..30 {
            let zeros = vec![0.0f32; 441];
            pipe.push_mono(&zeros, |f| frames.push(f.to_vec()));
        }
        assert!(frames.len() >= 28, "expected ~30 silent frames, got {}", frames.len());
        for f in &frames {
            assert_eq!(f.len(), VOICE_FRAME);
            assert!(f.iter().all(|s| s.is_finite() && s.abs() < 1e-4));
        }
    }

    #[test]
    fn webcam_mic_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<WebcamMic>();
    }

    #[test]
    #[ignore = "live: cần mic webcam thật (OBSBOT ME6S / UGREEN Camera 2K)"]
    fn live_webcam_mic_probe() {
        let inputs = list_input_devices();
        println!("[probe] input devices: {inputs:?}");
        for webcam in ["OBSBOT Meet SE StreamCamera", "UGREEN Camera 2K"] {
            let Some(matched) = match_webcam_mic(webcam, &inputs) else {
                println!("[probe] {webcam}: không có mic webcam khớp trong danh sách -> bỏ qua");
                continue;
            };
            let frames = Arc::new(AtomicUsize::new(0));
            let samples = Arc::new(AtomicUsize::new(0));
            let bad = Arc::new(AtomicUsize::new(0));
            let (f2, s2, b2) = (Arc::clone(&frames), Arc::clone(&samples), Arc::clone(&bad));
            let on_voice: Arc<dyn Fn(&[f32]) + Send + Sync> = Arc::new(move |v: &[f32]| {
                if v.len() != VOICE_FRAME || v.iter().any(|s| !s.is_finite() || s.abs() > 1.0) {
                    b2.fetch_add(1, Ordering::Relaxed);
                }
                s2.fetch_add(v.len(), Ordering::Relaxed);
                f2.fetch_add(1, Ordering::Relaxed);
            });
            let on_log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg: String| {
                println!("[probe][log] {msg}");
            });
            match WebcamMic::start(webcam, on_voice, on_log) {
                Ok(Some(mut mic)) => {
                    println!("[probe] {webcam} -> matched_device = {:?}", mic.matched_device());
                    assert_eq!(mic.matched_device().as_deref(), Some(matched.as_str()));
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline && frames.load(Ordering::Relaxed) < 10 {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let got_frames = frames.load(Ordering::Relaxed);
                    let got_samples = samples.load(Ordering::Relaxed);
                    println!("[probe] {webcam}: {got_frames} frames / {got_samples} samples within 2s");
                    let t0 = Instant::now();
                    mic.stop();
                    let stop_ms = t0.elapsed().as_millis();
                    println!("[probe] {webcam}: stop took {stop_ms} ms");
                    mic.stop(); // idempotent
                    assert_eq!(bad.load(Ordering::Relaxed), 0, "on_voice got malformed frames");
                    assert!(got_frames >= 5, "expected a few on_voice callbacks, got {got_frames}");
                    assert!(stop_ms <= 1100, "stop took too long: {stop_ms} ms");
                }
                Ok(None) => println!("[probe] {webcam}: Ok(None) -> bỏ qua"),
                Err(e) => panic!("[probe] {webcam}: start lỗi: {e}"),
            }
        }
    }
}
