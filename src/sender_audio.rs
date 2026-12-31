//! Sender audio pipeline (Máy 1): select all-system audio or one application's process-tree
//! loopback (WASAPI), optionally mix in the selected webcam microphone after the auto
//! voice-only DSP chain, convert to 48 kHz stereo s16 and publish it on the LAN audio link.

use crate::audio_capture::{CaptureTarget, LoopbackCapture};
use crate::audio_link::{AudioStreamServer, AUDIO_TCP_PORT};
use crate::webcam_audio::WebcamMic;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FRAME_SAMPLES: usize = 480; // 10 ms mono / stereo frame at 48 kHz
const FRAMES_PER_TICK: usize = 2; // 20 ms per network packet

/// What the sender should capture as the main audio source.
#[derive(Clone, Debug)]
pub enum AudioSource {
    System,
    App {
        exe: String,
    },
    #[cfg(test)]
    Process(u32),
}

pub struct SenderAudioSession {
    server: Arc<AudioStreamServer>,
    mixer_stop: Arc<AtomicBool>,
    mixer_join: Option<JoinHandle<()>>,
    mic_enabled_shared: Arc<AtomicBool>,
    source_tx: Sender<AudioSource>,
    monitor: Option<JoinHandle<()>>,
    mic: Option<WebcamMic>,
    mic_tx: Sender<Vec<f32>>,
    webcam_name: Option<String>,
    mic_enabled: bool,
    source_label: Arc<std::sync::Mutex<String>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl SenderAudioSession {
    pub fn start(
        source: AudioSource,
        webcam_name: Option<String>,
        mic_enabled: bool,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_on_port(AUDIO_TCP_PORT, source, webcam_name, mic_enabled, on_log)
    }

    pub(crate) fn start_on_port(
        port: u16,
        source: AudioSource,
        webcam_name: Option<String>,
        mic_enabled: bool,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let server = Arc::new(AudioStreamServer::start(port, Arc::clone(&on_log))?);
        let mixer_stop = Arc::new(AtomicBool::new(false));
        let mic_enabled_shared = Arc::new(AtomicBool::new(mic_enabled));

        let (cap_tx, cap_rx) = mpsc::channel::<Vec<f32>>();
        let (mic_tx, mic_rx) = mpsc::channel::<Vec<f32>>();

        let mixer_server = Arc::clone(&server);
        let mixer_stop_t = Arc::clone(&mixer_stop);
        let mic_flag = Arc::clone(&mic_enabled_shared);
        let mixer_join = thread::Builder::new()
            .name("lanstream-audio-mix".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    mixer_loop(cap_rx, mic_rx, mic_flag, mixer_server, mixer_stop_t);
                }));
            })
            .map_err(|e| format!("Không tạo được luồng trộn âm thanh: {e}"))?;

        let (source_tx, source_rx) = mpsc::channel();
        let source_label = Arc::new(std::sync::Mutex::new(String::from("Đang mở nguồn tiếng")));
        let label = source_label.clone();
        let log = on_log.clone();
        let stop = mixer_stop.clone();
        let monitor = thread::Builder::new()
            .name("lanstream-source".into())
            .spawn(move || {
                watch_source(source, source_rx, cap_tx, label, log, stop);
            })
            .map_err(|e| {
                mixer_stop.store(true, Ordering::Release);
                format!("Không theo dõi được nguồn tiếng: {e}")
            })?;
        let mut session = Self {
            server,
            mixer_stop,
            mixer_join: Some(mixer_join),
            mic_enabled_shared,
            source_tx,
            monitor: Some(monitor),
            mic: None,
            mic_tx,
            webcam_name: webcam_name
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            mic_enabled,
            source_label,
            on_log,
        };
        if session.mic_enabled {
            session.start_mic(false);
        }
        session.update_metadata();
        Ok(session)
    }

    pub fn set_webcam_mic_enabled(&mut self, enabled: bool) {
        self.mic_enabled = enabled;
        self.mic_enabled_shared.store(enabled, Ordering::Release);
        if enabled {
            self.start_mic(false);
        } else if let Some(mut mic) = self.mic.take() {
            mic.stop();
        }
        self.update_metadata();
    }

    /// Updates the selected webcam (its mic mapping) while sending.
    pub fn set_webcam_source(&mut self, webcam_name: Option<String>, mic_enabled: bool) {
        let new_name = webcam_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if new_name == self.webcam_name && mic_enabled == self.mic_enabled {
            return;
        }
        if let Some(mut mic) = self.mic.take() {
            mic.stop();
        }
        self.webcam_name = new_name;
        self.mic_enabled = mic_enabled;
        self.mic_enabled_shared
            .store(mic_enabled, Ordering::Release);
        if mic_enabled {
            self.start_mic(false);
        }
        self.update_metadata();
    }

    /// Silently tries to attach a matching webcam mic when one wasn't present at start.
    /// Does not emit any log or notification if the webcam has no mic.
    pub fn try_attach_mic_silently(&mut self) {
        if !self.mic_enabled || self.mic.is_some() || self.webcam_name.is_none() {
            return;
        }
        self.start_mic(false);
        if self.mic.is_some() {
            self.update_metadata();
        }
    }

    fn start_mic(&mut self, log_missing: bool) {
        if self.mic.is_some() {
            return;
        }
        let Some(webcam) = self.webcam_name.clone() else {
            return;
        };
        let mic_tx = self.mic_tx.clone();
        let log = Arc::clone(&self.on_log);
        match WebcamMic::start(
            &webcam,
            Arc::new(move |frame: &[f32]| {
                let _ = mic_tx.send(frame.to_vec());
            }),
            Arc::clone(&self.on_log),
        ) {
            Ok(Some(mic)) => {
                self.mic = Some(mic);
            }
            Ok(None) => {
                if log_missing {
                    log(format!(
                        "Không tìm thấy mic của webcam {webcam} — bỏ qua tiếng webcam."
                    ));
                }
            }
            Err(e) => {
                if log_missing {
                    log(format!("Không bật được mic webcam: {e}"));
                }
            }
        }
    }

    pub fn mic_device(&self) -> Option<String> {
        self.mic.as_ref().and_then(|m| m.matched_device())
    }

    pub fn metadata(&self) -> String {
        let mic = if !self.mic_enabled || !self.server.remote_webcam_mic_enabled() {
            "Mic webcam: tắt".to_owned()
        } else if let Some(dev) = self.mic_device() {
            format!("Mic webcam: {dev} (lọc ồn)")
        } else {
            "Mic webcam: không có".to_owned()
        };
        format!("{} · {}", self.source_label.lock().unwrap().as_str(), mic)
    }

    pub fn select_source(&self, source: AudioSource) {
        let _ = self.source_tx.send(source);
    }

    pub fn update_metadata(&self) {
        self.server.set_metadata(&self.metadata());
    }

    pub fn stop(&mut self) {
        self.mixer_stop.store(true, Ordering::Release);
        if let Some(handle) = self.mixer_join.take() {
            let deadline = Instant::now() + Duration::from_millis(1_200);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        if let Some(mut mic) = self.mic.take() {
            mic.stop();
        }
        if let Some(handle) = self.monitor.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        self.server.stop();
    }
}

impl Drop for SenderAudioSession {
    fn drop(&mut self) {
        self.stop();
    }
}

// Keep the network clock and webcam alive while a selected game is loading or restarting.
fn watch_source(
    mut source: AudioSource,
    changes: Receiver<AudioSource>,
    tx: Sender<Vec<f32>>,
    label: Arc<std::sync::Mutex<String>>,
    log: Arc<dyn Fn(String) + Send + Sync>,
    stop: Arc<AtomicBool>,
) {
    let mut capture: Option<LoopbackCapture> = None;
    let mut pid = None;
    let mut output = None;
    let mut signal = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut text = String::new();
    let mut opened = Instant::now();
    let mut last_retry: Option<Instant> = None;
    while !stop.load(Ordering::Acquire) {
        let next_pid = match &source {
            AudioSource::System => None,
            AudioSource::App { exe } => crate::audio_capture::resolve_process(exe, pid),
            #[cfg(test)]
            AudioSource::Process(id) => Some(*id),
        };
        let system = matches!(source, AudioSource::System);
        let next_output = if system {
            crate::audio_capture::default_output_id()
        } else {
            None
        };
        if next_pid != pid
            || next_output != output
            || capture.as_ref().is_some_and(|c| c.finished())
        {
            drop(capture.take());
        }
        pid = next_pid;
        output = next_output;
        if capture.is_none() {
            if let AudioSource::App { exe } = &source {
                text = format!("Chờ mở {exe}");
            }
            if system || pid.is_some() {
                signal = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let last = signal.clone();
                let sender = tx.clone();
                let target = pid
                    .map(CaptureTarget::Process)
                    .unwrap_or(CaptureTarget::System);
                let stopped = stop.clone();
                match LoopbackCapture::start(
                    target,
                    Arc::new(move |chunk| {
                        if stopped.load(Ordering::Acquire) {
                            return;
                        }
                        if chunk.iter().any(|v| v.abs() > 0.0001) {
                            last.store(lanstream_shm::now_tick_ms(), Ordering::Relaxed);
                        }
                        let _ = sender.send(chunk.to_vec());
                    }),
                    log.clone(),
                ) {
                    Ok(c) => {
                        text = if system {
                            "Cả hệ thống".into()
                        } else {
                            format!("Theo phần mềm: {}", c.target_label())
                        };
                        opened = Instant::now();
                        capture = Some(c);
                    }
                    Err(e) => text = format!("Đang thử lại: {e}"),
                }
            }
        }
        let last = signal.load(Ordering::Relaxed);
        // Do not unmute other apps. Only retry the same active game after
        // prolonged silence, and never spin during a genuinely silent scene.
        if capture.is_some()
            && opened.elapsed() >= Duration::from_secs(12)
            && (last == 0 || lanstream_shm::now_tick_ms().saturating_sub(last) > 12000)
            && last_retry.is_none_or(|v| v.elapsed() > Duration::from_secs(60))
            && pid.is_some_and(crate::audio_capture::has_render_session)
        {
            log("Ứng dụng đang phát nhưng chưa có tiếng. Đang mở lại đúng nguồn.".into());
            last_retry = Some(Instant::now());
            drop(capture.take());
            continue;
        }
        let status = if capture.is_none() {
            text.clone()
        } else if last > 0 && lanstream_shm::now_tick_ms().saturating_sub(last) < 2500 {
            format!("Có tiếng · {text}")
        } else {
            format!("Chưa có tín hiệu · {text}")
        };
        *label.lock().unwrap() = status;
        match changes.recv_timeout(Duration::from_secs(1)) {
            Ok(new) => {
                drop(capture.take());
                source = changes.try_iter().last().unwrap_or(new);
                pid = None;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn drain_backlog<T>(rx: &Receiver<T>, backlog: &mut VecDeque<T>, max: usize) {
    while let Ok(item) = rx.try_recv() {
        backlog.push_back(item);
        if backlog.len() > max {
            backlog.pop_front();
        }
    }
}

fn mixer_loop(
    cap_rx: Receiver<Vec<f32>>,
    mic_rx: Receiver<Vec<f32>>,
    mic_enabled: Arc<AtomicBool>,
    server: Arc<AudioStreamServer>,
    stop: Arc<AtomicBool>,
) {
    let tick = Duration::from_millis(20);
    let mut next_tick = Instant::now() + tick;
    let mut cap_q: VecDeque<Vec<f32>> = VecDeque::new();
    let mut mic_q: VecDeque<Vec<f32>> = VecDeque::new();
    let mut out_bytes = vec![0u8; FRAME_SAMPLES * FRAMES_PER_TICK * 4];

    while !stop.load(Ordering::Acquire) {
        drain_backlog(&cap_rx, &mut cap_q, 8);
        drain_backlog(&mic_rx, &mut mic_q, 8);
        // Sender always captures the webcam mic; a paired receiver may ask the sender
        // to exclude it from the PCM stream without stopping capture.
        let mic_on = mic_enabled.load(Ordering::Acquire) && server.remote_webcam_mic_enabled();
        if !mic_on {
            mic_q.clear();
        }

        let mut cap_chunks: Vec<Vec<f32>> = Vec::with_capacity(FRAMES_PER_TICK);
        for _ in 0..FRAMES_PER_TICK {
            if let Some(c) = cap_q.pop_front() {
                cap_chunks.push(c);
            } else {
                cap_chunks.push(vec![0.0; FRAME_SAMPLES * 2]);
            }
        }

        let mut bytes_off = 0usize;
        for fi in 0..FRAMES_PER_TICK {
            let cap = &cap_chunks[fi];
            let mic_chunk = if mic_on { mic_q.pop_front() } else { None };
            for i in 0..FRAME_SAMPLES {
                let cl = cap.get(i * 2).copied().unwrap_or(0.0);
                let cr = cap.get(i * 2 + 1).copied().unwrap_or(cl);
                let voice = mic_chunk
                    .as_ref()
                    .and_then(|m| m.get(i).copied())
                    .unwrap_or(0.0);
                let l = (cl + voice).clamp(-1.0, 1.0);
                let r = (cr + voice).clamp(-1.0, 1.0);
                let li = (l * 32767.0).round() as i16;
                let ri = (r * 32767.0).round() as i16;
                out_bytes[bytes_off..bytes_off + 2].copy_from_slice(&li.to_le_bytes());
                out_bytes[bytes_off + 2..bytes_off + 4].copy_from_slice(&ri.to_le_bytes());
                bytes_off += 4;
            }
        }
        server.push_pcm_s16(&out_bytes[..bytes_off]);

        let now = Instant::now();
        while Instant::now() < next_tick && !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }
        // If the mixer fell far behind (system sleep / debugger), resynchronize instead of bursting.
        if now > next_tick + Duration::from_millis(200) {
            next_tick = now + tick;
        } else {
            next_tick += tick;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn mixer_clamp_keeps_samples_in_range() {
        for x in [-3.0f32, -1.0, -0.25, 0.0, 0.5, 1.0, 4.0] {
            let y = (x + 0.8).clamp(-1.0, 1.0);
            assert!((-1.0..=1.0).contains(&y));
            let s = (y * 32767.0).round() as i16;
            assert!(s >= i16::MIN && s <= i16::MAX);
        }
        assert_eq!(FRAME_SAMPLES * FRAMES_PER_TICK, 960);
    }

    #[test]
    fn sender_audio_starts_without_matching_webcam_mic() {
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
            if let Ok(mut g) = sink.lock() {
                g.push(m);
            }
        });
        let mut sess = SenderAudioSession::start_on_port(
            0,
            AudioSource::System,
            Some("NoSuchCamera 9999".to_owned()),
            true,
            log,
        )
        .expect("missing webcam mic must never abort sender audio");
        assert!(sess.mic_device().is_none());
        let logged = logs.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(
            !logged.iter().any(|m| m.contains("Bắt buộc") || m.contains("Không tìm thấy mic")),
            "missing webcam mic should stay silent, got logs={logged:?}"
        );
        sess.stop();
    }

    #[test]
    #[ignore = "requires a Windows test tone player supplied in LANSTREAM_TEST_PLAYER"]
    fn selected_game_reopens_after_exit() {
        let player = std::path::PathBuf::from(std::env::var("LANSTREAM_TEST_PLAYER").unwrap());
        let exe = player.file_name().unwrap().to_str().unwrap().to_owned();
        let (change_tx, changes) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let label = Arc::new(Mutex::new(String::new()));
        let seen = label.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let handle = thread::spawn(move || {
            watch_source(
                AudioSource::App { exe },
                changes,
                tx,
                seen,
                Arc::new(|s| eprintln!("{s}")),
                done,
            )
        });
        for _ in 0..2 {
            let mut child = std::process::Command::new(&player).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut peak = 0.0f32;
            while Instant::now() < deadline && peak < 0.01 {
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(100)) {
                    peak = chunk.iter().fold(peak, |p, x| p.max(x.abs()));
                }
            }
            eprintln!("PID {} peak {peak}", child.id());
            child.wait().unwrap();
            assert!(peak > 0.01);
            thread::sleep(Duration::from_millis(1700));
            assert!(label.lock().unwrap().starts_with("Chờ mở"));
            while rx.try_recv().is_ok() {}
        }
        stop.store(true, Ordering::Release);
        drop(change_tx);
        handle.join().unwrap();
    }

    /// Manual end-to-end check of capture → mix → TCP audio link → Audio_v1 SHM ring.
    /// With a tone-playing app: `LANSTREAM_TEST_TONE_PID=<pid> cargo test --bin LANStream live_sender_audio -- --ignored --nocapture`
    /// or `LANSTREAM_TEST_SYSTEM=1 ...` to capture all system audio.
    #[test]
    #[ignore]
    fn live_sender_audio_pipeline_to_shm() {
        let source = if std::env::var("LANSTREAM_TEST_SYSTEM").is_ok() {
            AudioSource::System
        } else {
            let pid: u32 = std::env::var("LANSTREAM_TEST_TONE_PID")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| std::process::id());
            AudioSource::Process(pid)
        };
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
            if let Ok(mut g) = sink.lock() {
                g.push(m);
            }
        });
        let mut sess =
            SenderAudioSession::start(source, None, false, Arc::clone(&log)).expect("audio start");
        let client = crate::audio_link::AudioStreamClient::start(
            "127.0.0.1".to_owned(),
            AUDIO_TCP_PORT,
            Arc::clone(&log),
        );
        let mut connected = false;
        for _ in 0..120 {
            if client.is_connected() {
                connected = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            connected,
            "audio client did not connect; logs={:?}",
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        let reader = lanstream_shm::ShmAudioReader::open_default().expect("audio reader");
        let mut cursor: u64 = 0;
        let mut out = vec![0i16; 960 * 2];
        let mut peak: i16 = 0;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if reader.read_s16_stereo(&mut cursor, &mut out) {
                for &v in &out {
                    if v.abs() > peak.abs() {
                        peak = v;
                    }
                }
                if peak.abs() > 500 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        sess.update_metadata();
        thread::sleep(Duration::from_millis(100));
        eprintln!(
            "sender audio meta: {} | peak={} | logs={:?}",
            client.metadata(),
            peak,
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        assert!(
            client.metadata().contains("Theo phần mềm")
                || client.metadata().contains("Cả hệ thống")
        );
        assert!(
            peak.abs() > 500,
            "expected tone in Audio_v1 SHM, peak={peak}"
        );
        client.stop();
        sess.stop();
    }
}
