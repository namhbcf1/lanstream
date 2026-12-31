//! Receiver-side FFmpeg decoder for the certificate-free direct video channel.
//!
//! The direct client receives H.264/H.265 Annex-B access units over TCP 48300. We pipe
//! them into an FFmpeg subprocess which decodes to raw yuv420p frames on stdout, then
//! write each frame into the profile's Video_v1 shared-memory ring (the same ring the
//! virtual capture card / TP Farm studio reads).

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::direct::VideoAu;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn resolve_ffmpeg_exe(app_exe: &Path) -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::var("LANSTREAM_FFMPEG") {
        let p = std::path::PathBuf::from(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(dir) = app_exe.parent() {
        candidates.push(dir.join("ffmpeg").join("ffmpeg.exe"));
        candidates.push(dir.join("vendor").join("ffmpeg").join("ffmpeg.exe"));
        if let Some(root) = dir.parent() {
            candidates.push(root.join("ffmpeg").join("ffmpeg.exe"));
            candidates.push(root.join("target").join("ffmpeg").join("ffmpeg.exe"));
        }
        for anc in dir.ancestors().take(6) {
            candidates.push(anc.join("ffmpeg").join("ffmpeg.exe"));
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

pub struct DirectDecoder {
    child: Child,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    running: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    frames: Arc<AtomicU64>,
}

impl DirectDecoder {
    pub fn start(
        ffmpeg_exe: &Path,
        codec: &str,
        width: u32,
        height: u32,
        fps: u32,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        if !ffmpeg_exe.exists() {
            return Err(format!(
                "Không tìm thấy FFmpeg để giải mã video trực tiếp: {}",
                ffmpeg_exe.display()
            ));
        }
        let input_fmt = if codec == "hevc" { "hevc" } else { "h264" };
        let args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-fflags".into(),
            "nobuffer".into(),
            "-flags".into(),
            "low_delay".into(),
            "-probesize".into(),
            "32".into(),
            "-analyzeduration".into(),
            "0".into(),
            "-f".into(),
            input_fmt.into(),
            "-i".into(),
            "pipe:0".into(),
            "-an".into(),
            "-sn".into(),
            "-dn".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-f".into(),
            "rawvideo".into(),
            "pipe:1".into(),
        ];
        let mut child = Command::new(ffmpeg_exe)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Không chạy được FFmpeg giải mã: {e}"))?;
        let stdin = child.stdin.take().ok_or_else(|| "FFmpeg thiếu stdin".to_owned())?;
        let stdout = child.stdout.take().ok_or_else(|| "FFmpeg thiếu stdout".to_owned())?;
        let running = Arc::new(AtomicBool::new(true));
        let frames = Arc::new(AtomicU64::new(0));
        let run_flag = Arc::clone(&running);
        let frames_t = Arc::clone(&frames);
        let log = Arc::clone(&on_log);
        let reader = thread::Builder::new()
            .name("lanstream-direct-decode".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode_loop(stdout, width, height, fps, run_flag, frames_t, log);
                }));
            })
            .ok();
        Ok(Self {
            child,
            stdin: Arc::new(Mutex::new(Some(stdin))),
            running,
            reader,
            frames,
        })
    }

    /// Feeds one Annex-B access unit into FFmpeg's stdin.
    pub fn feed(&self, au: &VideoAu) {
        if au.data.is_empty() || !self.running.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = match self.stdin.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(stdin) = guard.as_mut() {
            if stdin.write_all(&au.data).is_err() {
                *guard = None;
            }
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Ok(mut g) = self.stdin.lock() {
            *g = None;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DirectDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn decode_loop(
    stdout: impl Read + Send + 'static,
    width: u32,
    height: u32,
    fps: u32,
    running: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let writer = match lanstream_shm::ShmVideoWriter::open_default() {
        Ok(w) => w,
        Err(e) => {
            on_log(format!("Không mở được Video_v1 SHM cho video trực tiếp: {e}"));
            return;
        }
    };
    let frame_bytes = (width as usize) * (height as usize) * 3 / 2;
    let mut buf = vec![0u8; frame_bytes];
    let mut reader = stdout;
    let mut announced = false;
    loop {
        if !running.load(Ordering::Relaxed) {
            break;
        }
        match read_exact(&mut reader, &mut buf, &running) {
            Ok(true) => {}
            _ => break,
        }
        let y = &buf[..(width as usize) * (height as usize)];
        let uv = &buf[(width as usize) * (height as usize)..];
        let ok = unsafe {
            writer.write_nv12_planes(
                width,
                height,
                fps,
                y.as_ptr(),
                width as usize,
                uv.as_ptr(),
                width as usize,
            )
        };
        if ok {
            frames.fetch_add(1, Ordering::Relaxed);
            if !announced {
                announced = true;
                on_log(format!(
                    "Video trực tiếp đã giải mã: {}x{}@{} (từ ffmpeg → Video_v1)",
                    width, height, fps
                ));
            }
        }
    }
    writer.mark_stopped();
}

fn read_exact(r: &mut impl Read, buf: &mut [u8], running: &AtomicBool) -> std::io::Result<bool> {
    let mut off = 0usize;
    while off < buf.len() {
        if !running.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match r.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}
