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
    App { pid: u32 },
}

pub struct SenderAudioSession {
    server: Arc<AudioStreamServer>,
    mixer_stop: Arc<AtomicBool>,
    mixer_join: Option<JoinHandle<()>>,
    mic_enabled_shared: Arc<AtomicBool>,
    capture: Option<LoopbackCapture>,
    mic: Option<WebcamMic>,
    mic_tx: Sender<Vec<f32>>,
    webcam_name: Option<String>,
    mic_enabled: bool,
    source_label: String,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl SenderAudioSession {
    pub fn start(
        source: AudioSource,
        webcam_name: Option<String>,
        mic_enabled: bool,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let server = Arc::new(AudioStreamServer::start(AUDIO_TCP_PORT, Arc::clone(&on_log))?);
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

        let target = match &source {
            AudioSource::System => CaptureTarget::System,
            AudioSource::App { pid, .. } => CaptureTarget::Process(*pid),
        };
        let cap_log = Arc::clone(&on_log);
        let capture = match LoopbackCapture::start(
            target,
            Arc::new(move |chunk: &[f32]| {
                let _ = cap_tx.send(chunk.to_vec());
            }),
            Arc::clone(&on_log),
        ) {
            Ok(c) => c,
            Err(e) => {
                mixer_stop.store(true, Ordering::Release);
                if let Some(h) = Some(mixer_join) {
                    let _ = h.join();
                }
                server.stop();
                cap_log(format!("Không bật được thu âm thanh Máy 1: {e}"));
                return Err(e);
            }
        };

        let source_label = match &source {
            AudioSource::System => capture.target_label(),
            AudioSource::App { .. } => format!("Theo phần mềm: {}", capture.target_label()),
        };
        let mut session = Self {
            server,
            mixer_stop,
            mixer_join: Some(mixer_join),
            mic_enabled_shared,
            capture: Some(capture),
            mic: None,
            mic_tx,
            webcam_name: webcam_name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
            mic_enabled,
            source_label,
            on_log,
        };
        if session.mic_enabled {
            session.start_mic();
        }
        session.update_metadata();
        Ok(session)
    }

    pub fn set_webcam_mic_enabled(&mut self, enabled: bool) {
        self.mic_enabled = enabled;
        self.mic_enabled_shared.store(enabled, Ordering::Release);
        if enabled {
            self.start_mic();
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
        self.mic_enabled_shared.store(mic_enabled, Ordering::Release);
        if mic_enabled {
            self.start_mic();
        }
        self.update_metadata();
    }

    fn start_mic(&mut self) {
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
                log(format!(
                    "Không tìm thấy mic của webcam {webcam} — bỏ qua tiếng webcam."
                ));
            }
            Err(e) => {
                log(format!("Không bật được mic webcam: {e}"));
            }
        }
    }

    pub fn mic_device(&self) -> Option<String> {
        self.mic.as_ref().and_then(|m| m.matched_device())
    }

    pub fn metadata(&self) -> String {
        let mic = if !self.mic_enabled {
            "Mic webcam: tắt".to_owned()
        } else if let Some(dev) = self.mic_device() {
            format!("Mic webcam: {dev} (lọc ồn)")
        } else {
            "Mic webcam: không có".to_owned()
        };
        format!("{} · {}", self.source_label, mic)
    }

    fn update_metadata(&self) {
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
        if let Some(mut capture) = self.capture.take() {
            capture.stop();
        }
        self.server.stop();
    }
}

impl Drop for SenderAudioSession {
    fn drop(&mut self) {
        self.stop();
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
        let mic_on = mic_enabled.load(Ordering::Acquire);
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
            let mic_chunk = if mic_on {
                mic_q.pop_front()
            } else {
                None
            };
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
            AudioSource::App { pid }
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
        eprintln!(
            "sender audio meta: {} | peak={} | logs={:?}",
            client.metadata(),
            peak,
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        assert!(
            client.metadata().contains("Theo phần mềm") || client.metadata().contains("Cả hệ thống")
        );
        assert!(
            peak.abs() > 500,
            "expected tone in Audio_v1 SHM, peak={peak}"
        );
        client.stop();
        sess.stop();
    }
}
