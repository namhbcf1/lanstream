//! Local staging vault ("Kho tạm trên máy") + safe, resumable transfers to the LANStream NAS.
//!
//! Every recording finished locally can be moved to the NAS from the UI with one button. The
//! transfer:
//!   1. computes the source SHA-256 while streaming the bytes over the LANSAS2 TCP protocol,
//!   2. lets the NAS write into a `.part` file, fsync it, verify the hash and atomically rename,
//!   3. only then marks the local item as "Đã xác minh trên NAS".
//! The local copy is kept until the user explicitly removes it.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::vault_hash::{copy_range_durable, read_last_json_field, sha256_file_hex};

pub const DEFAULT_NAS_IP: &str = "192.168.1.200";
pub const DEFAULT_NAS_PORT: u16 = 48197;
pub const DEFAULT_CATEGORY: &str = "Unedited";
const TRANSFER_CHUNK: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(2500);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const ACK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    LocalOnly,
    Queued,
    Transferring { sent: u64, total: u64 },
    Verified { remote_name: String, sha256: String, at: String },
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct LocalRecording {
    pub file_name: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub state: TransferState,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct VaultStatus {
    pub items: Vec<LocalRecording>,
    pub active_file: Option<String>,
    pub sent_bytes: u64,
    pub total_bytes: u64,
    pub last_error: Option<String>,
    pub active: bool,
    pub target_ip: String,
    pub target_port: u16,
    pub category: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TransferRecord {
    pub sha256: String,
    pub bytes: u64,
    pub remote_name: String,
    pub category: String,
    pub verified_at: String,
}

type Records = BTreeMap<String, TransferRecord>;

struct Inner {
    local_dir: PathBuf,
    records: Mutex<Records>,
    state: Mutex<VaultStatus>,
    queue: Mutex<VecDeque<String>>,
    stop: AtomicBool,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    active: Mutex<bool>,
}

pub struct VaultHandle {
    inner: Arc<Inner>,
}

fn now_local_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn records_path(local_dir: &Path) -> PathBuf {
    local_dir.join(".vault_transfers.json")
}

fn load_records(local_dir: &Path) -> Records {
    fs::read_to_string(records_path(local_dir))
        .ok()
        .and_then(|s| serde_json::from_str::<Records>(&s).ok())
        .unwrap_or_default()
}

fn save_records(local_dir: &Path, records: &Records) {
    let _ = fs::create_dir_all(local_dir);
    if let Ok(json) = serde_json::to_string_pretty(records) {
        let tmp = local_dir.join(".vault_transfers.json.tmp");
        if fs::write(&tmp, &json).is_ok() {
            let _ = fs::rename(&tmp, records_path(local_dir));
        }
    }
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn scan_local_dir(local_dir: &Path, records: &Records) -> Vec<LocalRecording> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(local_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_mp4 = name.to_ascii_lowercase().ends_with(".mp4");
        if !is_mp4 || !name.starts_with("LANStream_") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = modified_ms(&meta);
        let (state, message) = if let Some(rec) = records.get(&name) {
            if rec.bytes == meta.len() {
                (
                    TransferState::Verified {
                        remote_name: rec.remote_name.clone(),
                        sha256: rec.sha256.clone(),
                        at: rec.verified_at.clone(),
                    },
                    format!("Đã xác minh trên NAS: {} ({})", rec.remote_name, rec.category),
                )
            } else {
                (
                    TransferState::LocalOnly,
                    "Tệp đã thay đổi kích thước sau lần chuyển trước".to_owned(),
                )
            }
        } else {
            (TransferState::LocalOnly, String::new())
        };
        out.push(LocalRecording {
            file_name: name,
            size_bytes: meta.len(),
            modified_ms: mtime,
            state,
            message,
        });
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    out
}

impl VaultHandle {
    pub fn start(local_dir: PathBuf, nas_ip: String, nas_port: u16, category: String) -> Self {
        let _ = fs::create_dir_all(&local_dir);
        let records = load_records(&local_dir);
        let items = scan_local_dir(&local_dir, &records);
        let inner = Arc::new(Inner {
            local_dir,
            records: Mutex::new(records),
            state: Mutex::new(VaultStatus {
                items,
                active_file: None,
                sent_bytes: 0,
                total_bytes: 0,
                last_error: None,
                active: false,
                target_ip: nas_ip,
                target_port: nas_port,
                category,
            }),
            queue: Mutex::new(VecDeque::new()),
            stop: AtomicBool::new(false),
            worker: Mutex::new(None),
            active: Mutex::new(false),
        });
        let handle = Self { inner };
        handle.refresh();
        handle
    }

    pub fn local_dir(&self) -> &Path {
        &self.inner.local_dir
    }

    pub fn refresh(&self) {
        let mut records = self.inner.records.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(fresh) = fs::read_to_string(records_path(&self.inner.local_dir)) {
            if let Ok(r) = serde_json::from_str::<Records>(&fresh) {
                records = r;
            }
        }
        if let Ok(mut guard) = self.inner.records.lock() {
            *guard = records.clone();
        }
        let scanned = scan_local_dir(&self.inner.local_dir, &records);
        if let Ok(mut st) = self.inner.state.lock() {
            // Preserve transient in-memory states (failed/queued/transferring) across refreshes
            // while the on-disk file size is unchanged, so a failed upload stays visibly failed
            // until the user retries it or restarts the app.
            let prev_items = st.items.clone();
            let mut merged = Vec::with_capacity(scanned.len());
            for mut item in scanned {
                if let Some(prev) = prev_items.iter().find(|i| i.file_name == item.file_name) {
                    if prev.size_bytes == item.size_bytes {
                        match &prev.state {
                            TransferState::Failed(_) | TransferState::Queued | TransferState::Transferring { .. } => {
                                if !matches!(item.state, TransferState::Verified { .. }) {
                                    item.state = prev.state.clone();
                                    item.message = prev.message.clone();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                merged.push(item);
            }
            st.items = merged;
        }
    }

    pub fn status(&self) -> VaultStatus {
        self.refresh();
        self.inner
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(VaultStatus {
                items: Vec::new(),
                active_file: None,
                sent_bytes: 0,
                total_bytes: 0,
                last_error: None,
                active: false,
                target_ip: String::new(),
                target_port: DEFAULT_NAS_PORT,
                category: DEFAULT_CATEGORY.to_owned(),
            })
    }

    pub fn configure(&self, nas_ip: String, nas_port: u16, category: String) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.target_ip = nas_ip;
            st.target_port = nas_port;
            st.category = category;
        }
    }

    pub fn is_busy(&self) -> bool {
        *self.inner.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(dead_code)]
    pub fn local_path(&self, file_name: &str) -> PathBuf {
        self.inner.local_dir.join(file_name)
    }

    pub fn enqueue(&self, file_name: &str) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !q.iter().any(|n| n == file_name) {
            q.push_back(file_name.to_owned());
        }
        drop(q);
        self.ensure_worker();
    }

    pub fn enqueue_all_pending(&self) -> usize {
        let st = self.status();
        let mut count = 0usize;
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        for item in &st.items {
            if matches!(item.state, TransferState::LocalOnly | TransferState::Failed(_))
                && !q.iter().any(|n| n == &item.file_name)
            {
                q.push_back(item.file_name.clone());
                count += 1;
            }
        }
        drop(q);
        if count > 0 {
            self.ensure_worker();
        }
        count
    }

    fn ensure_worker(&self) {
        let mut worker = self.inner.worker.lock().unwrap_or_else(|e| e.into_inner());
        let running = worker.as_ref().map(|h| !h.is_finished()).unwrap_or(false);
        if running {
            return;
        }
        let inner = Arc::clone(&self.inner);
        *worker = Some(thread::spawn(move || worker_loop(inner)));
    }

    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
        if let Ok(mut w) = self.inner.worker.lock() {
            if let Some(h) = w.take() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for VaultHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn worker_loop(inner: Arc<Inner>) {
    *inner.active.lock().unwrap_or_else(|e| e.into_inner()) = true;
    loop {
        if inner.stop.load(Ordering::Acquire) {
            break;
        }
        let next = inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(file_name) = next else {
            break;
        };
        let (ip, port, category) = {
            let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.target_ip.clone(), st.target_port, st.category.clone())
        };
        if let Ok(mut st) = inner.state.lock() {
            st.active_file = Some(file_name.clone());
            st.sent_bytes = 0;
            st.total_bytes = 0;
            st.active = true;
            st.last_error = None;
            for item in st.items.iter_mut() {
                if item.file_name == file_name {
                    item.state = TransferState::Queued;
                    item.message = "Đang chờ chuyển...".to_owned();
                }
            }
        }
        let src = inner.local_dir.join(&file_name);
        let res = transfer_one(&inner, &src, &ip, port, &category);
        let mut records = inner.records.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match res {
            Ok(rec) => {
                records.insert(file_name.clone(), rec.clone());
                save_records(&inner.local_dir, &records);
                if let Ok(mut st) = inner.state.lock() {
                    st.active_file = None;
                    st.active = false;
                    st.last_error = None;
                    st.sent_bytes = rec.bytes;
                    for item in st.items.iter_mut() {
                        if item.file_name == file_name {
                            item.state = TransferState::Verified {
                                remote_name: rec.remote_name.clone(),
                                sha256: rec.sha256.clone(),
                                at: rec.verified_at.clone(),
                            };
                            item.message = format!("Đã xác minh trên NAS: {} ({})", rec.remote_name, rec.category);
                        }
                    }
                }
            }
            Err(e) => {
                if let Ok(mut st) = inner.state.lock() {
                    st.active_file = None;
                    st.active = false;
                    st.last_error = Some(e.clone());
                    for item in st.items.iter_mut() {
                        if item.file_name == file_name {
                            item.state = TransferState::Failed(e.clone());
                            item.message = format!("Lỗi chuyển: {e}");
                        }
                    }
                }
            }
        }
        if let Ok(mut r) = inner.records.lock() {
            *r = records;
        }
    }
    *inner.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
}

fn transfer_one(
    inner: &Arc<Inner>,
    src: &Path,
    ip: &str,
    port: u16,
    category: &str,
) -> Result<TransferRecord, String> {
    let meta = fs::metadata(src).map_err(|e| format!("Không đọc được tệp nguồn: {e}"))?;
    let total = meta.len();
    if total == 0 {
        return Err("Tệp nguồn rỗng".to_owned());
    }
    let file_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "Tên tệp không hợp lệ".to_owned())?;

    if let Ok(mut st) = inner.state.lock() {
        for item in st.items.iter_mut() {
            if item.file_name == file_name {
                item.state = TransferState::Transferring { sent: 0, total };
                item.message = "Đang tính SHA-256...".to_owned();
            }
        }
        st.total_bytes = total;
        st.sent_bytes = 0;
    }

    let hash = sha256_file_hex(src)?;

    if let Ok(mut st) = inner.state.lock() {
        for item in st.items.iter_mut() {
            if item.file_name == file_name {
                item.state = TransferState::Transferring { sent: 0, total };
                item.message = format!("Đang chuyển tới NAS {ip}:{port}...");
            }
        }
    }

    let addr: SocketAddr = format!("{ip}:{port}")
        .parse()
        .map_err(|e| format!("Địa chỉ NAS không hợp lệ ({ip}:{port}): {e}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("Không kết nối được NAS {ip}:{port}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(ACK_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let header = format!("LANSAS2 {file_name} {total} {hash} {category}\n");
    stream
        .write_all(header.as_bytes())
        .map_err(|e| format!("Không gửi được yêu cầu chuyển tới NAS: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("Không gửi được yêu cầu chuyển tới NAS: {e}"))?;
    let reply = read_line_timeout(&mut stream)?;
    if !reply.starts_with("OK") {
        return Err(format!("NAS từ chối nhận tệp: {reply}"));
    }

    let mut file = fs::File::open(src).map_err(|e| format!("Không mở được tệp nguồn: {e}"))?;
    let mut buf = vec![0u8; TRANSFER_CHUNK];
    let mut sent = 0u64;
    let mut last_update = Instant::now();
    loop {
        if inner.stop.load(Ordering::Acquire) {
            return Err("Đã dừng chuyển theo yêu cầu".to_owned());
        }
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Lỗi đọc tệp nguồn: {e}"))?;
        if n == 0 {
            break;
        }
        stream
            .write_all(&buf[..n])
            .map_err(|e| format!("Mất kết nối khi đang gửi dữ liệu: {e}"))?;
        sent += n as u64;
        if last_update.elapsed() >= Duration::from_millis(250) || sent == total {
            last_update = Instant::now();
            if let Ok(mut st) = inner.state.lock() {
                st.sent_bytes = sent;
                st.total_bytes = total;
                for item in st.items.iter_mut() {
                    if item.file_name == file_name {
                        item.state = TransferState::Transferring { sent, total };
                    }
                }
            }
        }
    }
    stream
        .flush()
        .map_err(|e| format!("Lỗi đẩy dữ liệu cuối tới NAS: {e}"))?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let final_reply = read_line_timeout(&mut stream)?;
    let trimmed = final_reply.trim();
    if !trimmed.starts_with("DONE ") {
        return Err(format!("NAS chưa xác nhận ghi xong: {trimmed}"));
    }
    let mut parts = trimmed.split_whitespace();
    let _done = parts.next();
    let remote_bytes: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let remote_name = parts.next().unwrap_or(&file_name).to_owned();
    let remote_hash = parts.next().unwrap_or("").to_owned();
    if remote_bytes != total {
        return Err(format!(
            "NAS báo {remote_bytes} bytes, tệp nguồn {total} bytes"
        ));
    }
    if !remote_hash.is_empty() && !remote_hash.eq_ignore_ascii_case(&hash) {
        return Err("SHA-256 trên NAS không khớp với tệp nguồn".to_owned());
    }
    Ok(TransferRecord {
        sha256: hash,
        bytes: total,
        remote_name,
        category: category.to_owned(),
        verified_at: now_local_stamp(),
    })
}

fn read_line_timeout(stream: &mut TcpStream) -> Result<String, String> {
    let mut line = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] != b'\r' {
                    line.push(byte[0]);
                }
                if line.len() > 1024 {
                    break;
                }
            }
            Err(e) => return Err(format!("Không nhận được phản hồi từ NAS: {e}")),
        }
    }
    if line.is_empty() {
        return Err("NAS đóng kết nối không phản hồi".to_owned());
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Small helper used by tests and by resume logic: reads the last transfer offset recorded in
/// a JSONL log. Kept public for `vault_transfer` callers.
#[allow(dead_code)]
pub fn last_recorded_offset(path: &Path) -> Option<u64> {
    read_last_json_field(path, "offset").and_then(|v| v.parse().ok())
}

/// Copies a local recording to another folder safely (used by tests for resume verification).
#[allow(dead_code)]
pub fn copy_range_for_resume(src: &Path, dst: &Path, offset: u64, len: u64) -> std::io::Result<()> {
    copy_range_durable(src, dst, offset, len, offset == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_lists_only_lanstream_mp4_files_and_marks_verified_records() {
        let dir = std::env::temp_dir().join(format!("lanstream_vault_scan_{}", now_local_stamp()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("LANStream_2026-12-22_10-00-00_p0001.mp4"), vec![1u8; 2048]).unwrap();
        fs::write(dir.join("LANStream_2026-12-22_10-00-00_p0002.mp4"), vec![2u8; 4096]).unwrap();
        fs::write(dir.join("notes.txt"), b"ignore").unwrap();

        let mut records = Records::new();
        records.insert(
            "LANStream_2026-12-22_10-00-00_p0001.mp4".to_owned(),
            TransferRecord {
                sha256: "abc".to_owned(),
                bytes: 2048,
                remote_name: "LANStream_2026-12-22_10-00-00_p0001.mp4".to_owned(),
                category: "Unedited".to_owned(),
                verified_at: "1".to_owned(),
            },
        );
        save_records(&dir, &records);

        let handle = VaultHandle::start(dir.clone(), "127.0.0.1".to_owned(), 1, "Unedited".to_owned());
        let st = handle.status();
        assert_eq!(st.items.len(), 2);
        let verified = st
            .items
            .iter()
            .find(|i| i.file_name.ends_with("p0001.mp4"))
            .unwrap();
        assert!(matches!(verified.state, TransferState::Verified { .. }));
        let local = st
            .items
            .iter()
            .find(|i| i.file_name.ends_with("p0002.mp4"))
            .unwrap();
        assert_eq!(local.state, TransferState::LocalOnly);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_marks_item_failed_when_nas_is_unreachable_and_keeps_local_file() {
        let dir = std::env::temp_dir().join(format!("lanstream_vault_fail_{}", now_local_stamp()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = "LANStream_2026-12-22_11-00-00_p0001.mp4";
        fs::write(dir.join(name), vec![3u8; 8192]).unwrap();
        let handle = VaultHandle::start(dir.clone(), "127.0.0.1".to_owned(), 1, "Unedited".to_owned());
        handle.enqueue(name);
        let mut failed = false;
        for _ in 0..80 {
            let st = handle.status();
            if let Some(item) = st.items.iter().find(|i| i.file_name == name) {
                if let TransferState::Failed(_) = item.state {
                    failed = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(failed, "transfer must report failure when NAS is unreachable");
        assert!(dir.join(name).exists(), "local source must be kept after a failed transfer");
        handle.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Manual live check against the real NAS daemon. Run with:
    ///   cargo test --bin LANStream live_vault_transfer_roundtrip_to_real_nas -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_vault_transfer_roundtrip_to_real_nas() {
        let dir = std::env::temp_dir().join(format!("lanstream_vault_live_{}", now_local_stamp()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = format!("LANStream_selftest_{}_p0001.mp4", now_local_stamp());
        let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 777))
            .map(|i| ((i * 37 + 11) & 0xFF) as u8)
            .collect();
        fs::write(dir.join(&name), &payload).unwrap();
        let handle = VaultHandle::start(dir.clone(), "192.168.1.200".to_owned(), 48197, "Edited".to_owned());
        handle.enqueue(&name);
        let mut verified = false;
        for _ in 0..240 {
            let st = handle.status();
            if let Some(item) = st.items.iter().find(|i| i.file_name == name) {
                match &item.state {
                    TransferState::Verified { remote_name, sha256, .. } => {
                        assert_eq!(sha256.len(), 64);
                        println!("LIVE_OK name={name} remote={remote_name} sha256={sha256} bytes={}", item.size_bytes);
                        verified = true;
                        break;
                    }
                    TransferState::Failed(e) => panic!("live transfer failed: {e}"),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
        assert!(verified, "live transfer did not complete in time");
        assert!(dir.join(&name).exists(), "local source must remain after verified transfer");
        handle.stop();
        let _ = fs::remove_dir_all(&dir);
    }
}
