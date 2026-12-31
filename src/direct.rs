//! LANStream direct stream (certificate-free LAN bridge).
//!
//! Sender (May 1) owns a TCP server that accepts any client on the LAN - no X.509
//! certificate exchange, no pairing PIN. Frame wire layout (big-endian):
//!
//!   VideoFrame : conn_id u16 | seq u32 | flags u8 | pts_ms u64 | w u16 | h u16 | au_len u32 | au bytes
//!   flags bit0 = keyframe
//!
//! The H.264/H.265 access unit is Annex-B (SPS/PPS precede IDR). Audio and webcam keep
//! their existing length-prefixed links (48210 / 48197).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::transport::{DirectMsg, DIRECT_STREAM_PORT};

const MAX_AU_BYTES: usize = 16 * 1024 * 1024;

/// A decoded/encoded video access unit ready for the wire.
#[derive(Clone)]
pub struct VideoAu {
    pub seq: u32,
    pub keyframe: bool,
    pub pts_ms: u64,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
    pub codec: u8, // 1=H264 2=HEVC
}

struct LatestAu {
    au: Option<Arc<VideoAu>>,
    seq: u32,
}

struct ServerShared {
    stop: AtomicBool,
    latest: Mutex<LatestAu>,
    cv: Condvar,
    clients: AtomicU64,
    frames: AtomicU64,
}

/// Handle that lets the encoder publish without owning the server.
#[derive(Clone)]
pub struct DirectPublisher {
    shared: Arc<ServerShared>,
}

impl DirectPublisher {
    pub fn publish(&self, au: VideoAu) {
        let mut latest = match self.shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        latest.seq = latest.seq.wrapping_add(1);
        latest.au = Some(Arc::new(au));
        drop(latest);
        self.shared.cv.notify_all();
    }
}

/// Sender-side broadcast server. One instance per sender session.
pub struct DirectServer {
    shared: Arc<ServerShared>,
    join: Mutex<Option<JoinHandle<()>>>,
    port: u16,
}

impl DirectServer {
    pub fn start(port: u16, on_log: Arc<dyn Fn(String) + Send + Sync>) -> Result<Self, String> {
        let listener = TcpListener::bind(("0.0.0.0", port))
            .map_err(|e| format!("Không mở được cổng video trực tiếp {port}: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Không đặt được nonblocking cho cổng {port}: {e}"))?;
        let shared = Arc::new(ServerShared {
            stop: AtomicBool::new(false),
            latest: Mutex::new(LatestAu { au: None, seq: 0 }),
            cv: Condvar::new(),
            clients: AtomicU64::new(0),
            frames: AtomicU64::new(0),
        });
        let thread_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("lanstream-direct-video".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    accept_loop(listener, thread_shared, on_log);
                }));
            })
            .map_err(|e| format!("Không tạo được luồng video trực tiếp: {e}"))?;
        Ok(Self {
            shared,
            join: Mutex::new(Some(join)),
            port,
        })
    }

    /// Cloneable publisher handle for the encoder thread.
    pub fn publisher(&self) -> DirectPublisher {
        DirectPublisher { shared: Arc::clone(&self.shared) }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn client_count(&self) -> u64 {
        self.shared.clients.load(Ordering::Relaxed)
    }

    pub fn frames_sent(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// Publishes an encoded access unit to every connected receiver.
    pub fn publish(&self, au: VideoAu) {
        let mut latest = match self.shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        latest.seq = latest.seq.wrapping_add(1);
        latest.au = Some(Arc::new(au));
        drop(latest);
        self.shared.cv.notify_all();
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.cv.notify_all();
        let handle = match self.join.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(handle) = handle {
            let deadline = std::time::Instant::now() + Duration::from_millis(1_200);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for DirectServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<ServerShared>, on_log: Arc<dyn Fn(String) + Send + Sync>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, addr)) => {
                shared.clients.fetch_add(1, Ordering::Relaxed);
                on_log(format!("Máy 2 kết nối kênh video trực tiếp ({addr}) — không xác thực chứng chỉ"));
                let client_shared = Arc::clone(&shared);
                let log = Arc::clone(&on_log);
                let _ = thread::Builder::new()
                    .name("lanstream-direct-client".to_owned())
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            client_loop(stream, client_shared);
                        }));
                        log(format!("Máy 2 ngắt kênh video trực tiếp ({addr})"));
                    });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn encode_video_frame(au: &VideoAu) -> Vec<u8> {
    let total = 2 + 4 + 1 + 8 + 2 + 2 + 4 + au.data.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&DIRECT_STREAM_PORT.to_be_bytes());
    out.extend_from_slice(&au.seq.to_be_bytes());
    out.push(if au.keyframe { 1 } else { 0 });
    out.extend_from_slice(&au.pts_ms.to_be_bytes());
    out.extend_from_slice(&au.width.to_be_bytes());
    out.extend_from_slice(&au.height.to_be_bytes());
    out.extend_from_slice(&(au.data.len() as u32).to_be_bytes());
    out.extend_from_slice(&au.data);
    out
}

fn client_loop(mut stream: TcpStream, shared: Arc<ServerShared>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(900)));
    // Wire is purely fixed 23-byte frame headers + AU payload (no HelloAck on the video
    // socket); the receiver just reads frames. Hello/HelloAck remain in the control protocol.
    let mut last_seq = 0u32;
    let mut sent_first = false;
    while !shared.stop.load(Ordering::Acquire) {
        let mut guard = match shared.latest.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.au.is_none() || (sent_first && guard.seq == last_seq) {
            let (g, _) = match shared.cv.wait_timeout(guard, Duration::from_millis(300)) {
                Ok(v) => v,
                Err(p) => p.into_inner(),
            };
            guard = g;
        }
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let au = match guard.au.clone() {
            Some(a) => a,
            None => continue,
        };
        let seq = guard.seq;
        drop(guard);
        if sent_first && seq == last_seq {
            continue;
        }
        last_seq = seq;
        let wire = encode_video_frame(&au);
        if stream.write_all(&wire).is_err() {
            break;
        }
        shared.frames.fetch_add(1, Ordering::Relaxed);
        sent_first = true;
    }
}

// --- Receiver-side client ---

struct ClientShared {
    stop: AtomicBool,
    connected: AtomicBool,
    frames: AtomicU64,
    last_seq: AtomicU64,
}

/// Receiver-side direct video client. No certificate or host-key check: LANStream
/// trusts the local LAN by design.
pub struct DirectClient {
    shared: Arc<ClientShared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl DirectClient {
    pub fn start(host: String, port: u16, on_au: Arc<dyn Fn(VideoAu) + Send + Sync>) -> Self {
        let shared = Arc::new(ClientShared {
            stop: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            last_seq: AtomicU64::new(0),
        });
        let shared_t = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("lanstream-direct-recv".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    receive_loop(host, port, shared_t, on_au);
                }));
            })
            .ok();
        Self {
            shared,
            join: Mutex::new(join),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let handle = match self.join.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(handle) = handle {
            let deadline = std::time::Instant::now() + Duration::from_millis(1_500);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for DirectClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn receive_loop(
    host: String,
    port: u16,
    shared: Arc<ClientShared>,
    on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
) {
    use std::net::ToSocketAddrs;
    let addr = match (host.trim(), port).to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return,
    };
    let mut hello_sent = false;
    while !shared.stop.load(Ordering::Acquire) {
        let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(700)) {
            Ok(s) => s,
            Err(_) => {
                shared.connected.store(false, Ordering::Release);
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        if !hello_sent {
            let hello = crate::transport::encode_direct_frame(DirectMsg::Hello, b"lanstream-receiver");
            let _ = stream.write_all(&hello);
            hello_sent = true;
        }
        shared.connected.store(true, Ordering::Release);
        let mut header = [0u8; 2 + 4 + 1 + 8 + 2 + 2 + 4];
        loop {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            match read_exact_timeout(&mut stream, &mut header, &shared.stop) {
                Ok(true) => {}
                _ => break,
            }
            let conn_id = u16::from_be_bytes([header[0], header[1]]);
            let seq = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
            let flags = header[6];
            let pts_ms = u64::from_be_bytes([
                header[7], header[8], header[9], header[10], header[11], header[12], header[13], header[14],
            ]);
            let width = u16::from_be_bytes([header[15], header[16]]);
            let height = u16::from_be_bytes([header[17], header[18]]);
            let au_len = u32::from_be_bytes([header[19], header[20], header[21], header[22]]);
            if conn_id != DIRECT_STREAM_PORT || au_len as usize > MAX_AU_BYTES {
                break;
            }
            let mut data = vec![0u8; au_len as usize];
            match read_exact_timeout(&mut stream, &mut data, &shared.stop) {
                Ok(true) => {}
                _ => break,
            }
            shared.frames.fetch_add(1, Ordering::Relaxed);
            shared.last_seq.store(seq as u64, Ordering::Relaxed);
            on_au(VideoAu {
                seq,
                keyframe: flags & 1 != 0,
                pts_ms,
                width,
                height,
                data,
                codec: 0,
            });
        }
        shared.connected.store(false, Ordering::Release);
        thread::sleep(Duration::from_millis(400));
    }
}

fn read_exact_timeout(stream: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> std::io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frame_header_layout_roundtrip() {
        let au = VideoAu {
            seq: 42,
            keyframe: true,
            pts_ms: 0x0102030405060708,
            width: 1920,
            height: 1080,
            data: vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB],
            codec: 1,
        };
        let wire = encode_video_frame(&au);
        assert_eq!(&wire[0..2], &DIRECT_STREAM_PORT.to_be_bytes());
        assert_eq!(&wire[2..6], &42u32.to_be_bytes());
        assert_eq!(wire[6], 1);
        assert_eq!(u16::from_be_bytes([wire[15], wire[16]]), 1920);
        assert_eq!(u16::from_be_bytes([wire[17], wire[18]]), 1080);
        assert_eq!(u32::from_be_bytes([wire[19], wire[20], wire[21], wire[22]]) as usize, 7);
        assert_eq!(&wire[23..], &[0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
    }

    #[test]
    fn direct_stream_port_is_dedicated() {
        assert_eq!(DIRECT_STREAM_PORT, 48300);
    }
}
