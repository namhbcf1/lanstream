use crate::discovery::now_epoch_ms;
use crate::win_native::winhttp_https_post_json;
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

pub const CLOUD_INGEST_URL: &str = "https://lanstream-logs.bangachieu2.workers.dev/api/ingest";

const TIKTOK_CRASH_MSG: &str = "TikTok LIVE Studio vừa bị treo MediaSDK_Server (0x887A0005 GPU Reset). Hãy bấm Reload trên khung cảnh TikTok.";
const RENDERER_CRASH_GRACE_SECS: i64 = 15;
const MAX_JSONL_INITIAL_TAIL: u64 = 32 * 1024;
const MAX_JSONL_READ_CHUNK: usize = 128 * 1024;
const MAX_TIKTOK_TAIL_BYTES: usize = 64 * 1024;
const MAX_BATCH_EVENTS: usize = 80;

#[derive(Clone, Serialize, Default)]
pub struct HostStatusSnapshot {
    pub host: String,
    pub role: String,
    pub app_version: String,
    pub vcam_registered: bool,
    pub shm_active: bool,
    pub shm_fps: u32,
    pub shm_width: u32,
    pub shm_height: u32,
    pub gpu: String,
    pub host_issue: Option<String>,
    /// Error currently shown/known by the app when the snapshot was taken.
    /// Omitted from the JSON entirely when there is no error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone, Serialize, Debug)]
pub struct PendingDiagEvent {
    pub ts_ms: u64,
    pub source: String,
    pub host_process: String,
    pub level: String,
    pub event: String,
    pub message: String,
    pub details: Value,
}

#[derive(Serialize)]
struct IngestPayload<'a> {
    host: &'a str,
    role: &'a str,
    app_version: &'a str,
    status: &'a HostStatusSnapshot,
    events: &'a [PendingDiagEvent],
}

pub fn tiktok_logs_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| {
        PathBuf::from(p)
            .join("TikTok LIVE Studio")
            .join("logs")
    })
}

pub fn detect_external_host_issue() -> Option<String> {
    let dir = tiktok_logs_dir()?;
    detect_external_host_issue_in_dir(&dir)
}

pub fn detect_external_host_issue_in_dir(logs_dir: &Path) -> Option<String> {
    if !logs_dir.is_dir() {
        return None;
    }
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(12 * 3600))?;

    let newest_sdk = find_newest_matching_log(logs_dir, "-server_sdkv2.txt", cutoff);
    let mut sdk_start_epoch: Option<i64> = None;

    if let Some(ref sdk_log) = newest_sdk {
        if let Some(name) = sdk_log.file_name().and_then(|s| s.to_str()) {
            sdk_start_epoch = parse_sdk_log_start_epoch(name);
        }
        if let Some(tail) = read_file_tail_lossy(sdk_log, MAX_TIKTOK_TAIL_BYTES) {
            if tail.contains("0x887A0005")
                || tail.contains("DXGI_ERROR_DEVICE_REMOVED")
                || tail.contains("CreateTexture2D failed")
                || tail.contains("0x887A0020")
            {
                return Some(TIKTOK_CRASH_MSG.to_owned());
            }
        }
    }

    if let Some(renderer_log) = find_newest_matching_log(logs_dir, "LS-renderer.", cutoff) {
        if let Some(tail) = read_file_tail_lossy(&renderer_log, MAX_TIKTOK_TAIL_BYTES) {
            if let Some(crash_epoch) = latest_renderer_crash_epoch(&tail) {
                match sdk_start_epoch {
                    Some(start_ep) if crash_epoch <= start_ep + RENDERER_CRASH_GRACE_SECS => {
                        // Crash belongs to an older MediaSDK_Server session that already restarted
                        // cleanly into `newest_sdk` with zero DXGI errors.
                    }
                    _ => return Some(TIKTOK_CRASH_MSG.to_owned()),
                }
            } else if sdk_start_epoch.is_none() && tail.contains("media sdk crash") {
                return Some(TIKTOK_CRASH_MSG.to_owned());
            }
        }
    }

    None
}

fn civil_to_epoch_secs(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let d = day as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + (hour as i64) * 3_600 + (min as i64) * 60 + (sec as i64))
}

fn parse_stamp_19(s: &str, sep: u8, time_sep: u8) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || b[10] != sep || b[13] != time_sep || b[16] != time_sep {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let min: u32 = s[14..16].parse().ok()?;
    let sec: u32 = s[17..19].parse().ok()?;
    civil_to_epoch_secs(year, month, day, hour, min, sec)
}

fn parse_sdk_log_start_epoch(file_name: &str) -> Option<i64> {
    let idx = file_name.find("-server_sdkv2.txt")?;
    if idx < 19 {
        return None;
    }
    parse_stamp_19(&file_name[idx - 19..idx], b'_', b'_')
}

fn latest_renderer_crash_epoch(tail: &str) -> Option<i64> {
    for line in tail.lines().rev() {
        if !line.contains("media sdk crash") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(ep) = parse_stamp_19(rest, b'T', b':') {
                return Some(ep);
            }
        }
    }
    None
}

fn find_newest_matching_log(dir: &Path, needle: &str, cutoff: SystemTime) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.contains(needle) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff {
            continue;
        }
        match &best {
            Some((prev_t, _)) if *prev_t >= modified => {}
            _ => best = Some((modified, path)),
        }
    }
    best.map(|(_, p)| p)
}

fn read_file_tail_lossy(path: &Path, max_bytes: usize) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes as u64);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn parse_diag_jsonl_line(line: &str) -> Option<PendingDiagEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let obj = val.as_object()?;
    let ts_ms = obj
        .get("ts_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(now_epoch_ms);
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("lanstream_shm")
        .to_owned();
    let host_process = obj
        .get("host_process")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown.exe")
        .to_owned();
    let level = obj
        .get("level")
        .and_then(|v| v.as_str())
        .unwrap_or("INFO")
        .to_owned();
    let event = obj
        .get("event")
        .and_then(|v| v.as_str())
        .unwrap_or("Event")
        .to_owned();
    let message = obj
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let mut details = obj.get("details").cloned().unwrap_or_else(|| json!({}));
    if let Some(pid) = obj.get("pid").and_then(|v| v.as_u64()) {
        if let Some(d_obj) = details.as_object_mut() {
            d_obj.entry("pid").or_insert_with(|| json!(pid));
        }
    }

    Some(PendingDiagEvent {
        ts_ms,
        source,
        host_process,
        level,
        event,
        message,
        details,
    })
}

fn read_jsonl_tail_incremental(
    path: &Path,
    offset: &mut u64,
    initialized: &mut bool,
) -> Vec<PendingDiagEvent> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = f.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();

    if !*initialized {
        *initialized = true;
        if file_len > MAX_JSONL_INITIAL_TAIL {
            *offset = file_len - MAX_JSONL_INITIAL_TAIL;
            if f.seek(SeekFrom::Start(*offset)).is_ok() {
                let mut skip_buf = [0u8; 4096];
                if let Ok(n) = f.read(&mut skip_buf) {
                    if let Some(nl) = skip_buf[..n].iter().position(|&b| b == b'\n') {
                        *offset += (nl + 1) as u64;
                    }
                }
            }
        } else {
            *offset = 0;
        }
    } else if file_len < *offset {
        *offset = 0;
    }

    if file_len <= *offset {
        return Vec::new();
    }
    if f.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }

    let to_read = ((file_len - *offset) as usize).min(MAX_JSONL_READ_CHUNK);
    let mut buf = vec![0u8; to_read];
    let Ok(n) = f.read(&mut buf) else {
        return Vec::new();
    };
    buf.truncate(n);

    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    *offset += (last_nl + 1) as u64;

    let text = String::from_utf8_lossy(&buf[..=last_nl]);
    text.lines().filter_map(parse_diag_jsonl_line).collect()
}

fn post_ingest_batches(
    status: &HostStatusSnapshot,
    events: &[PendingDiagEvent],
) -> Result<usize, String> {
    if events.is_empty() {
        let payload = IngestPayload {
            host: &status.host,
            role: &status.role,
            app_version: &status.app_version,
            status,
            events: &[],
        };
        let body = serde_json::to_string(&payload).map_err(|e| format!("JSON lỗi: {e}"))?;
        let (code, resp) = winhttp_https_post_json(CLOUD_INGEST_URL, &body, 8000)?;
        if !(200..300).contains(&code) {
            return Err(format!("HTTP {code}: {resp}"));
        }
        return Ok(0);
    }

    let mut sent = 0usize;
    for chunk in events.chunks(MAX_BATCH_EVENTS) {
        let payload = IngestPayload {
            host: &status.host,
            role: &status.role,
            app_version: &status.app_version,
            status,
            events: chunk,
        };
        let body = serde_json::to_string(&payload).map_err(|e| format!("JSON lỗi: {e}"))?;
        let (code, resp) = winhttp_https_post_json(CLOUD_INGEST_URL, &body, 8000)?;
        if !(200..300).contains(&code) {
            return Err(format!("HTTP {code}: {resp}"));
        }
        sent += chunk.len();
    }
    Ok(sent)
}

pub fn send_snapshot_sync(
    mut status: HostStatusSnapshot,
    mut extra_events: Vec<PendingDiagEvent>,
) -> Result<usize, String> {
    if status.host_issue.is_none() {
        status.host_issue = detect_external_host_issue();
    }
    if let Some(ref issue) = status.host_issue {
        extra_events.push(PendingDiagEvent {
            ts_ms: now_epoch_ms(),
            source: "tiktok_host".to_owned(),
            host_process: "MediaSDK_Server.exe".to_owned(),
            level: "ERROR".to_owned(),
            event: "TikTokMediaSdkCrash".to_owned(),
            message: issue.clone(),
            details: json!({
                "gpu": status.gpu,
                "vcam_registered": status.vcam_registered
            }),
        });
    }

    let jsonl_path = lanstream_shm::diag_events_file_path();
    let mut offset = 0u64;
    let mut initialized = false;
    let mut from_jsonl = read_jsonl_tail_incremental(&jsonl_path, &mut offset, &mut initialized);
    if from_jsonl.len() > 60 {
        let drop_n = from_jsonl.len() - 60;
        from_jsonl.drain(0..drop_n);
    }
    extra_events.extend(from_jsonl);

    post_ingest_batches(&status, &extra_events)
}

/// Name of the explicit diagnostic event attached to every "Báo lỗi" report.
pub const REPORT_EVENT_NAME: &str = "ReportButton";
/// Message used when the user reports with no known app error.
pub const REPORT_IDLE_MESSAGE: &str = "Người dùng gửi báo cáo";
pub const REPORT_SENDING_MESSAGE: &str = "Đang gửi báo lỗi...";
pub const REPORT_SUCCESS_MESSAGE: &str = "Đã gửi báo lỗi lên Cloudflare.";

/// Builds the explicit diagnostic event for the "Báo lỗi" (report error) button.
/// When the app knows a current error it is sent as an ERROR event with that
/// message; otherwise an INFO event is sent so the report still shows up in the
/// cloud log. `details` is extended with the role and the report trigger.
pub fn build_user_report_event(
    role: &str,
    last_error: Option<&str>,
    mut details: Value,
) -> PendingDiagEvent {
    if !details.is_object() {
        details = json!({});
    }
    if let Some(obj) = details.as_object_mut() {
        obj.insert("role".to_owned(), json!(role));
        obj.entry("trigger".to_owned())
            .or_insert_with(|| json!("report_button"));
    }
    let err = last_error.map(str::trim).filter(|s| !s.is_empty());
    PendingDiagEvent {
        ts_ms: now_epoch_ms(),
        source: "lanstream_app".to_owned(),
        host_process: "LANStream.exe".to_owned(),
        level: if err.is_some() { "ERROR" } else { "INFO" }.to_owned(),
        event: REPORT_EVENT_NAME.to_owned(),
        message: err.unwrap_or(REPORT_IDLE_MESSAGE).to_owned(),
        details,
    }
}

/// User-facing message for a failed "Báo lỗi" report.
pub fn report_failure_message(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() {
        "Gửi báo lỗi thất bại.".to_owned()
    } else {
        format!("Gửi báo lỗi thất bại: {reason}")
    }
}

enum TelemetryCmd {
    UpdateStatus(HostStatusSnapshot),
    Event(PendingDiagEvent),
    ReportNow {
        status: HostStatusSnapshot,
        event: PendingDiagEvent,
        reply: Sender<Result<usize, String>>,
    },
    Stop,
}

/// Immediately posts the worker's in-memory queue together with the user's
/// report `event` (and any freshly written diag JSONL events) using the fresh
/// `status`. Answers on `reply`; returns `true` when the queue was delivered
/// and cleared.
fn post_user_report_now(
    status: &mut HostStatusSnapshot,
    queue: &mut Vec<PendingDiagEvent>,
    event: PendingDiagEvent,
    jsonl_path: &Path,
    jsonl_offset: &mut u64,
    jsonl_init: &mut bool,
    last_issue: &Option<String>,
    reply: Sender<Result<usize, String>>,
) -> bool {
    if status.host_issue.is_none() {
        status.host_issue = last_issue.clone();
    }
    if queue.len() >= 400 {
        queue.remove(0);
    }
    queue.push(event);
    let tail = read_jsonl_tail_incremental(jsonl_path, jsonl_offset, jsonl_init);
    for ev in tail {
        if queue.len() < 400 {
            queue.push(ev);
        }
    }
    let result = post_ingest_batches(status, queue);
    let sent = result.is_ok();
    if sent {
        queue.clear();
    }
    let _ = reply.send(result);
    sent
}

pub struct TelemetryClient {
    tx: Sender<TelemetryCmd>,
    join: Option<JoinHandle<()>>,
}

impl TelemetryClient {
    pub fn start<F>(initial_status: HostStatusSnapshot, on_host_issue: F) -> Self
    where
        F: Fn(Option<String>) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<TelemetryCmd>();
        let join = thread::spawn(move || {
            let mut status = initial_status;
            let mut queue: Vec<PendingDiagEvent> = Vec::new();
            let jsonl_path = lanstream_shm::diag_events_file_path();
            let mut jsonl_offset = 0u64;
            let mut jsonl_init = false;
            let mut last_flush_ms = now_epoch_ms();
            let mut last_hb_ms = 0u64;
            let mut last_issue_poll_ms = 0u64;
            let mut last_issue: Option<String> = None;

            loop {
                match rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(TelemetryCmd::UpdateStatus(st)) => {
                        status = st;
                        if status.host_issue.is_none() {
                            status.host_issue = last_issue.clone();
                        }
                    }
                    Ok(TelemetryCmd::Event(ev)) => {
                        if queue.len() < 400 {
                            queue.push(ev);
                        }
                    }
                    Ok(TelemetryCmd::ReportNow { status: st, event, reply }) => {
                        status = st;
                        if post_user_report_now(
                            &mut status,
                            &mut queue,
                            event,
                            &jsonl_path,
                            &mut jsonl_offset,
                            &mut jsonl_init,
                            &last_issue,
                            reply,
                        ) {
                            let now = now_epoch_ms();
                            last_hb_ms = now;
                            last_flush_ms = now;
                        }
                    }
                    Ok(TelemetryCmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }

                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        TelemetryCmd::UpdateStatus(st) => {
                            status = st;
                            if status.host_issue.is_none() {
                                status.host_issue = last_issue.clone();
                            }
                        }
                        TelemetryCmd::Event(ev) => {
                            if queue.len() < 400 {
                                queue.push(ev);
                            }
                        }
                        TelemetryCmd::ReportNow { status: st, event, reply } => {
                            status = st;
                            if post_user_report_now(
                                &mut status,
                                &mut queue,
                                event,
                                &jsonl_path,
                                &mut jsonl_offset,
                                &mut jsonl_init,
                                &last_issue,
                                reply,
                            ) {
                                let now = now_epoch_ms();
                                last_hb_ms = now;
                                last_flush_ms = now;
                            }
                        }
                        TelemetryCmd::Stop => return,
                    }
                }

                let now = now_epoch_ms();
                if now.saturating_sub(last_issue_poll_ms) >= 10_000 {
                    last_issue_poll_ms = now;
                    let found = detect_external_host_issue();
                    if found != last_issue {
                        last_issue = found.clone();
                        status.host_issue = last_issue.clone();
                        on_host_issue(last_issue.clone());
                        if let Some(ref issue) = last_issue {
                            queue.push(PendingDiagEvent {
                                ts_ms: now,
                                source: "tiktok_host".to_owned(),
                                host_process: "MediaSDK_Server.exe".to_owned(),
                                level: "ERROR".to_owned(),
                                event: "TikTokMediaSdkCrash".to_owned(),
                                message: issue.clone(),
                                details: json!({
                                    "gpu": status.gpu,
                                    "vcam_registered": status.vcam_registered
                                }),
                            });
                        }
                    }
                }

                let tail = read_jsonl_tail_incremental(
                    &jsonl_path,
                    &mut jsonl_offset,
                    &mut jsonl_init,
                );
                for ev in tail {
                    if queue.len() < 400 {
                        queue.push(ev);
                    }
                }

                let need_event_flush =
                    queue.len() >= 20 || (!queue.is_empty() && now.saturating_sub(last_flush_ms) >= 6000);
                let need_heartbeat = now.saturating_sub(last_hb_ms) >= 25_000;

                if need_event_flush || need_heartbeat {
                    if post_ingest_batches(&status, &queue).is_ok() {
                        queue.clear();
                        last_hb_ms = now;
                    }
                    last_flush_ms = now;
                }
            }
        });

        Self {
            tx,
            join: Some(join),
        }
    }

    pub fn update_status(&self, status: HostStatusSnapshot) {
        let _ = self.tx.send(TelemetryCmd::UpdateStatus(status));
    }

    pub fn record_event(
        &self,
        level: &str,
        source: &str,
        event: &str,
        message: &str,
        details: Value,
    ) {
        let _ = self.tx.send(TelemetryCmd::Event(PendingDiagEvent {
            ts_ms: now_epoch_ms(),
            source: source.to_owned(),
            host_process: "LANStream.exe".to_owned(),
            level: level.to_owned(),
            event: event.to_owned(),
            message: message.to_owned(),
            details,
        }));
    }

    /// Queues a user-triggered "Báo lỗi" report. The worker immediately posts
    /// its queued events together with `event` and the fresh `status`, instead
    /// of waiting for the next periodic flush, and sends the outcome on `reply`.
    /// Returns `false` when the worker is gone (caller should fall back to
    /// `send_snapshot_sync`).
    pub fn report_now(
        &self,
        status: HostStatusSnapshot,
        event: PendingDiagEvent,
        reply: Sender<Result<usize, String>>,
    ) -> bool {
        self.tx
            .send(TelemetryCmd::ReportNow {
                status,
                event,
                reply,
            })
            .is_ok()
    }
}

impl Drop for TelemetryClient {
    fn drop(&mut self) {
        let _ = self.tx.send(TelemetryCmd::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tiktok_mediasdk_dxgi_device_removed_crash() {
        let dir = std::env::temp_dir().join(format!("lanstream_tt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let log_file = dir.join("1.42.0-2026-12-15-server_sdkv2.txt");
        std::fs::write(
            &log_file,
            "[18:04:45.970] [error] CreateTexture2D failed: 0x887A0005 (DXGI_ERROR_DEVICE_REMOVED)\n",
        )
        .unwrap();

        let detected = detect_external_host_issue_in_dir(&dir);
        assert!(detected.is_some());
        assert!(detected.unwrap().contains("0x887A0005"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_stale_renderer_crash_after_healthy_mediasdk_restart() {
        let dir = std::env::temp_dir().join(format!("lanstream_tt_stale_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let sdk_ok = dir.join("1.42.4-2026-12-19_22_41_14-server_sdkv2.txt");
        std::fs::write(&sdk_ok, "[22:41:18] [info] recv cnts:1726, decode cnts:1726\n").unwrap();

        let renderer = dir.join("LS-renderer.2026-12-19.log");
        std::fs::write(
            &renderer,
            "[2026-12-19T22:41:20.294] [INFO] renderer - [castmate] ,media sdk crash\n",
        )
        .unwrap();
        assert_eq!(detect_external_host_issue_in_dir(&dir), None);

        std::fs::write(
            &renderer,
            "[2026-12-19T22:41:20.294] [INFO] renderer - [castmate] ,media sdk crash\n\
             [2026-12-19T22:45:01.000] [INFO] renderer - [castmate] ,media sdk crash\n",
        )
        .unwrap();
        assert!(detect_external_host_issue_in_dir(&dir).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_cross_process_jsonl_diag_line() {
        let line = r#"{"ts_ms":1797334000000,"pid":1234,"source":"lanstream_vcam64","host_process":"dshow_server.exe","level":"ERROR","event":"VCamConnectFailed","message":"No match","details":{"hr":"0x80040217"}}"#;
        let ev = parse_diag_jsonl_line(line).expect("should parse jsonl");
        assert_eq!(ev.ts_ms, 1797334000000);
        assert_eq!(ev.source, "lanstream_vcam64");
        assert_eq!(ev.host_process, "dshow_server.exe");
        assert_eq!(ev.level, "ERROR");
        assert_eq!(ev.event, "VCamConnectFailed");
        assert_eq!(ev.details["hr"], "0x80040217");
        assert_eq!(ev.details["pid"], 1234);
    }

    #[test]
    fn user_report_event_uses_current_error_when_present() {
        let ev = build_user_report_event(
            "receiver",
            Some("  Không kết nối được Máy 1  "),
            json!({ "banner_visible": true }),
        );
        assert_eq!(ev.event, "ReportButton");
        assert_eq!(ev.level, "ERROR");
        assert_eq!(ev.message, "Không kết nối được Máy 1");
        assert_eq!(ev.source, "lanstream_app");
        assert_eq!(ev.host_process, "LANStream.exe");
        assert_eq!(ev.details["role"], "receiver");
        assert_eq!(ev.details["trigger"], "report_button");
        assert_eq!(ev.details["banner_visible"], true);
        assert!(ev.ts_ms > 1_700_000_000_000);
    }

    #[test]
    fn user_report_event_is_info_when_no_error_is_known() {
        for empty in [None, Some(""), Some("   ")] {
            let ev = build_user_report_event("sender", empty, json!(null));
            assert_eq!(ev.event, "ReportButton");
            assert_eq!(ev.level, "INFO");
            assert_eq!(ev.message, "Người dùng gửi báo cáo");
            assert_eq!(ev.details["role"], "sender");
            assert_eq!(ev.details["trigger"], "report_button");
        }
    }

    #[test]
    fn report_messages_match_user_facing_wording() {
        assert_eq!(REPORT_SENDING_MESSAGE, "Đang gửi báo lỗi...");
        assert_eq!(REPORT_SUCCESS_MESSAGE, "Đã gửi báo lỗi lên Cloudflare.");
        assert_eq!(
            report_failure_message("HTTP 500: boom"),
            "Gửi báo lỗi thất bại: HTTP 500: boom"
        );
        assert_eq!(report_failure_message("  "), "Gửi báo lỗi thất bại.");
    }

    #[test]
    fn snapshot_status_carries_last_error_only_when_known() {
        let mut status = HostStatusSnapshot {
            host: "MAY-1".to_owned(),
            role: "sender".to_owned(),
            app_version: "2.0.1".to_owned(),
            ..Default::default()
        };
        let clean = serde_json::to_value(&status).unwrap();
        assert!(clean.get("last_error").is_none());

        status.last_error = Some("Mất kết nối tới Máy 1".to_owned());
        let with_err = serde_json::to_value(&status).unwrap();
        assert_eq!(with_err["last_error"], "Mất kết nối tới Máy 1");
        assert_eq!(with_err["host"], "MAY-1");
        assert_eq!(with_err["role"], "sender");
        assert_eq!(with_err["app_version"], "2.0.1");
    }

    #[test]
    fn report_payload_keeps_worker_schema_shape() {
        let status = HostStatusSnapshot {
            host: "MAY-1".to_owned(),
            role: "receiver".to_owned(),
            app_version: "2.0.1".to_owned(),
            last_error: Some("Lỗi ghi hình".to_owned()),
            ..Default::default()
        };
        let ev = build_user_report_event(
            &status.role,
            status.last_error.as_deref(),
            json!({ "trigger": "report_button" }),
        );
        let payload = IngestPayload {
            host: &status.host,
            role: &status.role,
            app_version: &status.app_version,
            status: &status,
            events: std::slice::from_ref(&ev),
        };
        let body = serde_json::to_value(&payload).unwrap();
        assert_eq!(body["host"], "MAY-1");
        assert_eq!(body["role"], "receiver");
        assert_eq!(body["app_version"], "2.0.1");
        assert_eq!(body["status"]["last_error"], "Lỗi ghi hình");
        assert_eq!(body["events"][0]["event"], "ReportButton");
        assert_eq!(body["events"][0]["level"], "ERROR");
        assert_eq!(body["events"][0]["message"], "Lỗi ghi hình");
        assert_eq!(body["events"][0]["source"], "lanstream_app");
        assert_eq!(body["events"][0]["host_process"], "LANStream.exe");
        assert_eq!(body["events"][0]["details"]["trigger"], "report_button");
    }
}
