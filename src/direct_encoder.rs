//! Sender-side FFmpeg capture/encode feeding the certificate-free direct video server.
//!
//! FFmpeg captures the Windows desktop (gdigrab), scales/encodes to H.264 Annex-B
//! (hardware first: NVENC -> AMF -> QSV -> libx264) and writes to stdout. We split the
//! byte stream on Annex-B start codes and publish one access unit per frame to
//! direct::DirectServer.

use std::io::{BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::direct::{DirectPublisher, VideoAu};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Encoder profile selected for the sender.
#[derive(Clone, Debug)]
pub struct DirectEncoderOpts {
    pub ffmpeg_exe: std::path::PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: &'static str, // "h264" | "hevc"
}

/// Resolves ffmpeg.exe from the LANStream install layout.
pub fn resolve_ffmpeg_exe(app_exe: &Path) -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::var("LANSTREAM_FFMPEG") {
        let p = std::path::PathBuf::from(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(dir) = app_exe.parent() {
        candidates.push(dir.join("ffmpeg").join("ffmpeg.exe"));
        candidates.push(dir.join("vendor").join("ffmpeg").join("ffmpeg.exe"));
        if let Some(root) = dir.parent() {
            candidates.push(root.join("ffmpeg").join("ffmpeg.exe"));
            candidates.push(root.join("target").join("ffmpeg").join("ffmpeg.exe"));
        }
        for anc in dir.ancestors().take(6) {
            candidates.push(anc.join("ffmpeg").join("ffmpeg.exe"));
            candidates.push(anc.join("vendor").join("ffmpeg").join("ffmpeg.exe"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors().take(4) {
            candidates.push(anc.join("ffmpeg").join("ffmpeg.exe"));
            candidates.push(anc.join("target").join("ffmpeg").join("ffmpeg.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub struct DirectEncoder {
    child: Child,
    running: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl DirectEncoder {
    pub fn start_with_publisher(
        opts: &DirectEncoderOpts,
        server: DirectPublisher,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        if !opts.ffmpeg_exe.exists() {
            return Err(format!(
                "Không tìm thấy FFmpeg để phát hình trực tiếp: {}",
                opts.ffmpeg_exe.display()
            ));
        }
        let base: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            opts.fps.to_string(),
            "-draw_mouse".into(),
            "1".into(),
            "-i".into(),
            "desktop".into(),
            "-vf".into(),
            format!("scale={}:{}:flags=bicubic", opts.width, opts.height),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-g".into(),
            (opts.fps * 2).to_string(),
            "-keyint_min".into(),
            (opts.fps * 2).to_string(),
            "-bf".into(),
            "0".into(),
            "-f".into(),
            "h264".into(),
            "pipe:1".into(),
        ];
        let candidates: &[&str] = if opts.codec == "hevc" {
            &["hevc_nvenc", "hevc_amf", "hevc_qsv", "libx265"]
        } else {
            &["h264_nvenc", "h264_amf", "h264_qsv", "libx264"]
        };
        let mut last_err = String::new();
        for enc in candidates {
            // Encoder options are OUTPUT options: they must come after the input (`-i desktop`)
            // and before the output (`pipe:1`). base ends with ["-f", "h264", "pipe:1"].
            let mut args: Vec<String> = base[..base.len() - 3].to_vec();
            args.push("-c:v".into());
            args.push(enc.to_string());
            if enc.ends_with("nvenc") {
                args.extend([
                    "-preset".into(), "p1".into(),
                    "-tune".into(), "ll".into(),
                    "-rc".into(), "cbr".into(),
                    "-b:v".into(), format!("{}k", opts.bitrate_kbps),
                    "-maxrate".into(), format!("{}k", opts.bitrate_kbps),
                    "-bufsize".into(), format!("{}k", opts.bitrate_kbps / 2),
                ]);
            } else if enc.ends_with("amf") {
                args.extend([
                    "-quality".into(), "speed".into(),
                    "-rc".into(), "cbr".into(),
                    "-b:v".into(), format!("{}k", opts.bitrate_kbps),
                ]);
            } else if *enc == "libx264" {
                args.extend([
                    "-preset".into(), "ultrafast".into(),
                    "-tune".into(), "zerolatency".into(),
                    "-b:v".into(), format!("{}k", opts.bitrate_kbps),
                ]);
            }
            args.extend(["-f".into(), "h264".into(), "pipe:1".into()]);
            match Command::new(&opts.ffmpeg_exe)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(mut child) => {
                    let stdout = match child.stdout.take() {
                        Some(s) => s,
                        None => {
                            let _ = child.kill();
                            last_err = "FFmpeg không cung cấp stdout".to_owned();
                            continue;
                        }
                    };
                    on_log(format!(
                        "Kênh video trực tiếp: FFmpeg {}x{}@{} {} kbps ({}) -> TCP {}",
                        opts.width, opts.height, opts.fps, opts.bitrate_kbps, enc,
                        crate::transport::DIRECT_STREAM_PORT
                    ));
                    let running = Arc::new(AtomicBool::new(true));
                    let run_flag = Arc::clone(&running);
                    let log_tx = Arc::clone(&on_log);
                    let opts_owned = opts.clone();
                    let reader = thread::Builder::new()
                        .name("lanstream-direct-au".to_owned())
                        .spawn(move || {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                read_annexb_aus(stdout, server, run_flag, opts_owned, log_tx);
                            }));
                        })
                        .ok();
                    return Ok(Self { child, running, reader });
                }
                Err(e) => {
                    last_err = format!("Không chạy được FFmpeg ({}): {e}", enc);
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("lanstream-direct-enc-err.txt")) {
                        use std::io::Write;
                        let _ = writeln!(f, "{}: {}", enc, last_err);
                    }
                }
            }
        }
        Err(if last_err.is_empty() {
            "Không khởi động được bộ mã hoá video trực tiếp.".to_owned()
        } else {
            last_err
        })
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DirectEncoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct AuState {
    current: Vec<u8>,
    seq: u32,
    announced: bool,
    saw_picture: bool,
}

impl AuState {
    fn new() -> Self {
        Self { current: Vec::with_capacity(512 * 1024), seq: 0, announced: false, saw_picture: false }
    }
    fn emit(&mut self, server: &DirectPublisher, opts: &DirectEncoderOpts, on_log: &dyn Fn(String)) {
        if self.current.is_empty() {
            return;
        }
        let keyframe = contains_idr(&self.current, opts.codec);
        self.seq = self.seq.wrapping_add(1);
        self.saw_picture = false;
        let au = VideoAu {
            seq: self.seq,
            keyframe,
            pts_ms: now_ms(),
            width: opts.width as u16,
            height: opts.height as u16,
            data: std::mem::take(&mut self.current),
            codec: if opts.codec == "hevc" { 2 } else { 1 },
        };
        if !self.announced {
            self.announced = true;
            on_log(format!(
                "Video trực tiếp bắt đầu: {}x{} {} - AU đầu {} B keyframe={}",
                opts.width, opts.height, opts.codec, au.data.len(), keyframe
            ));
        }
        server.publish(au);
    }
}

fn read_annexb_aus(
    stdout: impl Read + Send + 'static,
    server: DirectPublisher,
    running: Arc<AtomicBool>,
    opts: DirectEncoderOpts,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let mut reader = BufReader::new(stdout);
    let mut state = AuState::new();
    let mut nal_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut in_nal = false;
    let mut zero_run = 0usize;
    let mut byte = [0u8; 1];
    let mut last_data = std::time::Instant::now();
    loop {
        if !running.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let b = byte[0];
        if b == 0 {
            zero_run += 1;
            if in_nal {
                nal_buf.push(0);
            }
            continue;
        }
        if b == 1 && zero_run >= 2 {
            if in_nal {
                if nal_buf.len() >= zero_run {
                    nal_buf.truncate(nal_buf.len() - zero_run);
                }
                if let Some(nt) = classify_nal(&nal_buf, opts.codec) {
                    if is_picture_nal(nt, opts.codec) && state.saw_picture {
                        state.emit(&server, &opts, on_log.as_ref());
                    }
                    if is_picture_nal(nt, opts.codec) {
                        state.saw_picture = true;
                    }
                    state.current.extend_from_slice(&[0, 0, 0, 1]);
                    state.current.extend_from_slice(&nal_buf);
                    last_data = std::time::Instant::now();
                }
            }
            nal_buf.clear();
            in_nal = true;
            zero_run = 0;
            continue;
        }
        if in_nal {
            nal_buf.push(b);
        }
        zero_run = 0;
        if in_nal && last_data.elapsed() > Duration::from_millis(500) && state.saw_picture {
            state.emit(&server, &opts, on_log.as_ref());
            last_data = std::time::Instant::now();
        }
    }
    state.emit(&server, &opts, on_log.as_ref());
}

fn classify_nal(nal: &[u8], codec: &str) -> Option<u8> {
    let first = *nal.first()?;
    if codec == "hevc" {
        Some((first >> 1) & 0x3F)
    } else {
        Some(first & 0x1F)
    }
}

fn is_picture_nal(nal_type: u8, codec: &str) -> bool {
    if codec == "hevc" {
        matches!(nal_type, 0..=9 | 16..=21)
    } else {
        matches!(nal_type, 1 | 5)
    }
}

fn contains_idr(au: &[u8], codec: &str) -> bool {
    let mut i = 0usize;
    while i + 4 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if let Some(t) = classify_nal(&au[i + 3..], codec) {
                if is_idr(t, codec) {
                    return true;
                }
            }
            i += 3;
        } else if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && i + 3 < au.len() && au[i + 3] == 1 {
            if let Some(t) = classify_nal(&au[i + 4..], codec) {
                if is_idr(t, codec) {
                    return true;
                }
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    false
}

fn is_idr(nal_type: u8, codec: &str) -> bool {
    if codec == "hevc" {
        matches!(nal_type, 19 | 20 | 21)
    } else {
        nal_type == 5
    }
}
