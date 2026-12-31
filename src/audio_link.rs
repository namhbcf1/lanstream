//! LAN PCM audio transport between LANStream sender (Máy 1) and receiver (Máy 2).
//!
//! The sender mixes the selected audio source (all system audio or one application's process
//! tree) with the optional denoised webcam microphone and publishes 48 kHz stereo s16 frames
//! over TCP port 48210 (already allowed by the LANStream firewall rule). The receiver writes
//! the frames into the profile's `Audio_v1` shared-memory ring, which the virtual Capture
//! Card audio pin / TP Audio Router consumes — the same ring used by the old Moonlight tap.

use lanstream_shm::{now_tick_ms, ShmAudioWriter};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Already open in the existing LANStream TCP firewall rule.
pub const AUDIO_TCP_PORT: u16 = 48210;
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MSG_PCM_S16: u8 = 1;
const MSG_METADATA: u8 = 2;
/// Receiver → sender control: include (`1`) or mute (`0`) the webcam mic in the PCM mix.
const MSG_CONTROL_WEBCAM_MIC: u8 = 3;
const CLIENT_FRESH_MS: u64 = 2_000;

fn listener_cache() -> &'static Mutex<HashMap<u16, TcpListener>> {
    static CACHE: OnceLock<Mutex<HashMap<u16, TcpListener>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn acquire_listener(port: u16) -> Result<TcpListener, String> {
    let mut cache = match listener_cache().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(listener) = cache.get(&port) {
        return listener
            .try_clone()
            .map_err(|e| format!("Không nhân bản được cổng âm thanh {port}: {e}"));
    }
    let mut last_err = None;
    let mut listener_opt = None;
    let max_attempts = if port == 0 { 1 } else { 5 };
    for attempt in 0..max_attempts {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => {
                listener_opt = Some(l);
                break;
            }
            Err(e) if e.kind() == ErrorKind::AddrInUse && attempt + 1 < max_attempts => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    let listener = listener_opt.ok_or_else(|| {
        let e = last_err.unwrap();
        format!("Không mở được cổng âm thanh {port}: {e}")
    })?;
    let _ = listener.set_nonblocking(true);
    let cloned = listener
        .try_clone()
        .map_err(|e| format!("Không nhân bản được cổng âm thanh {port}: {e}"))?;
    cache.insert(port, listener);
    Ok(cloned)
}

struct LatestFrame {
    seq: u64,
    pcm: std::collections::VecDeque<Arc<Vec<u8>>>,
    metadata: String,
}

struct ServerShared {
    stop: AtomicBool,
    latest: Mutex<LatestFrame>,
    cv: Condvar,
    /// Receiver-requested webcam-mic inclusion. Sender capture itself stays always on.
    remote_webcam_mic: AtomicBool,
}

/// Sender-side TCP fan-out server. One instance per sender audio session.
pub struct AudioStreamServer {
    shared: Arc<ServerShared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl AudioStreamServer {
    pub fn start(
        port: u16,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let listener = acquire_listener(port)?;
        let shared = Arc::new(ServerShared {
            stop: AtomicBool::new(false),
            latest: Mutex::new(LatestFrame {
                seq: 0,
                pcm: std::collections::VecDeque::with_capacity(5),
                metadata: String::new(),
            }),
            cv: Condvar::new(),
            remote_webcam_mic: AtomicBool::new(true),
        });
        let thread_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("lanstream-audio-link".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    accept_loop(listener, thread_shared, on_log);
                }));
            })
            .map_err(|e| format!("Không tạo được luồng âm thanh: {e}"))?;
        Ok(Self {
            shared,
            join: Mutex::new(Some(join)),
        })
    }

    /// Publishes one PCM packet: interleaved stereo little-endian i16 (48 kHz).
    pub fn push_pcm_s16(&self, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let mut latest = match self.shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        latest.seq = latest.seq.wrapping_add(1);
        // Keep 100 ms so a short scheduler delay does not skip intermediate 20 ms packets.
        if latest.pcm.len() == 5 { latest.pcm.pop_front(); }
        latest.pcm.push_back(Arc::new(pcm.to_vec()));
        drop(latest);
        self.shared.cv.notify_all();
    }

    /// Updates the human-readable source description sent to receivers (shown in Máy 2 UI).
    pub fn set_metadata(&self, metadata: &str) {
        let mut latest = match self.shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if latest.metadata == metadata {
            return;
        }
        latest.metadata = metadata.to_owned();
        drop(latest);
        self.shared.cv.notify_all();
    }

    /// Whether a paired receiver currently wants the webcam mic mixed into its audio.
    pub fn remote_webcam_mic_enabled(&self) -> bool {
        self.shared.remote_webcam_mic.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.cv.notify_all();
        let handle = match self.join.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(handle) = handle {
            let deadline = Instant::now() + Duration::from_millis(1_200);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for AudioStreamServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    listener: TcpListener,
    shared: Arc<ServerShared>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, addr)) => {
                // A fresh receiver defaults to mic included; it immediately sends its own
                // desired state over the reverse direction of this connection.
                shared.remote_webcam_mic.store(true, Ordering::Release);
                let client_shared = Arc::clone(&shared);
                let ctrl_shared = Arc::clone(&shared);
                if let Ok(mut ctrl_stream) = stream.try_clone() {
                    let _ = thread::Builder::new()
                        .name("lanstream-audio-ctrl".to_owned())
                        .spawn(move || {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                control_reader_loop(&mut ctrl_stream, ctrl_shared);
                            }));
                        });
                }
                let log = Arc::clone(&on_log);
                let _ = thread::Builder::new()
                    .name("lanstream-audio-client".to_owned())
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            client_loop(stream, client_shared);
                        }));
                        log(format!("Máy 2 đã nhận luồng âm thanh ({addr})"));
                    });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn write_message(stream: &mut TcpStream, kind: u8, bytes: &[u8]) -> std::io::Result<()> {
    let len = (1usize + bytes.len()) as u32;
    let mut header = [0u8; 4];
    header.copy_from_slice(&len.to_be_bytes());
    stream.write_all(&header)?;
    stream.write_all(&[kind])?;
    stream.write_all(bytes)?;
    Ok(())
}

fn read_exact_interruptible(
    stream: &mut TcpStream,
    buf: &mut [u8],
    shared: &ServerShared,
) -> bool {
    let mut got = 0usize;
    while got < buf.len() {
        if shared.stop.load(Ordering::Acquire) {
            return false;
        }
        match stream.read(&mut buf[got..]) {
            Ok(0) => return false,
            Ok(n) => got += n,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return false,
        }
    }
    true
}

/// Reads tiny receiver → sender control frames (`[len BE][kind][value]`) on a clone of the
/// audio socket. Unknown frames are ignored; disconnect simply ends the loop.
fn control_reader_loop(stream: &mut TcpStream, shared: Arc<ServerShared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    loop {
        let mut header = [0u8; 4];
        if !read_exact_interruptible(stream, &mut header, &shared) {
            break;
        }
        let len = u32::from_be_bytes(header) as usize;
        if !(2..=64).contains(&len) {
            break;
        }
        let mut payload = vec![0u8; len];
        if !read_exact_interruptible(stream, &mut payload, &shared) {
            break;
        }
        if payload[0] == MSG_CONTROL_WEBCAM_MIC && payload[1] <= 1 {
            shared
                .remote_webcam_mic
                .store(payload[1] == 1, Ordering::Release);
        }
    }
}

fn send_control_webcam_mic(stream: &mut TcpStream, enabled: bool) -> std::io::Result<()> {
    stream.write_all(&[0, 0, 0, 2, MSG_CONTROL_WEBCAM_MIC, u8::from(enabled)])
}

fn client_loop(mut stream: TcpStream, shared: Arc<ServerShared>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(700)));

    let mut last_meta = String::new();
    let (initial_meta, initial_seq) = match shared.latest.lock() {
        Ok(g) => (g.metadata.clone(), g.seq),
        Err(p) => {
            let g = p.into_inner();
            (g.metadata.clone(), g.seq)
        }
    };
    if !initial_meta.is_empty() {
        if write_message(&mut stream, MSG_METADATA, initial_meta.as_bytes()).is_err() {
            return;
        }
        last_meta = initial_meta;
    }
    let mut last_seq: u64 = initial_seq;

    while !shared.stop.load(Ordering::Acquire) {
        let mut guard = match shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.seq == last_seq {
            let (g, _) = match shared
                .cv
                .wait_timeout(guard, Duration::from_millis(300))
            {
                Ok(v) => v,
                Err(p) => p.into_inner(),
            };
            guard = g;
        }
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let meta = guard.metadata.clone();
        let needs_meta = !meta.is_empty() && meta != last_meta;
        let pending = (guard.seq.wrapping_sub(last_seq) as usize).min(guard.pcm.len());
        let packets: Vec<_> = guard.pcm.iter().skip(guard.pcm.len()-pending).cloned().collect();
        let seq = guard.seq;
        drop(guard);
        if needs_meta {
            if write_message(&mut stream, MSG_METADATA, meta.as_bytes()).is_err() {
                break;
            }
            last_meta = meta;
        }
        for pcm in packets {
            if write_message(&mut stream, MSG_PCM_S16, &pcm).is_err() {
                return;
            }
        }
        last_seq = seq;
    }
}

struct ClientShared {
    stop: AtomicBool,
    connected: AtomicBool,
    last_packet_ms: AtomicU64,
    metadata: Mutex<String>,
    webcam_mic_wanted: AtomicBool,
    control_stream: Mutex<Option<TcpStream>>,
}

/// Receiver-side audio client: pulls PCM from the sender's TCP server and writes it into the
/// active profile's shared-memory audio ring (Capture Card Pin 1 / TP Audio Router).
pub struct AudioStreamClient {
    shared: Arc<ClientShared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl AudioStreamClient {
    pub fn start(
        host: String,
        port: u16,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self::start_with_mic(host, port, true, on_log)
    }

    /// Starts the receiver audio link with an initial webcam-mic preference sent to Máy 1.
    pub fn start_with_mic(
        host: String,
        port: u16,
        webcam_mic_enabled: bool,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self::start_impl(host, port, on_log, None, webcam_mic_enabled)
    }

    fn start_impl(
        host: String,
        port: u16,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
        shm_name: Option<String>,
        webcam_mic_enabled: bool,
    ) -> Self {
        let shared = Arc::new(ClientShared {
            stop: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            last_packet_ms: AtomicU64::new(0),
            metadata: Mutex::new(String::new()),
            webcam_mic_wanted: AtomicBool::new(webcam_mic_enabled),
            control_stream: Mutex::new(None),
        });
        let thread_shared = Arc::clone(&shared);
        let shm_clone = shm_name;
        let join = thread::Builder::new()
            .name("lanstream-audio-recv".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    receive_loop(host, port, thread_shared, shm_clone, on_log);
                }));
            })
            .ok();
        Self {
            shared,
            join: Mutex::new(join),
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let handle = match self.join.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(handle) = handle {
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }

    /// Receiver toggle: ask Máy 1 to include or mute the webcam mic in the PCM mix.
    /// The sender keeps capturing the webcam mic; only its inclusion in the stream changes.
    pub fn set_webcam_mic(&self, enabled: bool) {
        self.shared.webcam_mic_wanted.store(enabled, Ordering::Release);
        let mut guard = match self.shared.control_stream.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(stream) = guard.as_mut() {
            if stream.set_write_timeout(Some(Duration::from_millis(500))).is_ok() {
                let _ = send_control_webcam_mic(stream, enabled);
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
            && self.shared.last_packet_ms.load(Ordering::Acquire) != 0
            && now_tick_ms().saturating_sub(self.shared.last_packet_ms.load(Ordering::Acquire))
                <= CLIENT_FRESH_MS
    }

    /// Latest source description sent by Máy 1 (e.g. "Theo phần mềm: chrome.exe · Mic webcam: bật").
    pub fn metadata(&self) -> String {
        match self.shared.metadata.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

}

impl Drop for AudioStreamClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve_addr(host: &str, port: u16) -> Option<SocketAddr> {
    if let Ok(ip) = host.trim().parse::<std::net::IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    (host.trim(), port).to_socket_addrs().ok()?.next()
}

fn receive_loop(
    host: String,
    port: u16,
    shared: Arc<ClientShared>,
    shm_name: Option<String>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let writer = match shm_name {
        Some(name) => ShmAudioWriter::open_named(&name),
        None => ShmAudioWriter::open_default(),
    };
    let writer = match writer {
        Ok(w) => w,
        Err(e) => {
            on_log(format!("Không mở được bộ đệm âm thanh: {e}"));
            return;
        }
    };
    let addr = match resolve_addr(&host, port) {
        Some(a) => a,
        None => {
            on_log(format!("Địa chỉ Máy 1 không hợp lệ cho âm thanh: {host}"));
            return;
        }
    };

    let mut waiting_logged = false;
    let mut pcm_scratch: Vec<i16> = Vec::with_capacity(8192);
    while !shared.stop.load(Ordering::Acquire) {
        let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(700)) {
            Ok(s) => s,
            Err(_) => {
                shared.connected.store(false, Ordering::Release);
                if !waiting_logged {
                    waiting_logged = true;
                    on_log(format!("Đang chờ âm thanh từ Máy 1 (cổng {port})..."));
                }
                let deadline = Instant::now() + Duration::from_millis(900);
                while Instant::now() < deadline && !shared.stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(60));
                }
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        // Send our webcam-mic preference immediately and keep a write clone for live toggles.
        let ctrl = stream.try_clone().ok();
        if let Some(mut c) = ctrl {
            let _ = c.set_write_timeout(Some(Duration::from_millis(500)));
            let _ = send_control_webcam_mic(
                &mut c,
                shared.webcam_mic_wanted.load(Ordering::Acquire),
            );
            let mut guard = match shared.control_stream.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *guard = Some(c);
        }
        waiting_logged = false;
        let mut got_first = false;
        let mut last_rx = Instant::now();
        let mut len_buf = [0u8; 4];

        loop {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            // Metadata alone must not keep a dead PCM connection looking healthy.
            if last_rx.elapsed()>Duration::from_millis(2500) {break;}
            let read_res = stream.read_exact(&mut len_buf);
            match read_res {
                Ok(()) => {}
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
                {
                    if last_rx.elapsed() > Duration::from_millis(2_500) {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_MESSAGE_BYTES {
                break;
            }
            let mut payload = vec![0u8; len];
            if stream.read_exact(&mut payload).is_err() {
                break;
            }
            match payload[0] {
                MSG_PCM_S16 => {
                    let data = &payload[1..];
                    let even = data.len() & !1;
                    if even == 0 {
                        continue;
                    }
                    pcm_scratch.clear();
                    for pair in data[..even].chunks_exact(2) {
                        pcm_scratch.push(i16::from_le_bytes([pair[0], pair[1]]));
                    }
                    last_rx=Instant::now();
                    writer.write_network_audio(&pcm_scratch);
                    shared.last_packet_ms.store(now_tick_ms(), Ordering::Release);
                    shared.connected.store(true, Ordering::Release);
                    if !got_first {
                        got_first = true;
                        on_log("Đã nhận âm thanh từ Máy 1.".to_owned());
                    }
                }
                MSG_METADATA => {
                    if let Ok(text) = std::str::from_utf8(&payload[1..]) {
                        let text = text.trim();
                        if !text.is_empty() {
                            let changed = match shared.metadata.lock() {
                                Ok(mut g) => {
                                    if g.as_str() != text {
                                        *g = text.to_owned();
                                        true
                                    } else {
                                        false
                                    }
                                }
                                Err(p) => {
                                    let mut g = p.into_inner();
                                    *g = text.to_owned();
                                    true
                                }
                            };
                            if changed {
                                on_log(format!("Nguồn âm thanh Máy 1: {text}"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        {
            let mut guard = match shared.control_stream.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *guard = None;
        }
        shared.connected.store(false, Ordering::Release);
        if !shared.stop.load(Ordering::Acquire) {
            on_log("Mất âm thanh từ Máy 1, đang thử lại...".to_owned());
        }
    }
    shared.connected.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanstream_shm::ShmAudioReader;

    fn free_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        listener.local_addr().unwrap().port()
    }

    fn unique_shm_name() -> String {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("Local\\LANStream_Test_AudioLink_{}_{}", std::process::id(), n)
    }

    #[test]
    fn audio_link_streams_pcm_and_metadata_to_shm_ring() {
        let port = free_port();
        let shm_name = unique_shm_name();
        let server_logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sl = Arc::clone(&server_logs);
        let server = AudioStreamServer::start(
            port,
            Arc::new(move |m| {
                if let Ok(mut g) = sl.lock() {
                    g.push(m);
                }
            }),
        )
        .expect("audio server start");
        server.set_metadata("Theo phần mềm: chrome.exe · Mic webcam: bật");

        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let lc = Arc::clone(&logs);
        let client = AudioStreamClient::start_impl(
            "127.0.0.1".to_owned(),
            port,
            Arc::new(move |m| {
                if let Ok(mut g) = lc.lock() {
                    g.push(m);
                }
            }),
            Some(shm_name.clone()),
            true,
        );

        // Push a constant stereo pattern: L=+3000, R=-3000, 480 frames per packet.
        let mut pcm = Vec::with_capacity(480 * 4);
        for i in 0..480 {
            let l: i16 = 3000 + (i % 7) as i16;
            let r: i16 = -3000 - (i % 5) as i16;
            pcm.extend_from_slice(&l.to_le_bytes());
            pcm.extend_from_slice(&r.to_le_bytes());
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut connected = false;
        while Instant::now() < deadline {
            server.push_pcm_s16(&pcm);
            if client.is_connected() {
                connected = true;
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(connected, "client did not connect: {logs:?}");
        assert!(client.metadata().contains("chrome.exe"));
        assert!(client.metadata().contains("Mic webcam: bật"));
        // Receiver → sender webcam-mic toggle travels over the reverse direction.
        client.set_webcam_mic(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && server.remote_webcam_mic_enabled() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!server.remote_webcam_mic_enabled(), "mic-off control did not reach sender");
        client.set_webcam_mic(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !server.remote_webcam_mic_enabled() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(server.remote_webcam_mic_enabled(), "mic-on control did not reach sender");

        // Keep feeding while reading the SHM ring from a separate reader.
        let reader = ShmAudioReader::open_named(&shm_name).expect("audio reader");
        let mut cursor: u64 = 0;
        let mut out = vec![0i16; 480 * 2];
        let mut found = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            server.push_pcm_s16(&pcm);
            if reader.read_s16_stereo(&mut cursor, &mut out) {
                if out.iter().any(|&v| v.abs() > 2000) {
                    found = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(found, "no PCM reached the audio SHM ring; logs={logs:?}");
        client.stop();
        server.stop();
    }

    #[test]
    fn audio_link_server_rejects_busy_new_port() {
        let port = free_port();
        let blocker = TcpListener::bind(("0.0.0.0", port)).expect("blocker bind");
        let res = AudioStreamServer::start(port, Arc::new(|_| {}));
        assert!(res.is_err());
        drop(blocker);
    }
}
