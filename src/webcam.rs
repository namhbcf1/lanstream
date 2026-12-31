//! Sender → receiver webcam side-channel (video only, no windows anywhere).
//!
//! * Sender (Máy 1): [`start_server`] captures the selected camera with Media
//!   Foundation (video stream only), encodes each frame to JPEG with WIC and
//!   serves length-prefixed messages over TCP on [`WEBCAM_TCP_PORT`] to any
//!   LANStream receiver.
//! * Receiver (Máy 2): [`start_remote_feed`] connects to the sender's webcam
//!   server, decodes JPEG frames with WIC, composes the NV12 bubble canvas and
//!   publishes it through `lanstream_shm::WebcamOverlayWriter` (the tap DLL
//!   blends it into the virtual Capture Card). It never touches local cameras.
//!
//! No window (topmost or otherwise), no GDI rendering and no audio are used.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::panic::AssertUnwindSafe;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HGLOBAL};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGR, IWICBitmapFrameEncode, IWICImagingFactory, IWICPalette,
    WICBitmapDitherTypeNone, WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample,
    IMFSourceReader, MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_RGB32,
    MFSTARTUP_NOSOCKET, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, STATFLAG_NONAME, STATSTG,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// TCP port (already open in the LANStream firewall rules) used for the
/// sender's webcam JPEG side-channel.
pub const WEBCAM_TCP_PORT: u16 = 48197;

/// Media Foundation API version (same value used by `aac_mft.rs`).
const MF_API_VERSION: u32 = 0x0002_0070;

/// Retry interval after a camera open/read failure on the sender.
const RETRY_INTERVAL: Duration = Duration::from_millis(2000);
/// Bounded join for the server's accept + capture threads.
const SERVER_STOP_JOIN_TIMEOUT: Duration = Duration::from_millis(1000);
/// Bounded join for the receiver feed thread (socket read timeout is 500 ms).
const FEED_STOP_JOIN_TIMEOUT: Duration = Duration::from_millis(1500);
/// Receiver TCP connect timeout per attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(700);
/// Receiver socket read timeout (keeps the loop responsive to `stop()`).
const READ_TIMEOUT: Duration = Duration::from_millis(500);
/// Per-client write timeout on the sender (slow clients are dropped).
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(1000);
/// `is_connected()` is true while a frame arrived within this window.
const CONNECTED_WINDOW_MS: u64 = 2000;
/// Receiver delay between (re)connect attempts.
const RECONNECT_DELAY: Duration = Duration::from_millis(1000);
/// Sanity cap for camera frame dimensions (8K).
const MAX_FRAME_DIM: usize = 8192;
/// Prefix of LANStream's own DirectShow virtual capture cards
/// ("LANStream Capture Card", "LANStream Capture P2", "LANStream Capture P3").
/// Those must never be picked as the webcam source.
const EXCLUDED_CAMERA_PREFIX: &str = "lanstream capture";

/// Wire protocol: 4-byte big-endian payload length, then payload.
/// `payload[0]` is the message type, `payload[1..]` the body.
const MSG_TYPE_JPEG: u8 = 1;
const MSG_TYPE_NAME: u8 = 2;
/// Maximum accepted payload length (JPEG frames are far smaller).
const MAX_MESSAGE_PAYLOAD: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Public API — camera discovery + selection helpers
// ---------------------------------------------------------------------------

/// Friendly names of all eligible video-capture devices (Media Foundation).
/// Empty when none. Devices named "LANStream Capture*" (our own virtual capture
/// cards) are filtered out.
///
/// Safe to call from any thread, including a UI thread without COM initialized;
/// tolerant of an already-initialized apartment (`RPC_E_CHANGED_MODE`).
pub fn list_webcams() -> Vec<String> {
    let mut names = Vec::new();
    unsafe {
        let co_inited = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        if MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET).is_ok() {
            if let Ok(devices) = enumerate_video_devices() {
                for device in &devices {
                    if let Some(name) = device_friendly_name(device) {
                        if is_eligible_camera_name(&name) {
                            names.push(name);
                        }
                    }
                }
            }
            let _ = MFShutdown();
        }
        if co_inited {
            CoUninitialize();
        }
    }
    names
}

/// True when the friendly name may be used as the webcam source.
/// Excludes LANStream's own virtual capture devices ("LANStream Capture …").
pub fn is_eligible_camera_name(name: &str) -> bool {
    !name
        .trim()
        .to_ascii_lowercase()
        .starts_with(EXCLUDED_CAMERA_PREFIX)
}

// ---------------------------------------------------------------------------
// Public API — sender side
// ---------------------------------------------------------------------------

/// Sender-side (Máy 1) webcam capture + JPEG TCP server. `Send`.
pub struct WebcamStreamServer {
    shared: Arc<ServerShared>,
    camera_join: Option<JoinHandle<()>>,
    accept_join: Option<JoinHandle<()>>,
}

impl WebcamStreamServer {
    /// Stops serving: sets the stop flag, wakes waiting client threads and
    /// joins the accept + capture threads with a bounded wait (≤ ~1 s).
    /// Idempotent. If the capture thread is stuck inside a driver call it is
    /// detached and exits as soon as the call returns.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.frame_condvar.notify_all();
        let deadline = Instant::now() + SERVER_STOP_JOIN_TIMEOUT;
        // The accept thread polls the stop flag every ~25 ms, join it first so
        // the capture thread can use the remaining budget.
        join_bounded(self.accept_join.take(), deadline);
        join_bounded(self.camera_join.take(), deadline);
    }

    /// Friendly name of the selected camera (or last selected). Cached; never
    /// touches COM/Media Foundation.
    pub fn camera_name(&self) -> Option<String> {
        lock_or_recover(&self.shared.camera_name).clone()
    }
}

impl Drop for WebcamStreamServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the sender-side webcam server on `0.0.0.0:port`.
///
/// * `device_name`: exact friendly name chosen by the user (case-insensitive).
///   `None`/empty/missing → first eligible camera (a short note is logged when
///   the requested device is missing).
/// * Returns `Ok(None)` when this machine has no eligible camera at all — no
///   listener is bound and no thread is spawned (silent).
/// * Returns `Err(msg)` when the TCP port cannot be bound or a thread cannot
///   be spawned.
pub fn start_server(
    device_name: Option<String>,
    port: u16,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<Option<WebcamStreamServer>, String> {
    start_server_with_cameras(list_webcams(), device_name, port, on_log)
}

/// Same as [`start_server`] but with an already-enumerated camera list, so the
/// "no eligible camera" branch can be unit-tested deterministically.
fn start_server_with_cameras(
    cameras: Vec<String>,
    device_name: Option<String>,
    port: u16,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<Option<WebcamStreamServer>, String> {
    let requested = device_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(selection) = select_camera(&cameras, requested.as_deref(), None) else {
        // No eligible camera: return before binding so the port stays free and
        // nothing is cached.
        return Ok(None);
    };
    // Acquire from the process-global listener cache: a port bound earlier in
    // this process is reused (still listening), so stopping and immediately
    // restarting Gửi on the same port cannot fail with AddrInUse because an old
    // accepted socket sits in TIME_WAIT. A brand-new port still binds here and
    // returns Err when another process owns it.
    let listener = acquire_listener(port)?;
    let shared = Arc::new(ServerShared {
        stop: AtomicBool::new(false),
        camera_name: Mutex::new(Some(selection.name.clone())),
        latest: Mutex::new(LatestFrame {
            seq: 0,
            jpeg: None,
            name: Some(selection.name),
            name_seq: 1,
        }),
        frame_condvar: Condvar::new(),
    });

    let camera_shared = Arc::clone(&shared);
    let camera_join = thread::Builder::new()
        .name("lanstream-webcam-capture".to_string())
        .spawn(move || {
            // Never let a panic escape the worker thread.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                server_camera_thread(camera_shared, requested, on_log);
            }));
        })
        .map_err(|e| format!("Không tạo được luồng camera webcam: {e}"))?;

    let accept_shared = Arc::clone(&shared);
    let accept_join = match thread::Builder::new()
        .name("lanstream-webcam-accept".to_string())
        .spawn(move || {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                accept_clients(listener, accept_shared);
            }));
        }) {
        Ok(handle) => handle,
        Err(e) => {
            shared.stop.store(true, Ordering::Release);
            shared.frame_condvar.notify_all();
            join_bounded(Some(camera_join), Instant::now() + SERVER_STOP_JOIN_TIMEOUT);
            return Err(format!("Không tạo được luồng nhận kết nối webcam: {e}"));
        }
    };

    Ok(Some(WebcamStreamServer {
        shared,
        camera_join: Some(camera_join),
        accept_join: Some(accept_join),
    }))
}

// ---------------------------------------------------------------------------
// Public API — receiver side
// ---------------------------------------------------------------------------

/// Receiver-side (Máy 2) remote webcam feed. Connects to the sender's webcam
/// server, decodes JPEG frames and publishes the NV12 overlay canvas. `Send`.
pub struct WebcamFeed {
    shared: Arc<FeedShared>,
    join: Option<JoinHandle<()>>,
}

impl WebcamFeed {
    /// Stops the feed: marks the shared overlay as stopped and joins the worker
    /// with a bounded wait (≤ 1.5 s). Safe to call multiple times.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        // Hide the overlay right away, even if the worker is still blocked in a
        // socket call. Idempotent and cheap (header atomics only).
        if let Ok(writer) = lanstream_shm::WebcamOverlayWriter::open_default() {
            writer.mark_stopped();
        }
        if let Some(handle) = self.join.take() {
            join_bounded(Some(handle), Instant::now() + FEED_STOP_JOIN_TIMEOUT);
        }
    }

    /// Last camera name metadata received from Máy 1 (`None` until received).
    /// Cheap: reads a cached string, never touches COM or the network.
    pub fn camera_name(&self) -> Option<String> {
        lock_or_recover(&self.shared.camera_name).clone()
    }

    /// True while frames from Máy 1 arrived within the last ~2 s and the feed
    /// is not stopping.
    pub fn is_connected(&self) -> bool {
        if self.shared.stop.load(Ordering::Acquire) {
            return false;
        }
        let last = self.shared.last_frame_ms.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        self.shared.now_ms().saturating_sub(last) <= CONNECTED_WINDOW_MS
    }
}

impl Drop for WebcamFeed {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the receiver-side remote webcam feed. The thread starts immediately
/// and retries the TCP connection to `host_ip:port` every ~1 s until stopped.
/// It never opens a local camera. Returns `Err` only if the thread cannot be
/// spawned (or the overlay canvas geometry is invalid).
pub fn start_remote_feed(
    host_ip: String,
    port: u16,
    video_w: u32,
    video_h: u32,
    mirror: bool,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<WebcamFeed, String> {
    let shared = Arc::new(FeedShared {
        stop: AtomicBool::new(false),
        camera_name: Mutex::new(None),
        last_frame_ms: AtomicU64::new(0),
        epoch: Instant::now(),
    });
    let thread_shared = Arc::clone(&shared);
    let join = thread::Builder::new()
        .name("lanstream-webcam-remote".to_string())
        .spawn(move || {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                remote_feed_thread(thread_shared, host_ip, port, video_w, video_h, mirror, on_log);
            }));
        })
        .map_err(|e| format!("Không tạo được luồng nhận webcam: {e}"))?;
    Ok(WebcamFeed {
        shared,
        join: Some(join),
    })
}

struct FeedShared {
    stop: AtomicBool,
    camera_name: Mutex<Option<String>>,
    /// Milliseconds since `epoch` when the last frame was published; 0 = none.
    last_frame_ms: AtomicU64,
    epoch: Instant,
}

impl FeedShared {
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis().min(u64::MAX as u128) as u64
    }
}

struct ServerShared {
    stop: AtomicBool,
    camera_name: Mutex<Option<String>>,
    latest: Mutex<LatestFrame>,
    frame_condvar: Condvar,
}

/// Newest frame + camera name shared between the capture thread and clients.
struct LatestFrame {
    /// Incremented for every published JPEG frame. Clients send the newest
    /// `seq` they see, so slow clients naturally skip intermediate frames.
    seq: u64,
    /// Newest JPEG bytes (raw, without the protocol type byte).
    jpeg: Option<Arc<Vec<u8>>>,
    /// Current camera friendly name.
    name: Option<String>,
    /// Incremented when `name` changes; clients (re)send metadata on change.
    name_seq: u64,
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-global cache of bound listening sockets keyed by TCP port.
///
/// The original `TcpListener` stays bound and cached until process exit; each
/// accept thread (and each `start_server` call on the same port) gets a cloned
/// handle to that same listening socket. Consequently, stopping the server
/// never closes the listening socket, so an immediately restarted `Gửi` on the
/// same port reuses it instead of failing with `AddrInUse` because a previously
/// accepted socket is still in TIME_WAIT. Binding a *new* port owned by another
/// process still fails with an error.
fn listener_cache() -> &'static Mutex<HashMap<u16, TcpListener>> {
    static CACHE: OnceLock<Mutex<HashMap<u16, TcpListener>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns a listener for `0.0.0.0:port`: a clone of the cached listener when
/// this port was already bound in this process, otherwise a freshly bound
/// listener (whose original is cached and kept alive until process exit).
fn acquire_listener(port: u16) -> Result<TcpListener, String> {
    let mut cache = lock_or_recover(listener_cache());
    if let Some(cached) = cache.get(&port) {
        return cached
            .try_clone()
            .map_err(|e| format!("Không nhân bản được cổng {port} cho webcam: {e}"));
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
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt + 1 < max_attempts => {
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
        format!("Không mở được cổng {port} cho webcam: {e}")
    })?;
    let accept_clone = listener
        .try_clone()
        .map_err(|e| format!("Không nhân bản được cổng {port} cho webcam: {e}"))?;
    // Keep the original bound for the lifetime of the process; the accept
    // thread owns only the clone.
    cache.insert(port, listener);
    Ok(accept_clone)
}

/// Waits for `handle` to finish until `deadline`, then joins it. If the
/// deadline passes the thread is detached (it will finish on its own).
fn join_bounded(handle: Option<JoinHandle<()>>, deadline: Instant) {
    let Some(handle) = handle else {
        return;
    };
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if Instant::now() >= deadline {
            drop(handle);
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn log_status(on_log: &Arc<dyn Fn(String) + Send + Sync>, msg: String) {
    let cb = Arc::clone(on_log);
    let _ = std::panic::catch_unwind(AssertUnwindSafe(move || cb(msg)));
}

// ---------------------------------------------------------------------------
// Camera selection (pure, unit-tested)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct CameraSelection {
    /// Index into the input camera list.
    index: usize,
    /// Trimmed friendly name of the chosen camera.
    name: String,
    /// `Some(requested)` when the user's requested camera was not found.
    fallback_from: Option<String>,
}

/// Chooses a camera from `cameras`:
/// 1. exact case-insensitive match for `requested`, if present and eligible;
/// 2. else exact case-insensitive match for `preferred` (last camera used);
/// 3. else the first eligible camera.
///
/// Ineligible names ("LANStream Capture*") and blank names are ignored.
/// Returns `None` when no eligible camera exists.
fn select_camera(
    cameras: &[String],
    requested: Option<&str>,
    preferred: Option<&str>,
) -> Option<CameraSelection> {
    let requested = requested.map(str::trim).filter(|s| !s.is_empty());
    let preferred = preferred.map(str::trim).filter(|s| !s.is_empty());

    let mut first_eligible: Option<(usize, &str)> = None;
    for (index, raw) in cameras.iter().enumerate() {
        let name = raw.trim();
        if name.is_empty() || !is_eligible_camera_name(name) {
            continue;
        }
        if first_eligible.is_none() {
            first_eligible = Some((index, name));
        }
        if let Some(req) = requested {
            if name.eq_ignore_ascii_case(req) {
                return Some(CameraSelection {
                    index,
                    name: name.to_string(),
                    fallback_from: None,
                });
            }
        }
    }

    // Requested camera not found (or none requested): prefer the last used one.
    if let Some(pref) = preferred {
        for (index, raw) in cameras.iter().enumerate() {
            let name = raw.trim();
            if name.is_empty() || !is_eligible_camera_name(name) {
                continue;
            }
            if name.eq_ignore_ascii_case(pref) {
                return Some(CameraSelection {
                    index,
                    name: name.to_string(),
                    fallback_from: requested.map(str::to_string),
                });
            }
        }
    }

    let (index, name) = first_eligible?;
    Some(CameraSelection {
        index,
        name: name.to_string(),
        fallback_from: requested.map(str::to_string),
    })
}

// ---------------------------------------------------------------------------
// Wire protocol helpers (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Validates a payload length and returns its 4-byte big-endian prefix.
/// Zero-length and oversize (> [`MAX_MESSAGE_PAYLOAD`]) payloads are rejected.
fn encode_length(payload_len: usize) -> Option<[u8; 4]> {
    if payload_len == 0 || payload_len > MAX_MESSAGE_PAYLOAD {
        return None;
    }
    Some((payload_len as u32).to_be_bytes())
}

/// Parses a 4-byte big-endian length prefix; rejects 0 and oversize values.
fn decode_length(header: [u8; 4]) -> Option<usize> {
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_MESSAGE_PAYLOAD {
        None
    } else {
        Some(len)
    }
}

/// Builds `[len BE][payload]` for a complete protocol message.
fn encode_message(payload: &[u8]) -> Option<Vec<u8>> {
    let header = encode_length(payload.len())?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    Some(out)
}

/// Builds the `[len BE][type = 2][name UTF-8]` metadata message.
fn build_name_message(name: &str) -> Option<Vec<u8>> {
    let mut payload = Vec::with_capacity(1 + name.len());
    payload.push(MSG_TYPE_NAME);
    payload.extend_from_slice(name.as_bytes());
    encode_message(&payload)
}

/// Builds the `[len BE][type = 1][jpeg bytes]` message (test helper; the sender
/// writes header + type + JPEG straight to the socket to avoid an extra copy of
/// the frame).
#[cfg(test)]
fn build_jpeg_message(jpeg: &[u8]) -> Option<Vec<u8>> {
    if jpeg.is_empty() {
        return None;
    }
    let payload_len = jpeg.len().checked_add(1)?;
    let header = encode_length(payload_len)?;
    let mut out = Vec::with_capacity(5 + jpeg.len());
    out.extend_from_slice(&header);
    out.push(MSG_TYPE_JPEG);
    out.extend_from_slice(jpeg);
    Some(out)
}

/// Writes `[len BE][type = 2][name]` to a client socket. Returns false on error.
fn send_name_message(stream: &mut TcpStream, name: &str) -> bool {
    match build_name_message(name) {
        Some(message) => stream.write_all(&message).is_ok(),
        None => false,
    }
}

/// Writes `[len BE][type = 1][jpeg]` to a client socket without building an
/// intermediate copy of the JPEG. Returns false on error.
fn send_jpeg_message(stream: &mut TcpStream, jpeg: &[u8]) -> bool {
    if jpeg.is_empty() {
        return false;
    }
    let Some(payload_len) = jpeg.len().checked_add(1) else {
        return false;
    };
    let Some(header) = encode_length(payload_len) else {
        return false;
    };
    let mut prefix = [0u8; 5];
    prefix[..4].copy_from_slice(&header);
    prefix[4] = MSG_TYPE_JPEG;
    stream.write_all(&prefix).is_ok() && stream.write_all(jpeg).is_ok()
}

fn is_timeout_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

enum ReadMsg {
    Message,
    WouldBlock,
    Closed,
}

/// Stateful length-prefixed message reader. Socket read timeouts can fire in
/// the middle of a header or payload; partial progress is retained so the next
/// call resumes exactly where it stopped (a plain `read_exact` would lose the
/// bytes already consumed).
struct MessageReader {
    header: [u8; 4],
    header_filled: usize,
    payload_len: usize,
    payload: Vec<u8>,
    payload_filled: usize,
}

impl MessageReader {
    fn new() -> Self {
        Self {
            header: [0u8; 4],
            header_filled: 0,
            payload_len: 0,
            payload: Vec::new(),
            payload_filled: 0,
        }
    }

    fn read_from(&mut self, stream: &mut TcpStream, stop: &AtomicBool) -> ReadMsg {
        loop {
            if stop.load(Ordering::Acquire) {
                return ReadMsg::Closed;
            }
            while self.header_filled < 4 {
                match stream.read(&mut self.header[self.header_filled..]) {
                    Ok(0) => return ReadMsg::Closed,
                    Ok(n) => self.header_filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if is_timeout_error(&e) => return ReadMsg::WouldBlock,
                    Err(_) => return ReadMsg::Closed,
                }
            }
            if self.payload_len == 0 {
                match decode_length(self.header) {
                    Some(len) => {
                        self.payload_len = len;
                        self.payload.clear();
                        self.payload.resize(len, 0);
                        self.payload_filled = 0;
                    }
                    None => return ReadMsg::Closed,
                }
            }
            while self.payload_filled < self.payload_len {
                match stream.read(&mut self.payload[self.payload_filled..]) {
                    Ok(0) => return ReadMsg::Closed,
                    Ok(n) => self.payload_filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if is_timeout_error(&e) => return ReadMsg::WouldBlock,
                    Err(_) => return ReadMsg::Closed,
                }
            }
            // Complete message is in `self.payload`; the caller reads it before
            // calling `read_from` again.
            self.header_filled = 0;
            self.payload_len = 0;
            self.payload_filled = 0;
            return ReadMsg::Message;
        }
    }
}

// ---------------------------------------------------------------------------
// Geometry and pixel packing (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Fits a `frame_w`×`frame_h` video inside a `dst_w`×`dst_h` canvas, preserving
/// aspect ratio and centering it (letterbox / pillarbox bars). Returns
/// `(x, y, width, height)` relative to the canvas origin, or all zeros for
/// degenerate inputs.
fn fit_rect(frame_w: i32, frame_h: i32, dst_w: i32, dst_h: i32) -> (i32, i32, i32, i32) {
    if frame_w <= 0 || frame_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return (0, 0, 0, 0);
    }
    let (fw, fh, dw, dh) = (frame_w as i64, frame_h as i64, dst_w as i64, dst_h as i64);
    let (w, h) = if fw * dh >= dw * fh {
        // Frame is at least as wide as the destination: fit to width.
        (dw, (dw * fh + fw / 2) / fw)
    } else {
        // Frame is narrower than the destination: fit to height.
        ((dh * fw + fh / 2) / fh, dh)
    };
    let w = w.clamp(1, dw);
    let h = h.clamp(1, dh);
    (((dw - w) / 2) as i32, ((dh - h) / 2) as i32, w as i32, h as i32)
}

/// Converts a BGRX camera buffer into a tightly packed, top-down BGRX frame.
///
/// * `src` starts at the lowest-address byte of the image data (what
///   `IMFMediaBuffer::Lock` returns, and the normalized base for the
///   `IMF2DBuffer::Lock2D` scanline-0 pointer).
/// * `src_stride` follows Media Foundation's convention: positive = top-down
///   (first memory row is the top row), negative = bottom-up (first memory row
///   is the bottom row). `abs(src_stride)` may be larger than `width * 4` when
///   rows are padded.
/// * `mirror` reverses each row horizontally (only used by tests here: the
///   sender encodes unmirrored frames; the receiver's `CanvasComposer` receives
///   the already-mirrored BGRX buffer from the JPEG decoder).
///
/// Returns `false` and leaves `dst` untouched when the dimensions/stride are
/// invalid or `src` is too small.
fn pack_bgrx(
    src: &[u8],
    width: usize,
    height: usize,
    src_stride: i32,
    mirror: bool,
    dst: &mut Vec<u8>,
) -> bool {
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return false;
    }
    let Some(row_bytes) = width.checked_mul(4) else {
        return false;
    };
    if src_stride == 0 || src_stride == i32::MIN {
        return false;
    }
    let abs_stride = src_stride.unsigned_abs() as usize;
    if abs_stride < row_bytes {
        return false;
    }
    let Some(need) = (height - 1)
        .checked_mul(abs_stride)
        .and_then(|v| v.checked_add(row_bytes))
    else {
        return false;
    };
    if src.len() < need {
        return false;
    }
    let Some(total) = row_bytes.checked_mul(height) else {
        return false;
    };

    dst.clear();
    dst.resize(total, 0);
    for y in 0..height {
        // Positive stride: memory row y is image row y (top-down).
        // Negative stride: memory row 0 is the bottom row (bottom-up).
        let src_row_idx = if src_stride > 0 { y } else { height - 1 - y };
        let src_off = src_row_idx * abs_stride;
        let src_row = &src[src_off..src_off + row_bytes];
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        if mirror {
            for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4).rev()) {
                d.copy_from_slice(s);
            }
        } else {
            dst_row.copy_from_slice(src_row);
        }
    }
    true
}

// ---------------------------------------------------------------------------
// WIC JPEG encode / decode
// ---------------------------------------------------------------------------

/// WIC JPEG encoder. The factory is created once and reused; each frame gets a
/// fresh in-memory stream + encoder instance (an `IWICBitmapEncoder` is
/// single-use after `Commit`). The input buffer is read in place.
struct JpegEncoder {
    factory: IWICImagingFactory,
    /// Reusable packed 24bpp BGR buffer for encoders that negotiate 24bppBGR
    /// (the standard WIC JPEG encoder does).
    packed: Vec<u8>,
}

impl JpegEncoder {
    fn new() -> Result<Self, String> {
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("không tạo được WIC factory: {e}"))?;
        Ok(Self {
            factory,
            packed: Vec::new(),
        })
    }

    /// Encodes top-down packed BGRX (`width * height * 4` bytes) to JPEG.
    fn encode(&mut self, bgrx: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
            return Err(format!("kích thước khung hình không hợp lệ ({width}x{height})"));
        }
        let Some(bgrx_stride) = width.checked_mul(4) else {
            return Err("kích thước khung hình quá lớn".to_string());
        };
        let Some(need) = bgrx_stride.checked_mul(height) else {
            return Err("kích thước khung hình quá lớn".to_string());
        };
        if bgrx.len() < need {
            return Err("bộ đệm khung hình quá nhỏ".to_string());
        }
        unsafe {
            // HGLOBAL grows on demand and is owned/freed by the stream.
            let stream = CreateStreamOnHGlobal(None::<&HGLOBAL>, BOOL(1))
                .map_err(|e| format!("CreateStreamOnHGlobal: {e}"))?;
            let encoder = self
                .factory
                .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                .map_err(|e| format!("CreateEncoder JPEG: {e}"))?;
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .map_err(|e| format!("Initialize encoder: {e}"))?;
            let mut frame_out: Option<IWICBitmapFrameEncode> = None;
            let mut options_out: Option<IPropertyBag2> = None;
            encoder
                .CreateNewFrame(&mut frame_out, &mut options_out)
                .map_err(|e| format!("CreateNewFrame: {e}"))?;
            let frame = frame_out.ok_or_else(|| "CreateNewFrame trả về null".to_string())?;
            frame
                .Initialize(options_out.as_ref())
                .map_err(|e| format!("Initialize frame: {e}"))?;
            frame
                .SetSize(width as u32, height as u32)
                .map_err(|e| format!("SetSize: {e}"))?;

            // Ask for 32bppBGR (matches the BGRX camera frame directly). The
            // WIC JPEG encoder negotiates down to 24bppBGR; in that case pack
            // B,G,R (dropping X/alpha) into a reusable buffer.
            let mut pixel_format = GUID_WICPixelFormat32bppBGR;
            frame
                .SetPixelFormat(&mut pixel_format)
                .map_err(|e| format!("SetPixelFormat: {e}"))?;
            enum Source<'a> {
                Bgrx(&'a [u8], u32),
                Packed(&'a [u8], u32),
            }
            let source = if pixel_format == GUID_WICPixelFormat32bppBGR {
                Source::Bgrx(&bgrx[..need], bgrx_stride as u32)
            } else if pixel_format == GUID_WICPixelFormat24bppBGR {
                let Some(packed_len) = width.checked_mul(height).and_then(|p| p.checked_mul(3))
                else {
                    return Err("kích thước khung hình quá lớn".to_string());
                };
                self.packed.clear();
                self.packed.resize(packed_len, 0);
                for (src, dst) in bgrx[..need]
                    .chunks_exact(4)
                    .zip(self.packed.chunks_exact_mut(3))
                {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                }
                Source::Packed(&self.packed[..packed_len], (width * 3) as u32)
            } else {
                return Err(format!(
                    "WIC JPEG không hỗ trợ định dạng điểm ảnh ({pixel_format:?})"
                ));
            };
            let (pixels, stride) = match source {
                Source::Bgrx(bytes, stride) => (bytes, stride),
                Source::Packed(bytes, stride) => (bytes, stride),
            };
            frame
                .SetResolution(96.0, 96.0)
                .map_err(|e| format!("SetResolution: {e}"))?;
            frame
                .WritePixels(height as u32, stride, pixels)
                .map_err(|e| format!("WritePixels: {e}"))?;
            frame
                .Commit()
                .map_err(|e| format!("Commit frame JPEG: {e}"))?;
            encoder
                .Commit()
                .map_err(|e| format!("Commit encoder JPEG: {e}"))?;

            // The stream length is the actual JPEG size; GlobalSize can be
            // larger than the written data because the HGLOBAL over-allocates.
            let mut stat: STATSTG = std::mem::zeroed();
            stream
                .Stat(&mut stat, STATFLAG_NONAME)
                .map_err(|e| format!("Stat stream: {e}"))?;
            let len = usize::try_from(stat.cbSize).unwrap_or(usize::MAX);
            if len < 2 || len > MAX_MESSAGE_PAYLOAD {
                return Err(format!("JPEG không hợp lệ ({len} byte)"));
            }
            let hglobal = GetHGlobalFromStream(&stream)
                .map_err(|e| format!("GetHGlobalFromStream: {e}"))?;
            if hglobal.0.is_null() {
                return Err("GetHGlobalFromStream trả về null".to_string());
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return Err("GlobalLock thất bại".to_string());
            }
            let mem_size = GlobalSize(hglobal);
            let copy_len = len.min(mem_size);
            let bytes = std::slice::from_raw_parts(ptr as *const u8, copy_len).to_vec();
            // GlobalUnlock reports failure when the lock count reaches zero, so
            // the result is intentionally ignored.
            let _ = GlobalUnlock(hglobal);
            if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
                return Err("JPEG không có header SOI".to_string());
            }
            Ok(bytes)
        }
    }
}

/// WIC JPEG decoder producing top-down packed BGRX (`GUID_WICPixelFormat32bppBGR`).
struct JpegDecoder {
    factory: IWICImagingFactory,
    /// Reusable output buffer of the last decoded frame.
    bgr: Vec<u8>,
}

impl JpegDecoder {
    fn new() -> Result<Self, String> {
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("không tạo được WIC factory: {e}"))?;
        Ok(Self {
            factory,
            bgr: Vec::new(),
        })
    }

    /// Decodes `jpeg` into `self.bgr` as packed top-down 32bppBGR/BGRX and
    /// returns `(width, height)`.
    fn decode(&mut self, jpeg: &[u8]) -> Result<(usize, usize), String> {
        if jpeg.len() < 4 {
            return Err("JPEG rỗng".to_string());
        }
        unsafe {
            let stream = SHCreateMemStream(Some(jpeg))
                .ok_or_else(|| "SHCreateMemStream thất bại".to_string())?;
            let decoder = self
                .factory
                .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
                .map_err(|e| format!("CreateDecoderFromStream: {e}"))?;
            let frame = decoder.GetFrame(0).map_err(|e| format!("GetFrame: {e}"))?;
            let mut w: u32 = 0;
            let mut h: u32 = 0;
            frame
                .GetSize(&mut w, &mut h)
                .map_err(|e| format!("GetSize: {e}"))?;
            let width = w as usize;
            let height = h as usize;
            if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
                return Err(format!("kích thước JPEG không hợp lệ ({width}x{height})"));
            }
            let converter = self
                .factory
                .CreateFormatConverter()
                .map_err(|e| format!("CreateFormatConverter: {e}"))?;
            converter
                .Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppBGR,
                    WICBitmapDitherTypeNone,
                    None::<&IWICPalette>,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| format!("Initialize converter: {e}"))?;
            let Some(need) = width.checked_mul(height).and_then(|p| p.checked_mul(4)) else {
                return Err("kích thước JPEG quá lớn".to_string());
            };
            self.bgr.clear();
            self.bgr.resize(need, 0);
            converter
                .CopyPixels(std::ptr::null(), (width * 4) as u32, &mut self.bgr[..need])
                .map_err(|e| format!("CopyPixels: {e}"))?;
            Ok((width, height))
        }
    }
}

// ---------------------------------------------------------------------------
// Overlay canvas: rounded alpha mask + BT.709 limited-range NV12
// ---------------------------------------------------------------------------

/// Rounded-rect coverage mask (`width*height` bytes): 255 inside, 0 outside the
/// rounded corners. Corner radius ≈ height/10. Hard edge (no antialiasing); the
/// SHM blitter averages the mask over 2×2 blocks itself.
fn build_alpha_mask(width: usize, height: usize) -> Vec<u8> {
    let mut mask = vec![0u8; width.saturating_mul(height)];
    if width == 0 || height == 0 {
        return mask;
    }
    let radius = ((height / 10).max(2)).min(width / 2).min(height / 2) as i64;
    let r2 = 2 * radius;
    let w2 = 2 * (width as i64);
    let h2 = 2 * (height as i64);
    for y in 0..height {
        // Pixel centres in doubled coordinates keep the corner math integral.
        let py = 2 * (y as i64) + 1;
        let cy = py.clamp(r2, h2 - r2);
        let dy = py - cy;
        let row = y * width;
        for x in 0..width {
            let px = 2 * (x as i64) + 1;
            let cx = px.clamp(r2, w2 - r2);
            let dx = px - cx;
            if dx * dx + dy * dy <= r2 * r2 {
                mask[row + x] = 255;
            }
        }
    }
    mask
}

/// BT.709 limited-range luma: RGB(0,0,0) → 16, RGB(255,255,255) → 235.
#[inline]
fn rgb_to_y(r: u8, g: u8, b: u8) -> u8 {
    (((47u32 * r as u32 + 157 * g as u32 + 16 * b as u32 + 128) >> 8) + 16) as u8
}

/// BT.709 limited-range chroma (U, V) from the *sum* of the R/G/B values of the
/// four pixels of a 2×2 block (the average is implicit). Neutral → (128, 128).
#[inline]
fn rgb_sum_to_uv(r_sum: u32, g_sum: u32, b_sum: u32) -> (u8, u8) {
    let r = r_sum as i32;
    let g = g_sum as i32;
    let b = b_sum as i32;
    let u = (((-26 * r - 87 * g + 113 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
    let v = (((112 * r - 102 * g - 10 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
    (u, v)
}

/// Sentinel for canvas columns/rows that lie outside the fitted camera rect.
const NO_SOURCE: u32 = u32::MAX;

/// Composes the webcam canvas (NV12 `Y` + interleaved `UV` + 8-bit alpha) for
/// one top-down packed BGRX camera frame (already mirrored if requested).
/// Buffers are allocated once and reused for every frame.
struct CanvasComposer {
    /// Canvas geometry from `lanstream_shm::webcam_overlay_layout`.
    width: u32,
    height: u32,
    margin: u32,
    /// `width*height` luma bytes, limited range (black = 16).
    y: Vec<u8>,
    /// `width*height/2` interleaved U,V bytes (neutral = 128).
    uv: Vec<u8>,
    /// `width*height` rounded-rect alpha mask (255 inside, 0 in corners).
    alpha: Vec<u8>,
    /// Per canvas column / row nearest-neighbour source indices (`NO_SOURCE`
    /// outside the aspect-fitted video rect). Rebuilt whenever a frame is
    /// composed, so camera resolution changes are handled automatically.
    xmap: Vec<u32>,
    ymap: Vec<u32>,
}

impl CanvasComposer {
    /// Builds a composer for the received stream size `video_w`×`video_h`.
    fn new(video_w: u32, video_h: u32) -> Self {
        let (width, height, margin) = lanstream_shm::webcam_overlay_layout(video_w, video_h);
        let pixels = (width as usize) * (height as usize);
        Self {
            width,
            height,
            margin,
            y: vec![16u8; pixels],
            uv: vec![128u8; pixels / 2],
            alpha: build_alpha_mask(width as usize, height as usize),
            xmap: vec![NO_SOURCE; width as usize],
            ymap: vec![NO_SOURCE; height as usize],
        }
    }

    fn is_valid(&self) -> bool {
        let w = self.width as usize;
        let h = self.height as usize;
        w >= 4
            && h >= 2
            && w % 4 == 0
            && h % 2 == 0
            && w <= lanstream_shm::WEBCAM_OVERLAY_MAX_WIDTH as usize
            && h <= lanstream_shm::WEBCAM_OVERLAY_MAX_HEIGHT as usize
            && self.y.len() == w * h
            && self.uv.len() == w * h / 2
            && self.alpha.len() == w * h
            && self.xmap.len() == w
            && self.ymap.len() == h
    }

    /// Fills `y`/`uv` from a packed top-down BGRX frame:
    /// opaque black background (Y=16, UV=128), camera frame aspect-fitted
    /// (letterbox/pillarbox bars black), nearest-neighbour scaling with
    /// precomputed index tables, U/V averaged over each 2×2 block. When
    /// `mirror` is true each row is flipped horizontally (self-view bubble).
    ///
    /// Returns `false` (previous canvas left untouched) when the frame buffer
    /// is too small or the canvas geometry is invalid.
    fn compose(&mut self, frame: &[u8], frame_w: usize, frame_h: usize, mirror: bool) -> bool {
        if !self.is_valid()
            || frame_w == 0
            || frame_h == 0
            || frame_w > MAX_FRAME_DIM
            || frame_h > MAX_FRAME_DIM
        {
            return false;
        }
        let Some(frame_bytes) = frame_w
            .checked_mul(frame_h)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return false;
        };
        if frame.len() < frame_bytes {
            return false;
        }
        let w = self.width as usize;
        let h = self.height as usize;

        // Aspect-fitted video rect inside the canvas (bars are black).
        let (rx, ry, rw, rh) = fit_rect(
            frame_w as i32,
            frame_h as i32,
            self.width as i32,
            self.height as i32,
        );
        let rx = rx.max(0) as usize;
        let ry = ry.max(0) as usize;
        let rw = rw.max(0) as usize;
        let rh = rh.max(0) as usize;

        // Nearest-neighbour source index per destination column/row. Only a
        // handful of divisions per frame instead of per pixel.
        self.xmap.fill(NO_SOURCE);
        for dx in 0..rw.min(w.saturating_sub(rx)) {
            let sx = ((dx * frame_w) / rw).min(frame_w - 1);
            // Mirroring is baked into the index table, so it costs nothing in
            // the per-pixel loop.
            let sx = if mirror { frame_w - 1 - sx } else { sx };
            self.xmap[rx + dx] = sx as u32;
        }
        self.ymap.fill(NO_SOURCE);
        for dy in 0..rh.min(h.saturating_sub(ry)) {
            let sy = ((dy * frame_h) / rh).min(frame_h - 1);
            self.ymap[ry + dy] = sy as u32;
        }

        let xmap = &self.xmap;
        let ymap = &self.ymap;
        let y_plane = &mut self.y;
        let uv_plane = &mut self.uv;
        let sample = |row: usize, col: usize| -> (u8, u8, u8) {
            let sy = ymap[row];
            let sx = xmap[col];
            if sy == NO_SOURCE || sx == NO_SOURCE {
                return (0, 0, 0);
            }
            let off = (sy as usize * frame_w + sx as usize) * 4;
            // Source is BGRX.
            (frame[off + 2], frame[off + 1], frame[off])
        };

        for by in 0..h / 2 {
            let r0 = 2 * by;
            let r1 = r0 + 1;
            let row0 = r0 * w;
            let row1 = r1 * w;
            let uv_row = by * w;
            for bx in 0..w / 2 {
                let c0 = 2 * bx;
                let c1 = c0 + 1;
                let (r00, g00, b00) = sample(r0, c0);
                let (r01, g01, b01) = sample(r0, c1);
                let (r10, g10, b10) = sample(r1, c0);
                let (r11, g11, b11) = sample(r1, c1);

                y_plane[row0 + c0] = rgb_to_y(r00, g00, b00);
                y_plane[row0 + c1] = rgb_to_y(r01, g01, b01);
                y_plane[row1 + c0] = rgb_to_y(r10, g10, b10);
                y_plane[row1 + c1] = rgb_to_y(r11, g11, b11);

                let r_sum = r00 as u32 + r01 as u32 + r10 as u32 + r11 as u32;
                let g_sum = g00 as u32 + g01 as u32 + g10 as u32 + g11 as u32;
                let b_sum = b00 as u32 + b01 as u32 + b10 as u32 + b11 as u32;
                let (u, v) = rgb_sum_to_uv(r_sum, g_sum, b_sum);
                uv_plane[uv_row + c0] = u;
                uv_plane[uv_row + c1] = v;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Media Foundation capture (video stream only)
// ---------------------------------------------------------------------------

/// RAII pairing of `MFStartup` / `CoInitializeEx` on one thread.
struct MfGuard {
    co_inited: bool,
    mf_started: bool,
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_started {
                let _ = MFShutdown();
            }
            if self.co_inited {
                CoUninitialize();
            }
        }
    }
}

unsafe fn enumerate_video_devices() -> Result<Vec<IMFActivate>, String> {
    let mut raw_attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut raw_attrs, 1).map_err(|e| format!("MFCreateAttributes: {e}"))?;
    let attrs = raw_attrs.ok_or_else(|| "MFCreateAttributes trả về null".to_string())?;
    attrs
        .SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
        .map_err(|e| format!("SetGUID nguồn video: {e}"))?;

    let mut array: *mut Option<IMFActivate> = null_mut();
    let mut count: u32 = 0;
    let hr = MFEnumDeviceSources(&attrs, &mut array, &mut count);
    let mut devices = Vec::new();
    if !array.is_null() {
        if hr.is_ok() && count > 0 {
            // Each element owns one AddRef'ed IMFActivate; move them into the
            // Vec and only free the CoTaskMem array itself.
            let slots = std::slice::from_raw_parts_mut(array, count as usize);
            for slot in slots.iter_mut() {
                if let Some(device) = slot.take() {
                    devices.push(device);
                }
            }
        }
        CoTaskMemFree(Some(array as *const c_void));
    }
    hr.map_err(|e| format!("MFEnumDeviceSources: {e}"))?;
    Ok(devices)
}

unsafe fn device_friendly_name(device: &IMFActivate) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len: u32 = 0;
    device
        .GetString(
            &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
            &mut buf,
            Some(&mut len),
        )
        .ok()?;
    let n = (len as usize).min(buf.len());
    let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
    let name = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

#[derive(Clone, Copy, Debug)]
struct FrameFormat {
    width: usize,
    height: usize,
    /// `MF_MT_DEFAULT_STRIDE`: positive = top-down, negative = bottom-up.
    stride: Option<i32>,
}

unsafe fn format_from_media_type(media_type: &IMFMediaType) -> Result<FrameFormat, String> {
    let major = media_type
        .GetMajorType()
        .map_err(|e| format!("không đọc được loại media: {e}"))?;
    if major != MFMediaType_Video {
        return Err("không phải luồng video".to_string());
    }
    let subtype = media_type
        .GetGUID(&MF_MT_SUBTYPE)
        .map_err(|e| format!("không đọc được subtype: {e}"))?;
    if subtype != MFVideoFormat_RGB32 {
        return Err(format!("định dạng khung hình không phải RGB32 ({subtype:?})"));
    }
    let size = media_type
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .map_err(|e| format!("không đọc được kích thước khung hình: {e}"))?;
    let width = (size >> 32) as usize;
    let height = (size & 0xFFFF_FFFF) as usize;
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return Err(format!("kích thước khung hình không hợp lệ ({width}x{height})"));
    }
    let stride = media_type
        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
        .ok()
        .map(|v| v as i32);
    Ok(FrameFormat {
        width,
        height,
        stride,
    })
}

unsafe fn make_rgb32_type(size: Option<(u32, u32)>) -> Result<IMFMediaType, String> {
    let media_type = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
    media_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("SetGUID major: {e}"))?;
    media_type
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
        .map_err(|e| format!("SetGUID RGB32: {e}"))?;
    if let Some((w, h)) = size {
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)
            .map_err(|e| format!("SetUINT64 frame size: {e}"))?;
    }
    Ok(media_type)
}

struct CameraSession {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    format: FrameFormat,
}

enum ReadOutcome {
    Frame { width: u32, height: u32 },
    NoFrame,
    Disconnected(String),
}

impl CameraSession {
    fn stream_index() -> u32 {
        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
    }

    /// Opens the camera for VIDEO ONLY: only the first video stream is selected
    /// and RGB32 output is requested; audio streams are disabled and never read.
    unsafe fn open(activate: &IMFActivate) -> Result<Self, String> {
        let source: IMFMediaSource = activate
            .ActivateObject()
            .map_err(|e| format!("ActivateObject: {e}"))?;
        let result = (|| -> Result<Self, String> {
            let mut raw_attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut raw_attrs, 1)
                .map_err(|e| format!("MFCreateAttributes: {e}"))?;
            let attrs = raw_attrs.ok_or_else(|| "MFCreateAttributes trả về null".to_string())?;
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(|e| format!("bật video processing: {e}"))?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs)
                .map_err(|e| format!("tạo Source Reader: {e}"))?;

            // Video only: deselect every stream, then select the first video
            // stream. No audio stream is ever selected or read.
            let stream = Self::stream_index();
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, BOOL(0));
            reader
                .SetStreamSelection(stream, BOOL(1))
                .map_err(|e| format!("chọn luồng video: {e}"))?;

            // Prefer a modest 16:9 / 4:3 RGB32 output size; fall back to the
            // camera's native RGB32 output if specific sizes are rejected.
            let mut configured = false;
            let mut last_err: Option<windows::core::Error> = None;
            for (w, h) in [(640u32, 360u32), (640, 480)] {
                let media_type = make_rgb32_type(Some((w, h)))?;
                match reader.SetCurrentMediaType(stream, None, &media_type) {
                    Ok(()) => {
                        configured = true;
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if !configured {
                let media_type = make_rgb32_type(None)?;
                reader
                    .SetCurrentMediaType(stream, None, &media_type)
                    .map_err(|e| match last_err {
                        Some(prev) => format!("đặt định dạng RGB32: {e} (640x360/640x480: {prev})"),
                        None => format!("đặt định dạng RGB32: {e}"),
                    })?;
            }

            let current = reader
                .GetCurrentMediaType(stream)
                .map_err(|e| format!("đọc định dạng hiện tại: {e}"))?;
            let format = format_from_media_type(&current)?;
            Ok(Self {
                reader,
                source: source.clone(),
                format,
            })
        })();
        if result.is_err() {
            let _ = source.Shutdown();
        }
        result
    }

    fn refresh_format(&mut self) -> Result<(), String> {
        let current = unsafe { self.reader.GetCurrentMediaType(Self::stream_index()) }
            .map_err(|e| format!("đọc định dạng mới: {e}"))?;
        self.format = unsafe { format_from_media_type(&current) }?;
        Ok(())
    }

    fn close(self) {
        unsafe {
            let _ = self.source.Shutdown();
        }
        drop(self.reader);
        drop(self.source);
    }

    /// Reads one sample (blocking until the next frame is available or the
    /// device fails) and converts it into `out` as top-down packed BGRX.
    fn read_sample(&mut self, out: &mut Vec<u8>, mirror: bool) -> ReadOutcome {
        let stream = Self::stream_index();
        let mut actual_stream: u32 = 0;
        let mut flags: u32 = 0;
        let mut timestamp: i64 = 0;
        let mut sample: Option<IMFSample> = None;
        let hr = unsafe {
            self.reader.ReadSample(
                stream,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        };
        if let Err(e) = hr {
            return ReadOutcome::Disconnected(format!("ReadSample: {e}"));
        }
        if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            return ReadOutcome::Disconnected("thiết bị báo lỗi".to_string());
        }
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return ReadOutcome::Disconnected("hết luồng dữ liệu".to_string());
        }
        let changed = (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
            | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0) as u32;
        if flags & changed != 0 {
            if let Err(e) = self.refresh_format() {
                return ReadOutcome::Disconnected(e);
            }
        }
        let Some(sample) = sample else {
            // Stream tick / gap: no new frame this call.
            return ReadOutcome::NoFrame;
        };
        match self.sample_into_bgrx(&sample, out, mirror) {
            Ok(()) => ReadOutcome::Frame {
                width: self.format.width as u32,
                height: self.format.height as u32,
            },
            Err(e) => ReadOutcome::Disconnected(e),
        }
    }

    fn sample_into_bgrx(
        &self,
        sample: &IMFSample,
        out: &mut Vec<u8>,
        mirror: bool,
    ) -> Result<(), String> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
        let width = self.format.width;
        let height = self.format.height;
        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| "kích thước khung hình quá lớn".to_string())?;
        unsafe {
            // Preferred path: IMF2DBuffer::Lock2D gives the real pitch (which
            // may include padding and may be negative for bottom-up buffers).
            if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
                let mut base: *mut u8 = null_mut();
                let mut pitch: i32 = 0;
                if buffer_2d.Lock2D(&mut base, &mut pitch).is_ok() {
                    let ok = !base.is_null()
                        && copy_lock2d_bgrx(base, pitch, width, height, mirror, out);
                    let _ = buffer_2d.Unlock2D();
                    if ok {
                        return Ok(());
                    }
                }
            }

            // Fallback: IMFMediaBuffer::Lock (contiguous, minimum stride).
            let stride = match self.format.stride {
                Some(0) => return Err("stride khung hình bằng 0".to_string()),
                Some(s) => s,
                None => row_bytes as i32,
            };
            let mut base: *mut u8 = null_mut();
            let mut cur_len: u32 = 0;
            buffer
                .Lock(&mut base, None, Some(&mut cur_len))
                .map_err(|e| format!("Lock: {e}"))?;
            let ok = !base.is_null()
                && copy_locked_bgrx(base, cur_len as usize, stride, width, height, mirror, out);
            let _ = buffer.Unlock();
            if ok {
                Ok(())
            } else {
                Err("bộ đệm khung hình không hợp lệ".to_string())
            }
        }
    }
}

/// Copies from an `IMF2DBuffer::Lock2D` pointer: `base` points at the top row
/// of the image and `pitch` is signed (negative = bottom-up; rows move toward
/// lower addresses).
unsafe fn copy_lock2d_bgrx(
    base: *const u8,
    pitch: i32,
    width: usize,
    height: usize,
    mirror: bool,
    out: &mut Vec<u8>,
) -> bool {
    if base.is_null()
        || width == 0
        || height == 0
        || width > MAX_FRAME_DIM
        || height > MAX_FRAME_DIM
        || pitch == 0
        || pitch == i32::MIN
    {
        return false;
    }
    let Some(row_bytes) = width.checked_mul(4) else {
        return false;
    };
    let abs_pitch = pitch.unsigned_abs() as usize;
    if abs_pitch < row_bytes {
        return false;
    }
    let Some(need) = (height - 1)
        .checked_mul(abs_pitch)
        .and_then(|v| v.checked_add(row_bytes))
    else {
        return false;
    };
    // Normalize to the lowest-address byte of the image data so `pack_bgrx`
    // can work on a slice whose memory row 0 is the bottom row for pitch < 0.
    let low = if pitch < 0 {
        base.sub((height - 1) * abs_pitch)
    } else {
        base
    };
    let src = std::slice::from_raw_parts(low, need);
    pack_bgrx(src, width, height, pitch, mirror, out)
}

/// Copies from an `IMFMediaBuffer::Lock` pointer: `base` is the lowest-address
/// byte of the buffer, `stride` is the signed default stride.
unsafe fn copy_locked_bgrx(
    base: *const u8,
    cur_len: usize,
    stride: i32,
    width: usize,
    height: usize,
    mirror: bool,
    out: &mut Vec<u8>,
) -> bool {
    if base.is_null()
        || width == 0
        || height == 0
        || width > MAX_FRAME_DIM
        || height > MAX_FRAME_DIM
        || stride == 0
        || stride == i32::MIN
    {
        return false;
    }
    let Some(row_bytes) = width.checked_mul(4) else {
        return false;
    };
    let abs_stride = stride.unsigned_abs() as usize;
    if abs_stride < row_bytes {
        return false;
    }
    let Some(need) = (height - 1)
        .checked_mul(abs_stride)
        .and_then(|v| v.checked_add(row_bytes))
    else {
        return false;
    };
    if cur_len < need {
        return false;
    }
    let src = std::slice::from_raw_parts(base, need);
    pack_bgrx(src, width, height, stride, mirror, out)
}

// ---------------------------------------------------------------------------
// Sender: capture thread, accept thread, per-client threads
// ---------------------------------------------------------------------------

struct CaptureState {
    shared: Arc<ServerShared>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
    requested_name: Option<String>,
    preferred_name: Option<String>,
    ever_connected: bool,
    error_logged: bool,
    fallback_note_logged: bool,
    encode_error_logged: bool,
    next_retry: Instant,
}

impl CaptureState {
    fn log(&self, msg: String) {
        log_status(&self.on_log, msg);
    }

    fn log_error_once(&mut self, msg: String) {
        if !self.error_logged {
            self.error_logged = true;
            self.log(msg);
        }
    }

    /// Publishes the selected camera name to the cached getter and to all
    /// connected clients (metadata message).
    fn publish_name(&self, name: &str) {
        *lock_or_recover(&self.shared.camera_name) = Some(name.to_string());
        {
            let mut latest = lock_or_recover(&self.shared.latest);
            if latest.name.as_deref() != Some(name) {
                latest.name = Some(name.to_string());
                latest.name_seq = latest.name_seq.saturating_add(1);
            }
        }
        self.shared.frame_condvar.notify_all();
    }

    /// Enumerates eligible cameras and tries to open the requested one (or the
    /// last used / first available). Logs at most one error per failure episode.
    fn try_open_camera(&mut self) -> Option<CameraSession> {
        let all = match unsafe { enumerate_video_devices() } {
            Ok(devices) => devices,
            Err(e) => {
                self.log_error_once(format!("Webcam: không liệt kê được thiết bị: {e}"));
                return None;
            }
        };
        let names: Vec<String> = all
            .iter()
            .map(|device| {
                unsafe { device_friendly_name(device) }.unwrap_or_else(|| "Webcam".to_string())
            })
            .collect();
        let selection = select_camera(
            &names,
            self.requested_name.as_deref(),
            self.preferred_name.as_deref(),
        );
        let Some(selection) = selection else {
            self.log_error_once("Không tìm thấy webcam".to_string());
            return None;
        };
        if let Some(missing) = &selection.fallback_from {
            if !self.fallback_note_logged {
                self.fallback_note_logged = true;
                self.log(format!(
                    "Không thấy webcam {missing}, dùng {}",
                    selection.name
                ));
            }
        } else {
            self.fallback_note_logged = false;
        }
        match unsafe { CameraSession::open(&all[selection.index]) } {
            Ok(session) => {
                self.preferred_name = Some(selection.name.clone());
                self.publish_name(&selection.name);
                let reconnected = self.ever_connected;
                self.ever_connected = true;
                self.error_logged = false;
                self.fallback_note_logged = false;
                self.encode_error_logged = false;
                let msg = if reconnected {
                    format!("Đã kết nối lại webcam {}", selection.name)
                } else {
                    format!("Đã bật webcam: {}", selection.name)
                };
                self.log(msg);
                Some(session)
            }
            Err(e) => {
                self.log_error_once(format!("Không mở được webcam {}: {e}", selection.name));
                None
            }
        }
    }
}

fn server_camera_thread(
    shared: Arc<ServerShared>,
    device_name: Option<String>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let mut guard = MfGuard {
        co_inited: false,
        mf_started: false,
    };
    unsafe {
        guard.co_inited = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        if MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            log_status(
                &on_log,
                "Webcam: không khởi tạo được Media Foundation".to_string(),
            );
            return;
        }
        guard.mf_started = true;
    }
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_capture_loop(shared, device_name, on_log);
    }));
    drop(guard);
    let _ = result;
}

fn run_capture_loop(
    shared: Arc<ServerShared>,
    device_name: Option<String>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let mut encoder = match JpegEncoder::new() {
        Ok(encoder) => encoder,
        Err(e) => {
            log_status(&on_log, format!("Webcam: không khởi tạo được WIC: {e}"));
            return;
        }
    };
    let mut state = CaptureState {
        shared: Arc::clone(&shared),
        on_log: Arc::clone(&on_log),
        requested_name: device_name,
        preferred_name: None,
        ever_connected: false,
        error_logged: false,
        fallback_note_logged: false,
        encode_error_logged: false,
        next_retry: Instant::now(),
    };
    let mut camera: Option<CameraSession> = None;
    let mut scratch: Vec<u8> = Vec::new(); // top-down packed BGRX camera frame

    while !shared.stop.load(Ordering::Acquire) {
        if camera.is_none() {
            if Instant::now() >= state.next_retry {
                state.next_retry = Instant::now() + RETRY_INTERVAL;
                if let Some(session) = state.try_open_camera() {
                    camera = Some(session);
                    continue; // block on the first sample right away
                }
            }
            // Sleep until the next retry, waking up often so stop() is prompt.
            let wait = state.next_retry.saturating_duration_since(Instant::now());
            let slice = wait.min(Duration::from_millis(50));
            if !slice.is_zero() {
                thread::sleep(slice);
            }
            continue;
        }

        let Some(cam) = camera.as_mut() else {
            continue;
        };
        match cam.read_sample(&mut scratch, false) {
            ReadOutcome::Frame { width, height } => {
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                match encoder.encode(&scratch, width as usize, height as usize) {
                    Ok(jpeg) => {
                        state.encode_error_logged = false;
                        if jpeg.len().saturating_add(1) <= MAX_MESSAGE_PAYLOAD {
                            {
                                let mut latest = lock_or_recover(&shared.latest);
                                latest.seq = latest.seq.saturating_add(1);
                                latest.jpeg = Some(Arc::new(jpeg));
                            }
                            shared.frame_condvar.notify_all();
                        } else if !state.encode_error_logged {
                            state.encode_error_logged = true;
                            state.log(format!(
                                "Webcam: khung hình JPEG quá lớn ({} byte), bỏ qua",
                                jpeg.len()
                            ));
                        }
                    }
                    Err(e) => {
                        if !state.encode_error_logged {
                            state.encode_error_logged = true;
                            state.log(format!("Webcam: không mã hoá được JPEG: {e}"));
                        }
                    }
                }
            }
            ReadOutcome::NoFrame => {
                // Stream tick / gap: call ReadSample again, which blocks until
                // the next sample arrives.
            }
            ReadOutcome::Disconnected(_reason) => {
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                if let Some(session) = camera.take() {
                    session.close();
                }
                // No frames are published while disconnected: the receiver's
                // overlay ages out via the SHM heartbeat timeout.
                state.next_retry = Instant::now() + RETRY_INTERVAL;
                state.log_error_once("Webcam mất kết nối, đang thử lại...".to_string());
            }
        }
    }

    // Close the camera; COM/MF are released by the MfGuard in the caller.
    if let Some(session) = camera.take() {
        session.close();
    }
}

/// Accept loop on the server's nonblocking listener. Polls the stop flag every
/// ~25 ms; each accepted client gets its own detached thread.
fn accept_clients(listener: TcpListener, shared: Arc<ServerShared>) {
    let _ = listener.set_nonblocking(true);
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let client_shared = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("lanstream-webcam-client".to_string())
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                            webcam_client_thread(stream, client_shared);
                        }));
                    });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Sends metadata (on connect / name change) and the newest JPEG frame to one
/// client. Slow clients skip to the newest frame; a 1 s write timeout drops
/// clients that cannot keep up.
fn webcam_client_thread(mut stream: TcpStream, shared: Arc<ServerShared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut last_seq: u64 = 0;
    let mut last_name_seq: u64 = 0;
    loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let (seq, jpeg, name, name_seq) = {
            let mut latest = lock_or_recover(&shared.latest);
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if latest.seq != last_seq || latest.name_seq != last_name_seq {
                    break;
                }
                latest = shared
                    .frame_condvar
                    .wait_timeout(latest, Duration::from_millis(500))
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
            (
                latest.seq,
                latest.jpeg.clone(),
                latest.name.clone(),
                latest.name_seq,
            )
        };
        // Metadata first (connect / name change), then the newest frame.
        if name_seq != last_name_seq {
            if let Some(name) = &name {
                if !send_name_message(&mut stream, name) {
                    break;
                }
            }
            last_name_seq = name_seq;
        }
        if seq != last_seq {
            if let Some(jpeg) = &jpeg {
                if !send_jpeg_message(&mut stream, jpeg) {
                    break;
                }
            }
            last_seq = seq;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

// ---------------------------------------------------------------------------
// Receiver: remote feed thread
// ---------------------------------------------------------------------------

fn remote_feed_thread(
    shared: Arc<FeedShared>,
    host_ip: String,
    port: u16,
    video_w: u32,
    video_h: u32,
    mirror: bool,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    // WIC needs COM on this thread; Media Foundation is not used on the
    // receiver side (no local camera is ever opened here).
    let mut guard = MfGuard {
        co_inited: false,
        mf_started: false,
    };
    unsafe {
        guard.co_inited = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
    }
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_remote_feed(shared, host_ip, port, video_w, video_h, mirror, on_log);
    }));
    drop(guard);
    let _ = result;
}

/// Resolves `host` + `port` to a socket address: IP literals directly,
/// hostnames through the system resolver.
fn resolve_host_port(host: &str, port: u16) -> Option<SocketAddr> {
    let host = host.trim();
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    (host, port).to_socket_addrs().ok()?.next()
}

/// Sleeps up to `total`, waking every ≤50 ms to observe the stop flag.
fn sleep_interruptible(shared: &FeedShared, total: Duration) {
    let deadline = Instant::now() + total;
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

fn run_remote_feed(
    shared: Arc<FeedShared>,
    host_ip: String,
    port: u16,
    video_w: u32,
    video_h: u32,
    mirror: bool,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let writer = match lanstream_shm::WebcamOverlayWriter::open_default() {
        Ok(writer) => writer,
        Err(e) => {
            log_status(
                &on_log,
                format!("Webcam: không mở được bộ đệm chia sẻ: {e}"),
            );
            return;
        }
    };
    let mut composer = CanvasComposer::new(video_w, video_h);
    if !composer.is_valid() {
        log_status(
            &on_log,
            "Webcam: kích thước video không hợp lệ cho lớp phủ".to_string(),
        );
        return;
    }
    let mut decoder = match JpegDecoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            log_status(&on_log, format!("Webcam: không khởi tạo được WIC: {e}"));
            return;
        }
    };

    let mut ever_frame = false;
    let mut wait_logged = false; // "Đang chờ webcam..." for the current failure episode
    let mut decode_error_logged = false;
    let mut write_error_logged = false;

    while !shared.stop.load(Ordering::Acquire) {
        // Resolve on every attempt so a changed DHCP address / DNS name works.
        let Some(addr) = resolve_host_port(&host_ip, port) else {
            if !wait_logged {
                wait_logged = true;
                log_status(
                    &on_log,
                    format!("Đang chờ webcam từ Máy 1 (cổng {port})..."),
                );
            }
            sleep_interruptible(&shared, RECONNECT_DELAY);
            continue;
        };
        let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => stream,
            Err(_) => {
                if !wait_logged {
                    wait_logged = true;
                    log_status(
                        &on_log,
                        format!("Đang chờ webcam từ Máy 1 (cổng {port})..."),
                    );
                }
                sleep_interruptible(&shared, RECONNECT_DELAY);
                continue;
            }
        };
        wait_logged = false;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));

        let mut reader = MessageReader::new();
        let mut got_name_this_conn = false;
        let mut got_frame_this_conn = false;

        loop {
            if shared.stop.load(Ordering::Acquire) {
                break;
            }
            match reader.read_from(&mut stream, &shared.stop) {
                ReadMsg::WouldBlock => continue, // timeout: check stop and keep reading
                ReadMsg::Closed => break,        // EOF / error / bad framing / stop
                ReadMsg::Message => {
                    match reader.payload.first().copied() {
                        Some(MSG_TYPE_NAME) => {
                            let name =
                                String::from_utf8_lossy(&reader.payload[1..]).trim().to_string();
                            if !name.is_empty() {
                                *lock_or_recover(&shared.camera_name) = Some(name.clone());
                                if !got_name_this_conn {
                                    got_name_this_conn = true;
                                    log_status(
                                        &on_log,
                                        format!("Đã nhận webcam từ Máy 1: {name}"),
                                    );
                                }
                            }
                        }
                        Some(MSG_TYPE_JPEG) => {
                            let jpeg = &reader.payload[1..];
                            match decoder.decode(jpeg) {
                                Ok((fw, fh)) => {
                                    decode_error_logged = false;
                                    if composer.compose(&decoder.bgr, fw, fh, mirror) {
                                        let ok = unsafe {
                                            writer.write_nv12_overlay(
                                                composer.width,
                                                composer.height,
                                                composer.margin,
                                                composer.y.as_ptr(),
                                                composer.uv.as_ptr(),
                                                composer.alpha.as_ptr(),
                                            )
                                        };
                                        if ok {
                                            write_error_logged = false;
                                            shared
                                                .last_frame_ms
                                                .store(shared.now_ms(), Ordering::Release);
                                            if !got_frame_this_conn {
                                                got_frame_this_conn = true;
                                                if !ever_frame {
                                                    ever_frame = true;
                                                    let name = lock_or_recover(&shared.camera_name)
                                                        .clone();
                                                    match name {
                                                        Some(n) if !n.is_empty() => log_status(
                                                            &on_log,
                                                            format!("Đã bật webcam: {n}"),
                                                        ),
                                                        _ => log_status(
                                                            &on_log,
                                                            "Đã nhận hình webcam từ Máy 1"
                                                                .to_string(),
                                                        ),
                                                    }
                                                }
                                            }
                                        } else if !write_error_logged {
                                            write_error_logged = true;
                                            log_status(
                                                &on_log,
                                                "Webcam: không ghi được khung hình vào bộ đệm chia sẻ"
                                                    .to_string(),
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    if !decode_error_logged {
                                        decode_error_logged = true;
                                        log_status(
                                            &on_log,
                                            format!("Webcam: không giải mã được JPEG từ Máy 1: {e}"),
                                        );
                                    }
                                }
                            }
                        }
                        _ => {
                            // Unknown / empty payload type: ignore the message.
                        }
                    }
                }
            }
        }

        // Connection ended (EOF, error, invalid framing or stop request).
        shared.last_frame_ms.store(0, Ordering::Release);
        writer.mark_stopped();
        drop(stream);
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        log_status(
            &on_log,
            "Mất webcam từ Máy 1, đang thử lại...".to_string(),
        );
        sleep_interruptible(&shared, RECONNECT_DELAY);
    }

    shared.last_frame_ms.store(0, Ordering::Release);
    writer.mark_stopped();
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn px(r: u8, g: u8, b: u8) -> [u8; 4] {
        [b, g, r, 0xAA]
    }

    fn assert_send<T: Send>() {}

    /// Solid BGRX frame of `width`×`height` pixels in the given RGB colour.
    fn solid_frame(width: usize, height: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut frame = Vec::with_capacity(width * height * 4);
        for _ in 0..(width * height) {
            frame.extend_from_slice(&[b, g, r, 0]);
        }
        frame
    }

    fn camera_list() -> Vec<String> {
        vec![
            "OBSBOT Meet SE StreamCamera".to_string(),
            "Logitech HD Webcam C920".to_string(),
            "LANStream Capture Card".to_string(),
            "LANStream Capture P2".to_string(),
        ]
    }

    fn free_tcp_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        listener.local_addr().expect("local_addr").port()
    }

    /// COM apartment for test threads that use WIC.
    struct TestCom {
        initialized: bool,
    }

    impl TestCom {
        fn new() -> Self {
            let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
            Self { initialized }
        }
    }

    impl Drop for TestCom {
        fn drop(&mut self) {
            if self.initialized {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    #[test]
    fn server_and_feed_handles_are_send() {
        assert_send::<WebcamStreamServer>();
        assert_send::<WebcamFeed>();
    }

    #[test]
    fn eligible_camera_filter_excludes_lanstream_virtual_capture_cards() {
        assert!(!is_eligible_camera_name("LANStream Capture Card"));
        assert!(!is_eligible_camera_name("LANStream Capture P2"));
        assert!(!is_eligible_camera_name("LANStream Capture P3"));
        assert!(!is_eligible_camera_name("  lanstream capture card  "));
        assert!(!is_eligible_camera_name("LANSTREAM CAPTURE"));
        assert!(is_eligible_camera_name("Logitech HD Webcam C920"));
        assert!(is_eligible_camera_name("USB2.0 HD UVC WebCam"));
        assert!(is_eligible_camera_name("Integrated Camera"));
        assert!(is_eligible_camera_name(""));
        assert!(is_eligible_camera_name("LANStream"));
    }

    #[test]
    fn webcam_tcp_port_constant_is_stable() {
        assert_eq!(WEBCAM_TCP_PORT, 48197);
    }

    // ----- camera selection -------------------------------------------------

    #[test]
    fn camera_selection_picks_requested_case_insensitive() {
        let cameras = camera_list();
        let sel = select_camera(&cameras, Some("logitech hd webcam c920"), None).unwrap();
        assert_eq!(sel.index, 1);
        assert_eq!(sel.name, "Logitech HD Webcam C920");
        assert_eq!(sel.fallback_from, None);

        let sel = select_camera(&cameras, Some("OBSBOT Meet SE StreamCamera"), None).unwrap();
        assert_eq!(sel.index, 0);
        assert_eq!(sel.fallback_from, None);
    }

    #[test]
    fn camera_selection_missing_requested_falls_back_to_first_eligible() {
        let cameras = camera_list();
        let sel = select_camera(&cameras, Some("Razer Kiyo"), None).unwrap();
        assert_eq!(sel.index, 0);
        assert_eq!(sel.name, "OBSBOT Meet SE StreamCamera");
        assert_eq!(sel.fallback_from.as_deref(), Some("Razer Kiyo"));
    }

    #[test]
    fn camera_selection_none_or_blank_requested_takes_first_eligible() {
        let cameras = camera_list();
        for requested in [None, Some(""), Some("   ")] {
            let sel = select_camera(&cameras, requested, None).unwrap();
            assert_eq!(sel.index, 0);
            assert_eq!(sel.name, "OBSBOT Meet SE StreamCamera");
            assert_eq!(sel.fallback_from, None);
        }
    }

    #[test]
    fn camera_selection_filters_lanstream_virtual_capture_cards() {
        let cameras = vec![
            "LANStream Capture P2".to_string(),
            "LANStream Capture Card".to_string(),
            "Logitech HD Webcam C920".to_string(),
            "LANStream Capture P3".to_string(),
        ];
        let sel = select_camera(&cameras, None, None).unwrap();
        assert_eq!(sel.index, 2);
        assert_eq!(sel.name, "Logitech HD Webcam C920");

        let sel = select_camera(&cameras, Some("LANStream Capture P2"), None).unwrap();
        assert_eq!(sel.index, 2);
        assert_eq!(sel.fallback_from.as_deref(), Some("LANStream Capture P2"));

        let only_virtual = vec![
            "LANStream Capture Card".to_string(),
            "LANStream Capture P3".to_string(),
        ];
        assert_eq!(select_camera(&only_virtual, None, None), None);
        assert_eq!(
            select_camera(&only_virtual, Some("LANStream Capture Card"), None),
            None
        );
        assert_eq!(select_camera(&[], None, None), None);
        assert_eq!(select_camera(&["   ".to_string()], None, None), None);
    }

    #[test]
    fn camera_selection_prefers_last_used_camera_on_reconnect() {
        let cameras = camera_list();
        let sel = select_camera(&cameras, None, Some("Logitech HD Webcam C920")).unwrap();
        assert_eq!(sel.index, 1);
        assert_eq!(sel.name, "Logitech HD Webcam C920");
        assert_eq!(sel.fallback_from, None);

        let sel = select_camera(
            &cameras,
            Some("OBSBOT Meet SE StreamCamera"),
            Some("Logitech HD Webcam C920"),
        )
        .unwrap();
        assert_eq!(sel.index, 0);
        assert_eq!(sel.fallback_from, None);

        let sel = select_camera(&cameras, Some("Razer Kiyo"), Some("Gone Cam")).unwrap();
        assert_eq!(sel.index, 0);
        assert_eq!(sel.fallback_from.as_deref(), Some("Razer Kiyo"));
    }

    // ----- wire protocol framing -------------------------------------------

    #[test]
    fn protocol_length_prefix_roundtrip_and_limits() {
        // Valid lengths encode to big-endian and decode back.
        for len in [1usize, 5, 1024, MAX_MESSAGE_PAYLOAD] {
            let header = encode_length(len).expect("valid length");
            assert_eq!(u32::from_be_bytes(header) as usize, len);
            assert_eq!(decode_length(header), Some(len));
        }
        // 0 and oversize are rejected both ways.
        assert_eq!(encode_length(0), None);
        assert_eq!(encode_length(MAX_MESSAGE_PAYLOAD + 1), None);
        assert_eq!(decode_length(0u32.to_be_bytes()), None);
        assert_eq!(
            decode_length(((MAX_MESSAGE_PAYLOAD + 1) as u32).to_be_bytes()),
            None
        );
        assert_eq!(decode_length(u32::MAX.to_be_bytes()), None);

        // Generic message framing.
        assert_eq!(encode_message(&[]), None);
        assert_eq!(encode_message(&vec![0u8; MAX_MESSAGE_PAYLOAD + 1]), None);
        let msg = encode_message(&[MSG_TYPE_NAME, b'A', b'B']).unwrap();
        assert_eq!(&msg[..4], &3u32.to_be_bytes());
        assert_eq!(decode_length([msg[0], msg[1], msg[2], msg[3]]), Some(3));
        assert_eq!(&msg[4..], &[MSG_TYPE_NAME, b'A', b'B']);

        // Name metadata message.
        let msg = build_name_message("OBSBOT Meet SE").unwrap();
        let payload_len = decode_length([msg[0], msg[1], msg[2], msg[3]]).unwrap();
        assert_eq!(payload_len, 1 + "OBSBOT Meet SE".len());
        assert_eq!(msg[4], MSG_TYPE_NAME);
        assert_eq!(&msg[5..], b"OBSBOT Meet SE");

        // JPEG frame message: [len][1][jpeg].
        let jpeg = [0xAAu8; 16];
        let msg = build_jpeg_message(&jpeg).unwrap();
        assert_eq!(decode_length([msg[0], msg[1], msg[2], msg[3]]), Some(17));
        assert_eq!(msg[4], MSG_TYPE_JPEG);
        assert_eq!(&msg[5..], &jpeg);
        // Empty JPEG and oversize JPEG (payload = 1 + jpeg) are rejected.
        assert_eq!(build_jpeg_message(&[]), None);
        assert_eq!(build_jpeg_message(&vec![0u8; MAX_MESSAGE_PAYLOAD]), None);
        assert_eq!(
            build_jpeg_message(&vec![1u8; MAX_MESSAGE_PAYLOAD - 1])
                .map(|m| m.len()),
            Some(4 + MAX_MESSAGE_PAYLOAD)
        );
    }

    #[test]
    fn message_reader_parses_back_to_back_stream_messages() {
        // Drive `MessageReader` over a connected loopback socket pair.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let stop = AtomicBool::new(false);
        let mut reader = MessageReader::new();

        // Two messages written together in one segment.
        let mut wire = build_name_message("Cam A").unwrap();
        wire.extend_from_slice(&build_jpeg_message(&[1u8, 2, 3, 4, 5]).unwrap());
        client.write_all(&wire).unwrap();
        // First read: metadata.
        match reader.read_from(&mut server, &stop) {
            ReadMsg::Message => {}
            _ => panic!("expected first message"),
        }
        assert_eq!(reader.payload[0], MSG_TYPE_NAME);
        assert_eq!(&reader.payload[1..], b"Cam A");
        // Second read: JPEG (may already be buffered in the kernel).
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match reader.read_from(&mut server, &stop) {
                ReadMsg::Message => break,
                ReadMsg::WouldBlock if Instant::now() < deadline => continue,
                other => panic!("unexpected read outcome: {}", matches!(other, ReadMsg::Closed)),
            }
        }
        assert_eq!(reader.payload[0], MSG_TYPE_JPEG);
        assert_eq!(&reader.payload[1..], &[1u8, 2, 3, 4, 5]);

        // Oversize length prefix closes the stream.
        client.write_all(&((MAX_MESSAGE_PAYLOAD + 1) as u32).to_be_bytes()).unwrap();
        match reader.read_from(&mut server, &stop) {
            ReadMsg::Closed => {}
            _ => panic!("oversize length must be rejected"),
        }
        // Zero length prefix closes the stream.
        let mut reader2 = MessageReader::new();
        client.write_all(&0u32.to_be_bytes()).unwrap();
        match reader2.read_from(&mut server, &stop) {
            ReadMsg::Closed => {}
            _ => panic!("zero length must be rejected"),
        }
    }

    // ----- geometry + canvas ------------------------------------------------

    #[test]
    fn canvas_geometry_matches_shm_layout_for_stream_resolutions() {
        let cases = [
            (1600u32, 900u32, 512u32, 288u32, 24u32),
            (1920, 1080, 616, 346, 28),
            (2560, 1440, 640, 360, 30),
            (3840, 2160, 640, 360, 30),
        ];
        for (vw, vh, cw, ch, margin) in cases {
            assert_eq!(lanstream_shm::webcam_overlay_layout(vw, vh), (cw, ch, margin));
            let composer = CanvasComposer::new(vw, vh);
            assert_eq!(
                (composer.width, composer.height, composer.margin),
                (cw, ch, margin),
                "canvas for {vw}x{vh}"
            );
            assert!(composer.is_valid());
            assert_eq!(composer.y.len(), (cw * ch) as usize);
            assert_eq!(composer.uv.len(), (cw * ch / 2) as usize);
            assert_eq!(composer.alpha.len(), (cw * ch) as usize);
            assert_eq!(composer.width % 4, 0);
            assert_eq!(composer.height % 2, 0);
            assert!(composer.width >= 4 && composer.height >= 2);
            assert!(composer.width <= 640 && composer.height <= 360);
        }
    }

    #[test]
    fn fit_rect_letterboxes_4_3_frame_in_16_9_bubble() {
        assert_eq!(fit_rect(640, 480, 304, 172), (37, 0, 229, 172));
        assert_eq!(fit_rect(640, 360, 304, 172), (0, 0, 304, 171));
        assert_eq!(fit_rect(1920, 1080, 304, 172), (0, 0, 304, 171));
        assert_eq!(fit_rect(800, 600, 640, 360), (80, 0, 480, 360));
        assert_eq!(fit_rect(480, 640, 304, 172), (87, 0, 129, 172));
    }

    #[test]
    fn fit_rect_exact_aspect_and_degenerate_inputs() {
        assert_eq!(fit_rect(1600, 900, 640, 360), (0, 0, 640, 360));
        assert_eq!(fit_rect(1280, 720, 304, 172), (0, 0, 304, 171));
        assert_eq!(fit_rect(0, 720, 304, 172), (0, 0, 0, 0));
        assert_eq!(fit_rect(1280, 0, 304, 172), (0, 0, 0, 0));
        assert_eq!(fit_rect(1280, 720, 0, 172), (0, 0, 0, 0));
        assert_eq!(fit_rect(1280, 720, 304, -1), (0, 0, 0, 0));
        for (fw, fh, dw, dh) in [
            (640, 480, 304, 172),
            (1080, 1920, 304, 172),
            (3840, 1600, 616, 346),
            (1, 1000, 304, 172),
        ] {
            let (x, y, w, h) = fit_rect(fw, fh, dw, dh);
            assert!(x >= 0 && y >= 0 && w > 0 && h > 0);
            assert!(x + w <= dw && y + h <= dh);
        }
    }

    #[test]
    fn alpha_mask_is_rounded_at_corners_and_solid_inside() {
        for (vw, vh) in [(1920u32, 1080u32), (3840, 2160)] {
            let composer = CanvasComposer::new(vw, vh);
            let w = composer.width as usize;
            let h = composer.height as usize;
            let alpha = &composer.alpha;
            let at = |x: usize, y: usize| alpha[y * w + x];
            assert_eq!(at(0, 0), 0);
            assert_eq!(at(w - 1, 0), 0);
            assert_eq!(at(0, h - 1), 0);
            assert_eq!(at(w - 1, h - 1), 0);
            assert_eq!(at(w / 2, h / 2), 255);
            assert_eq!(at(w / 2, 0), 255);
            assert_eq!(at(w / 2, h - 1), 255);
            assert_eq!(at(0, h / 2), 255);
            assert_eq!(at(w - 1, h / 2), 255);
            assert!(alpha.iter().all(|&a| a == 0 || a == 255));
            let opaque = alpha.iter().filter(|&&a| a == 255).count();
            let total = w * h;
            assert!(
                opaque * 100 > total * 97,
                "too much alpha cut: {opaque}/{total}"
            );
        }
        assert!(build_alpha_mask(0, 10).is_empty());
        assert_eq!(build_alpha_mask(1, 1), vec![255u8]);
    }

    // ----- colour conversion ------------------------------------------------

    #[test]
    fn rgb_to_bt709_limited_nv12_known_colors() {
        assert_eq!(rgb_to_y(0, 0, 0), 16);
        assert_eq!(rgb_to_y(255, 255, 255), 235);
        assert_eq!(rgb_sum_to_uv(0, 0, 0), (128, 128));
        assert_eq!(rgb_sum_to_uv(4 * 255, 4 * 255, 4 * 255), (128, 128));
        for v in [1u8, 32, 64, 128, 200, 254] {
            let s = 4 * v as u32;
            assert_eq!(rgb_sum_to_uv(s, s, s), (128, 128), "grey {v}");
        }
        // Pure red (255,0,0): Y≈63, U≈102, V≈240.
        assert_eq!(rgb_to_y(255, 0, 0), 63);
        let (u, v) = rgb_sum_to_uv(1020, 0, 0);
        assert!((u as i32 - 102).abs() <= 1, "red U={u}");
        assert!((v as i32 - 240).abs() <= 1, "red V={v}");
        // Pure green (0,255,0): Y≈172, U≈41, V≈26.
        assert_eq!(rgb_to_y(0, 255, 0), 172);
        let (u, v) = rgb_sum_to_uv(0, 1020, 0);
        assert!((u as i32 - 41).abs() <= 1, "green U={u}");
        assert!((v as i32 - 26).abs() <= 1, "green V={v}");
        // Pure blue (0,0,255): Y≈32, U≈241, V≈118.
        assert_eq!(rgb_to_y(0, 0, 255), 32);
        let (u, v) = rgb_sum_to_uv(0, 0, 1020);
        assert!((u as i32 - 241).abs() <= 1, "blue U={u}");
        assert!((v as i32 - 118).abs() <= 1, "blue V={v}");
    }

    // ----- canvas composition ----------------------------------------------

    #[test]
    fn compose_white_and_black_camera_frames() {
        let mut composer = CanvasComposer::new(1920, 1080); // 304x172, margin 14
        let w = composer.width as usize;
        let h = composer.height as usize;

        // 640x360 white camera nearly fills the 616x346 canvas; leftover pixel(s) stay black.
        let white = solid_frame(640, 360, 255, 255, 255);
        assert!(composer.compose(&white, 640, 360, false));
        let center = (h / 2) * w + w / 2;
        let center_uv = (h / 4) * w + (w / 2 & !1);
        assert_eq!(composer.y[center], 235);
        assert_eq!(
            (composer.uv[center_uv], composer.uv[center_uv + 1]),
            (128, 128)
        );
        let (fx, fy, fw2, fh2) = fit_rect(640, 360, w as i32, h as i32);
        assert!(fx >= 0 && fy >= 0 && fx + fw2 <= w as i32 && fy + fh2 <= h as i32);
        let outside = if fx + fw2 < w as i32 {
            Some((w - 1, h / 2))
        } else if fy + fh2 < h as i32 {
            Some((w / 2, h - 1))
        } else if fx > 0 {
            Some((0, h / 2))
        } else {
            None
        };
        if let Some((ox, oy)) = outside {
            assert_eq!(composer.y[oy * w + ox], 16);
            let ouv = (oy / 2) * w + (ox & !1);
            assert_eq!(
                (composer.uv[ouv], composer.uv[ouv + 1]),
                (128, 128)
            );
        }

        let black = solid_frame(640, 360, 0, 0, 0);
        assert!(composer.compose(&black, 640, 360, false));
        assert_eq!(composer.y[center], 16);
        assert_eq!(
            (composer.uv[center_uv], composer.uv[center_uv + 1]),
            (128, 128)
        );
    }

    #[test]
    fn compose_4_3_camera_pillarboxes_black_bars_and_keeps_center_color() {
        let mut composer = CanvasComposer::new(1920, 1080); // 616x346
        let w = composer.width as usize;
        let h = composer.height as usize;
        let (r, g, b) = (200u8, 100u8, 50u8);
        let frame = solid_frame(640, 480, r, g, b);
        assert!(composer.compose(&frame, 640, 480, false));

        let expect_y = rgb_to_y(r, g, b);
        let (expect_u, expect_v) = rgb_sum_to_uv(4 * r as u32, 4 * g as u32, 4 * b as u32);

        let (fx, fy, fw2, fh2) = fit_rect(640, 480, w as i32, h as i32);
        let (fx, fy, fw2, fh2) = (fx as usize, fy as usize, fw2 as usize, fh2 as usize);
        assert!(fx >= 10 && fw2 > 100 && fh2 > 100);
        let _ = fy;
        for x in [0usize, 10, fx - 2] {
            assert_eq!(composer.y[(h / 2) * w + x], 16, "left bar x={x}");
        }
        // Chroma blocks fully inside the left bar are neutral. (Block x=36
        // covers columns 36 and 37, so it averages the bar with the first video
        // column; that is expected.)
        for x in [0usize, 10, (fx.saturating_sub(4)) & !1] {
            let uv = ((h / 4) * w) + x;
            assert_eq!(
                (composer.uv[uv], composer.uv[uv + 1]),
                (128, 128),
                "left bar uv x={x}"
            );
        }
        for x in [fx + fw2 + 2, (fx + fw2 + w) / 2, w - 1] {
            assert_eq!(composer.y[(h / 2) * w + x], 16, "right bar x={x}");
        }
        if fx + fw2 < w {
            let uv = ((h / 4) * w) + (fx + fw2);
            assert_eq!(
                (composer.uv[uv], composer.uv[uv + 1]),
                (128, 128),
                "right bar uv"
            );
        }

        let inside_row = (h / 2) * w;
        for x in [fx + 2, fx + fw2 / 2, fx + fw2 - 2] {
            assert_eq!(composer.y[inside_row + x], expect_y, "video x={x}");
        }
        let cx = (w / 2) & !1;
        let cy_block = (h / 4) * w;
        let (u, v) = (composer.uv[cy_block + cx], composer.uv[cy_block + cx + 1]);
        assert!(
            (u as i32 - expect_u as i32).abs() <= 1,
            "center U={u} expected {expect_u}"
        );
        assert!(
            (v as i32 - expect_v as i32).abs() <= 1,
            "center V={v} expected {expect_v}"
        );
        assert_eq!(composer.alpha[0], 0);
        assert_eq!(composer.alpha[(h / 2) * w + w / 2], 255);
    }

    #[test]
    fn compose_wide_camera_letterboxes_black_bars_top_and_bottom() {
        let mut composer = CanvasComposer::new(3840, 2160); // 640x360
        let w = composer.width as usize;
        let h = composer.height as usize;
        assert_eq!((w, h), (640, 360));
        let (r, g, b) = (10u8, 220u8, 90u8);
        let frame = solid_frame(1280, 360, r, g, b);
        assert!(composer.compose(&frame, 1280, 360, false));

        let expect_y = rgb_to_y(r, g, b);
        let (_, fy, _, fh2) = fit_rect(1280, 360, w as i32, h as i32);
        let (fy, fh2) = (fy as usize, fh2 as usize);
        assert!(fy >= 20 && fh2 >= 100);
        for y in [0usize, 20, fy - 2] {
            let row = y * w;
            for x in [0usize, 100, 300, w - 1] {
                assert_eq!(composer.y[row + x], 16, "top bar ({x},{y})");
            }
            if y + 1 < fy {
                let uv = (y / 2) * w;
                assert_eq!(
                    (composer.uv[uv], composer.uv[uv + 1]),
                    (128, 128),
                    "top bar uv y={y}"
                );
            }
        }
        for y in [fy + fh2, 300, h - 1] {
            let row = y * w;
            for x in [0usize, 100, 300, w - 1] {
                assert_eq!(composer.y[row + x], 16, "bottom bar ({x},{y})");
            }
            if y >= fy + fh2 && y % 2 == 0 {
                let uv = (y / 2) * w;
                assert_eq!(
                    (composer.uv[uv], composer.uv[uv + 1]),
                    (128, 128),
                    "bottom bar uv y={y}"
                );
            }
        }
        for y in [fy + 2, fy + fh2 / 2, fy + fh2 - 2] {
            assert_eq!(composer.y[y * w + w / 2], expect_y, "video row y={y}");
        }
    }

    #[test]
    fn compose_handles_camera_resolution_changes() {
        let mut composer = CanvasComposer::new(1920, 1080); // 304x172
        let w = composer.width as usize;
        let h = composer.height as usize;

        let teal = solid_frame(640, 360, 0, 200, 200);
        assert!(composer.compose(&teal, 640, 360, false));
        let teal_y = rgb_to_y(0, 200, 200);
        assert_eq!(composer.y[(h / 2) * w + 4], teal_y);

        let magenta = solid_frame(320, 240, 255, 0, 255);
        assert!(composer.compose(&magenta, 320, 240, false));
        assert_eq!(composer.y[(h / 2) * w + 4], 16);
        let magenta_y = rgb_to_y(255, 0, 255);
        assert_eq!(composer.y[(h / 2) * w + w / 2], magenta_y);

        let orange = solid_frame(240, 320, 255, 128, 0);
        assert!(composer.compose(&orange, 240, 320, false));
        let orange_y = rgb_to_y(255, 128, 0);
        assert_eq!(composer.y[(h / 2) * w + w / 2], orange_y);
        assert_eq!(composer.y[(h / 2) * w + 20], 16);
    }

    #[test]
    fn compose_mirrors_frame_horizontally_when_requested() {
        // 640x360 frame: left half red, right half blue.
        let (fw, fh) = (640usize, 360usize);
        let mut frame = Vec::with_capacity(fw * fh * 4);
        for _y in 0..fh {
            for x in 0..fw {
                if x < fw / 2 {
                    frame.extend_from_slice(&[0, 0, 255, 0]); // BGRX red
                } else {
                    frame.extend_from_slice(&[255, 0, 0, 0]); // BGRX blue
                }
            }
        }
        let red_y = rgb_to_y(255, 0, 0);
        let blue_y = rgb_to_y(0, 0, 255);
        assert_ne!(red_y, blue_y);

        let mut composer = CanvasComposer::new(1920, 1080); // 304x172
        let w = composer.width as usize;
        let h = composer.height as usize;
        let row = (h / 2) * w;

        // Unmirrored: red on the left, blue on the right.
        assert!(composer.compose(&frame, fw, fh, false));
        assert_eq!(composer.y[row + 40], red_y);
        assert_eq!(composer.y[row + w - 40], blue_y);

        // Mirrored: the halves swap.
        assert!(composer.compose(&frame, fw, fh, true));
        assert_eq!(composer.y[row + 40], blue_y);
        assert_eq!(composer.y[row + w - 40], red_y);

        // Mirrored 4:3 frame keeps its pillarbox bars black.
        let frame_4_3 = solid_frame(640, 480, 0, 255, 0);
        assert!(composer.compose(&frame_4_3, 640, 480, true));
        assert_eq!(composer.y[row], 16);
        assert_eq!(composer.y[row + w - 1], 16);
        assert_eq!(composer.y[row + w / 2], rgb_to_y(0, 255, 0));
    }

    #[test]
    fn compose_rejects_invalid_frames_without_touching_canvas() {
        let mut composer = CanvasComposer::new(1920, 1080);
        let frame = solid_frame(640, 360, 255, 255, 255);
        assert!(composer.compose(&frame, 640, 360, false));
        let before_y = composer.y.clone();
        let before_uv = composer.uv.clone();

        assert!(!composer.compose(&[], 640, 360, false));
        assert!(!composer.compose(&frame[..frame.len() - 1], 640, 360, false));
        assert!(!composer.compose(&frame, 0, 360, false));
        assert!(!composer.compose(&frame, 640, 0, false));
        assert_eq!(composer.y, before_y);
        assert_eq!(composer.uv, before_uv);
    }

    // ----- BGRX packing (camera buffers) -----------------------------------

    #[test]
    fn pack_bgrx_top_down_positive_stride() {
        let a = px(255, 0, 0);
        let b = px(0, 255, 0);
        let c = px(0, 0, 255);
        let d = px(10, 20, 30);
        let mut src = Vec::new();
        for row in [[a, b], [c, d]] {
            for p in row {
                src.extend_from_slice(&p);
            }
        }
        let mut dst = Vec::new();
        assert!(pack_bgrx(&src, 2, 2, 8, false, &mut dst));
        assert_eq!(dst, src);

        assert!(pack_bgrx(&src, 2, 2, 8, true, &mut dst));
        let mut expected = Vec::new();
        for row in [[b, a], [d, c]] {
            for p in row {
                expected.extend_from_slice(&p);
            }
        }
        assert_eq!(dst, expected);
    }

    #[test]
    fn pack_bgrx_bottom_up_negative_stride_flips_rows() {
        let a = px(1, 2, 3);
        let b = px(4, 5, 6);
        let c = px(7, 8, 9);
        let d = px(10, 11, 12);
        let mut src = Vec::new();
        for row in [[c, d], [a, b]] {
            for p in row {
                src.extend_from_slice(&p);
            }
        }
        let mut dst = Vec::new();
        assert!(pack_bgrx(&src, 2, 2, -8, false, &mut dst));
        let mut expected = Vec::new();
        for row in [[a, b], [c, d]] {
            for p in row {
                expected.extend_from_slice(&p);
            }
        }
        assert_eq!(dst, expected);

        assert!(pack_bgrx(&src, 2, 2, -8, true, &mut dst));
        let mut expected = Vec::new();
        for row in [[b, a], [d, c]] {
            for p in row {
                expected.extend_from_slice(&p);
            }
        }
        assert_eq!(dst, expected);
    }

    #[test]
    fn pack_bgrx_ignores_row_padding_for_both_orientations() {
        let a = px(1, 1, 1);
        let b = px(2, 2, 2);
        let c = px(3, 3, 3);
        let d = px(4, 4, 4);
        let pad = [0xEEu8; 4];

        let mut src = Vec::new();
        for row in [[a, b], [c, d]] {
            for p in row {
                src.extend_from_slice(&p);
            }
            src.extend_from_slice(&pad);
        }
        let mut dst = Vec::new();
        assert!(pack_bgrx(&src, 2, 2, 12, false, &mut dst));
        let mut expected = Vec::new();
        for row in [[a, b], [c, d]] {
            for p in row {
                expected.extend_from_slice(&p);
            }
        }
        assert_eq!(dst, expected);

        let mut src = Vec::new();
        for row in [[c, d], [a, b]] {
            for p in row {
                src.extend_from_slice(&p);
            }
            src.extend_from_slice(&pad);
        }
        assert!(pack_bgrx(&src, 2, 2, -12, false, &mut dst));
        assert_eq!(dst, expected);
    }

    #[test]
    fn pack_bgrx_rejects_invalid_inputs_without_touching_dst() {
        let src = vec![0u8; 2 * 2 * 4];
        let mut dst = vec![9u8, 9, 9];
        assert!(!pack_bgrx(&src[..12], 2, 2, 8, false, &mut dst));
        assert_eq!(dst, vec![9u8, 9, 9]);
        assert!(!pack_bgrx(&src, 2, 2, 4, false, &mut dst));
        assert!(!pack_bgrx(&src, 2, 2, 0, false, &mut dst));
        assert!(!pack_bgrx(&src, 2, 2, i32::MIN, false, &mut dst));
        assert!(!pack_bgrx(&src, 0, 2, 8, false, &mut dst));
        assert!(!pack_bgrx(&src, 2, 0, 8, false, &mut dst));
        assert!(!pack_bgrx(&src, MAX_FRAME_DIM + 1, 1, 0, false, &mut dst));
        assert_eq!(dst, vec![9u8, 9, 9]);
    }

    #[test]
    fn pack_bgrx_single_row_and_single_pixel() {
        let a = px(200, 100, 50);
        let mut dst = Vec::new();
        assert!(pack_bgrx(&a, 1, 1, 4, false, &mut dst));
        assert_eq!(dst, a);
        assert!(pack_bgrx(&a, 1, 1, -4, true, &mut dst));
        assert_eq!(dst, a);
        let row = [a, px(1, 2, 3)];
        let mut src = Vec::new();
        for p in row {
            src.extend_from_slice(&p);
        }
        assert!(pack_bgrx(&src, 2, 1, -8, false, &mut dst));
        assert_eq!(dst, src);
    }

    // ----- WIC JPEG roundtrip ----------------------------------------------

    #[test]
    fn wic_jpeg_roundtrip_preserves_dimensions_and_colors() {
        let _com = TestCom::new();
        let (w, h) = (32usize, 24usize);
        // Four solid quadrants: red, green, blue, white.
        let quadrants = [
            (255u8, 0u8, 0u8),
            (0, 255, 0),
            (0, 0, 255),
            (255, 255, 255),
        ];
        let mut frame = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let qx = if x < w / 2 { 0 } else { 1 };
                let qy = if y < h / 2 { 0 } else { 1 };
                let (r, g, b) = quadrants[qy * 2 + qx];
                let off = (y * w + x) * 4;
                frame[off] = b;
                frame[off + 1] = g;
                frame[off + 2] = r;
                frame[off + 3] = 0xFF;
            }
        }

        let mut encoder = JpegEncoder::new().expect("WIC JPEG encoder");
        let mut decoder = JpegDecoder::new().expect("WIC JPEG decoder");

        // Encode twice with the same reusable factory to exercise frame reuse.
        let jpeg = encoder.encode(&frame, w, h).expect("encode JPEG");
        let jpeg2 = encoder.encode(&frame, w, h).expect("encode JPEG again");
        assert!(jpeg.len() > 100, "JPEG suspiciously small: {}", jpeg.len());
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "JPEG must start with SOI");
        assert_eq!(&jpeg2[..2], &[0xFF, 0xD8]);

        for bytes in [&jpeg, &jpeg2] {
            let (dw, dh) = decoder.decode(bytes).expect("decode JPEG");
            assert_eq!((dw, dh), (w, h), "decoded dimensions");
            assert_eq!(decoder.bgr.len(), w * h * 4);

            // Average colour of the central part of each 16x12 quadrant, away
            // from the JPEG block boundary at x=16 / y=12 (tolerance ±12).
            let avg = |x0: usize, y0: usize, x1: usize, y1: usize| -> (i32, i32, i32) {
                let mut sum = (0i32, 0i32, 0i32);
                let mut n = 0i32;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let off = (y * w + x) * 4;
                        let p = &decoder.bgr[off..off + 4];
                        sum.0 += p[2] as i32; // R
                        sum.1 += p[1] as i32; // G
                        sum.2 += p[0] as i32; // B
                        n += 1;
                    }
                }
                (sum.0 / n, sum.1 / n, sum.2 / n)
            };
            let regions = [
                (3usize, 3usize, 13usize, 9usize, (255, 0, 0)),
                (19, 3, 29, 9, (0, 255, 0)),
                (3, 15, 13, 21, (0, 0, 255)),
                (19, 15, 29, 21, (255, 255, 255)),
            ];
            for (x0, y0, x1, y1, (er, eg, eb)) in regions {
                let (ar, ag, ab) = avg(x0, y0, x1, y1);
                assert!(
                    (ar - er).abs() <= 12 && (ag - eg).abs() <= 12 && (ab - eb).abs() <= 12,
                    "quadrant ({x0},{y0})-({x1},{y1}) avg=({ar},{ag},{ab}) expected=({er},{eg},{eb})"
                );
            }
        }

        // A solid grey frame round-trips closely and stays neutral-ish.
        let grey = solid_frame(32, 24, 128, 128, 128);
        let jpeg = encoder.encode(&grey, 32, 24).expect("encode grey");
        let (dw, dh) = decoder.decode(&jpeg).expect("decode grey");
        assert_eq!((dw, dh), (32, 24));
        let sum: u32 = decoder.bgr[..32 * 24 * 4]
            .chunks_exact(4)
            .map(|p| p[0] as u32 + p[1] as u32 + p[2] as u32)
            .sum();
        let avg = sum as f64 / (32.0 * 24.0 * 3.0);
        assert!((avg - 128.0).abs() <= 12.0, "grey average {avg}");

        // An encoded JPEG can be fed straight through the canvas composer.
        let mut composer = CanvasComposer::new(1920, 1080);
        let (dw, dh) = decoder.decode(&jpeg).expect("decode for composer");
        assert!(composer.compose(&decoder.bgr, dw, dh, false));
        let w_c = composer.width as usize;
        let h_c = composer.height as usize;
        assert!(composer.y[(h_c / 2) * w_c + w_c / 2] > 100);

        // Garbage does not panic and is reported as an error.
        assert!(decoder.decode(&[0u8; 8]).is_err());
        assert!(decoder.decode(&[]).is_err());
    }

    // ----- start_server / no-camera paths ----------------------------------

    #[test]
    fn start_server_with_empty_device_list_is_ok_none_and_silent() {
        // Grab a port first: with no cameras start_server must return Ok(None)
        // BEFORE binding, so it must succeed even though the port is in use.
        let blocker = TcpListener::bind(("0.0.0.0", 0)).expect("bind test port");
        let port = blocker.local_addr().expect("local_addr").port();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let result = start_server_with_cameras(
            Vec::new(),
            Some("Logitech HD Webcam C920".to_string()),
            port,
            Arc::new(move |msg: String| {
                if let Ok(mut guard) = sink.lock() {
                    guard.push(msg);
                }
            }),
        );
        match result {
            Ok(None) => {}
            Ok(Some(mut server)) => {
                let name = server.camera_name();
                server.stop();
                panic!("expected Ok(None) with an empty camera list, got server for {name:?}");
            }
            Err(e) => panic!("expected Ok(None) with an empty camera list, got Err: {e}"),
        }
        let recorded = logs.lock().map(|g| g.len()).unwrap_or(0);
        assert_eq!(recorded, 0, "no-camera start_server must be silent");
        drop(blocker);
    }

    #[test]
    fn listener_cache_reuses_same_port_and_rejects_busy_new_port() {
        // A fresh port: acquire once, drop the clone handed to the caller. The
        // cached original must keep the port bound, so a competing plain bind
        // fails, while acquiring the same port again succeeds from the cache
        // and accepts connections.
        let port = free_tcp_port();
        let first = acquire_listener(port).expect("acquire new port");
        drop(first);
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_err(),
            "cached listener must keep the port bound"
        );
        let second = acquire_listener(port).expect("acquire cached port");
        let client = TcpStream::connect(("127.0.0.1", port)).expect("connect to cached listener");
        let (conn, _) = second.accept().expect("accept from cached listener");
        drop(conn);
        drop(client);
        drop(second);

        // A different, uncached port owned by someone else still fails to bind
        // with a clear Vietnamese error mentioning the port.
        let blocker = TcpListener::bind(("0.0.0.0", 0)).expect("blocker listener");
        let busy_port = blocker.local_addr().expect("blocker addr").port();
        let err = acquire_listener(busy_port).expect_err("busy new port must fail");
        assert!(
            err.contains("Không mở được cổng") && err.contains(&busy_port.to_string()),
            "unexpected error: {err}"
        );
        drop(blocker);
    }

    #[test]
    fn start_server_returns_err_when_new_port_is_owned_by_another_process() {
        // Simulate another process owning the port. The camera list is
        // non-empty so the code reaches the bind step, but binding fails before
        // any thread is spawned or camera is opened.
        let blocker = TcpListener::bind(("0.0.0.0", 0)).expect("blocker listener");
        let port = blocker.local_addr().expect("blocker addr").port();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let result = start_server_with_cameras(
            vec!["Fake UVC Camera".to_string()],
            None,
            port,
            Arc::new(move |msg: String| {
                if let Ok(mut guard) = sink.lock() {
                    guard.push(msg);
                }
            }),
        );
        match result {
            Err(e) => {
                assert!(
                    e.contains("Không mở được cổng") && e.contains(&port.to_string()),
                    "unexpected error: {e}"
                );
            }
            Ok(Some(mut server)) => {
                server.stop();
                panic!("expected a bind error for a port owned by another process");
            }
            Ok(None) => panic!("eligible camera present, expected Err not Ok(None)"),
        }
        assert_eq!(logs.lock().map(|g| g.len()).unwrap_or(0), 0);
        drop(blocker);
    }

    #[test]
    fn start_server_with_only_lanstream_virtual_cards_is_ok_none_and_silent() {
        let only_virtual = vec![
            "LANStream Capture Card".to_string(),
            "LANStream Capture P2".to_string(),
            "LANStream Capture P3".to_string(),
        ];
        let blocker = TcpListener::bind(("0.0.0.0", 0)).expect("bind test port");
        let port = blocker.local_addr().expect("local_addr").port();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let result = start_server_with_cameras(
            only_virtual,
            None,
            port,
            Arc::new(move |msg: String| {
                if let Ok(mut guard) = sink.lock() {
                    guard.push(msg);
                }
            }),
        );
        match result {
            Ok(None) => {}
            Ok(Some(mut server)) => {
                server.stop();
                panic!("LANStream virtual capture cards must not start a webcam server");
            }
            Err(e) => panic!("expected Ok(None) for virtual-only cameras, got Err: {e}"),
        }
        assert_eq!(logs.lock().map(|g| g.len()).unwrap_or(0), 0);
        drop(blocker);
    }

    #[test]
    fn list_webcams_returns_only_eligible_names() {
        // Exercises real Media Foundation enumeration (COM init tolerant of an
        // already-initialized apartment) and the LANStream Capture filter.
        let names = list_webcams();
        eprintln!("list_webcams() = {names:?}");
        for name in &names {
            assert!(
                is_eligible_camera_name(name),
                "ineligible device leaked through list_webcams: {name:?}"
            );
            assert!(!name.trim().is_empty());
        }
    }

    #[test]
    fn no_camera_machine_returns_ok_none_silently() {
        // When the machine really has no eligible camera, the public
        // `start_server` must return Ok(None) without binding or logging.
        // Skipped on machines that do have a camera.
        let cameras = list_webcams();
        if !cameras.is_empty() {
            return;
        }
        let port = free_tcp_port();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        let result = start_server(
            None,
            port,
            Arc::new(move |msg: String| {
                if let Ok(mut guard) = sink.lock() {
                    guard.push(msg);
                }
            }),
        );
        match result {
            Ok(None) => {}
            Ok(Some(mut server)) => {
                let name = server.camera_name();
                server.stop();
                panic!("expected Ok(None) without cameras, got server for {name:?}");
            }
            Err(e) => panic!("expected Ok(None) without cameras, got Err: {e}"),
        }
        let recorded = logs.lock().map(|g| g.len()).unwrap_or(0);
        assert_eq!(recorded, 0, "no-camera start_server must be silent");
    }

    /// Manual hardware/server check
    /// (`cargo test --bin LANStream live_webcam_loopback -- --ignored --nocapture`):
    /// 1. receiver-only mode (no server) → not connected, no camera name, overlay
    ///    inactive, prompt stop, bounded logs;
    /// 2. sender server + receiver feed on 127.0.0.1 → overlay becomes active,
    ///    camera name + is_connected match the first camera;
    /// 3. if a second camera exists, restart with it and verify the name
    ///    switches;
    /// 4. stop both twice, overlay inactive.
    #[test]
    #[ignore]
    fn live_webcam_loopback() {
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let make_logger = |logs: &Arc<Mutex<Vec<String>>>| -> Arc<dyn Fn(String) + Send + Sync> {
            let sink = Arc::clone(logs);
            Arc::new(move |msg: String| {
                eprintln!("[webcam log] {msg}");
                if let Ok(mut guard) = sink.lock() {
                    guard.push(msg);
                }
            })
        };
        let log_count = |logs: &Arc<Mutex<Vec<String>>>| -> usize {
            logs.lock().map(|g| g.len()).unwrap_or(0)
        };
        let reader = lanstream_shm::WebcamOverlayReader::open_default()
            .expect("WebcamOverlayReader::open_default");

        // ---- 1. Receiver-only mode: no server on this port. ----------------
        let port = free_tcp_port();
        let mut feed = start_remote_feed(
            "127.0.0.1".to_string(),
            port,
            1920,
            1080,
            true,
            make_logger(&logs),
        )
        .expect("start_remote_feed (receiver only)");
        thread::sleep(Duration::from_millis(1500));
        assert!(!feed.is_connected(), "receiver-only feed must not be connected");
        assert_eq!(feed.camera_name(), None, "receiver-only feed has no camera name");
        assert!(!reader.is_active(), "receiver-only feed must not publish overlay");
        let receiver_only_logs = log_count(&logs);
        assert!(
            receiver_only_logs <= 3,
            "receiver-only logs must be bounded, got {receiver_only_logs}: {:?}",
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        let t0 = Instant::now();
        feed.stop();
        let receiver_only_stop = t0.elapsed();
        feed.stop();
        assert!(
            receiver_only_stop < Duration::from_millis(1500),
            "receiver-only stop took {receiver_only_stop:?}"
        );
        assert!(!feed.is_connected());
        eprintln!(
            "receiver-only ok: stop() took {receiver_only_stop:?}, logs {:?}",
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );

        // ---- 2. Sender + receiver loopback with the first camera. ----------
        let cameras = list_webcams();
        eprintln!("list_webcams() = {cameras:?}");
        if cameras.is_empty() {
            eprintln!("no eligible camera on this machine; loopback segment skipped");
            return;
        }
        let port = free_tcp_port();
        let mut server = match start_server(Some(cameras[0].clone()), port, make_logger(&logs))
            .expect("start_server")
        {
            Some(server) => server,
            None => {
                eprintln!("start_server returned None despite cameras; skipping");
                return;
            }
        };
        let mut feed = start_remote_feed(
            "127.0.0.1".to_string(),
            port,
            1920,
            1080,
            true,
            make_logger(&logs),
        )
        .expect("start_remote_feed");

        let mut active = false;
        for _ in 0..60 {
            if reader.is_active() {
                active = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            active,
            "overlay did not become active; logs: {:?}",
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        let mut matched = false;
        for _ in 0..30 {
            if feed.camera_name().as_deref() == Some(cameras[0].as_str())
                && feed.is_connected()
                && server.camera_name().as_deref() == Some(cameras[0].as_str())
            {
                matched = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            matched,
            "camera metadata/is_connected mismatch: feed={:?} connected={} server={:?} logs={:?}",
            feed.camera_name(),
            feed.is_connected(),
            server.camera_name(),
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(500));
        let t0 = Instant::now();
        feed.stop();
        let feed_stop = t0.elapsed();
        feed.stop();
        let t1 = Instant::now();
        server.stop();
        let server_stop = t1.elapsed();
        server.stop();
        assert!(feed_stop < Duration::from_millis(1500), "feed stop took {feed_stop:?}");
        assert!(server_stop < Duration::from_millis(1200), "server stop took {server_stop:?}");
        assert!(!feed.is_connected());
        let mut inactive = false;
        for _ in 0..30 {
            if !reader.is_active() {
                inactive = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(inactive, "overlay must be inactive after stop()");
        eprintln!(
            "loopback ok with {:?}: feed stop {feed_stop:?}, server stop {server_stop:?}",
            cameras[0]
        );

        // ---- 3. Second camera (if present): immediately restart on the SAME
        // port. The cached listener from segment 2 must still be bound, so this
        // must succeed right after stop() even though the previous receiver
        // connection was just closed (TIME_WAIT would otherwise fail bind).
        if cameras.len() > 1 {
            let mut server = match start_server(
                Some(cameras[1].clone()),
                port,
                make_logger(&logs),
            ) {
                Ok(Some(server)) => server,
                Ok(None) => panic!("second camera {:?} disappeared after restart", cameras[1]),
                Err(e) => panic!(
                    "start_server on the same port {port} right after stop failed: {e}"
                ),
            };
            let mut feed = start_remote_feed(
                "127.0.0.1".to_string(),
                port,
                1920,
                1080,
                true,
                make_logger(&logs),
            )
            .expect("start_remote_feed (second camera)");
            let mut switched = false;
            for _ in 0..60 {
                if reader.is_active()
                    && feed.camera_name().as_deref() == Some(cameras[1].as_str())
                    && feed.is_connected()
                {
                    switched = true;
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            assert!(
                switched,
                "second camera {:?} did not become active: feed={:?} connected={} logs={:?}",
                cameras[1],
                feed.camera_name(),
                feed.is_connected(),
                logs.lock().map(|g| g.clone()).unwrap_or_default()
            );
            feed.stop();
            feed.stop();
            server.stop();
            server.stop();
            let mut inactive = false;
            for _ in 0..30 {
                if !reader.is_active() {
                    inactive = true;
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            assert!(inactive, "overlay must be inactive after second stop()");
            eprintln!("second camera ok: {:?} (port {port})", cameras[1]);
        }

        eprintln!(
            "live_webcam_loopback ok; logs: {:#?}",
            logs.lock().map(|g| g.clone()).unwrap_or_default()
        );
    }
}
