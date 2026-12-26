use crate::discovery::{
    post_auto_pair, DiscoveredHost, ReceiverScanner, SenderHub, SenderMetadata, LAN_DISCOVERY_PORT,
    LAN_PAIR_PORT,
};
use crate::win_native::{
    spawn_headless_window_cloak, spawn_pair_window_mask, spawn_receiver_window_guard,
    winhttp_local_https, JobGuard, CREATE_NO_WINDOW,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_SUNSHINE_PORT: u16 = 47989;
pub const FALLBACK_SUNSHINE_PORT: u16 = 48189;
pub const LAN_PACKET_SIZE: u16 = 1392;
pub const RECEIVER_FEED_TITLE: &str = "LANStream Feed";

#[derive(Debug, Clone)]
pub struct VendorPaths {
    pub app_exe: PathBuf,
    pub sunshine_exe: PathBuf,
    pub moonlight_exe: PathBuf,
    pub vcam_dll: PathBuf,
    pub tap_dll: PathBuf,
}

pub fn resolve_vendor_paths() -> VendorPaths {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("LANStream.exe"));
    let exe_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));

    let find_any = |rels: &[&str]| -> PathBuf {
        for rel in rels {
            for ancestor in exe_dir.ancestors().take(9) {
                for candidate in [ancestor.join(rel), ancestor.join("resources").join(rel)] {
                    if candidate.exists() {
                        return candidate.canonicalize().unwrap_or(candidate);
                    }
                }
            }
            if let Ok(cwd) = std::env::current_dir() {
                for ancestor in cwd.ancestors().take(4) {
                    let candidate = ancestor.join(rel);
                    if candidate.exists() {
                        return candidate.canonicalize().unwrap_or(candidate);
                    }
                }
            }
        }
        exe_dir.join(rels[0])
    };

    let sunshine_exe = find_any(&[r"vendor\streamer\sunshine.exe"]);
    let moonlight_exe = find_any(&[r"vendor\moonlight\Moonlight.exe"]);
    let vcam_dll = find_any(&[
        "lanstream_vcam64.dll",
        r"target\release\lanstream_vcam64.dll",
        r"target\debug\lanstream_vcam64.dll",
    ]);
    let tap_dll = find_any(&[
        "lanstream_tap.dll",
        r"target\release\lanstream_tap.dll",
        r"target\debug\lanstream_tap.dll",
        r"vendor\moonlight\discord-rpc.dll",
    ]);

    VendorPaths {
        app_exe: exe_path,
        sunshine_exe,
        moonlight_exe,
        vcam_dll,
        tap_dll,
    }
}

pub fn ensure_moonlight_tap_installed(moonlight_exe: &Path, tap_dll: &Path) -> Result<(), String> {
    if !tap_dll.exists() {
        return Ok(());
    }
    let Some(moon_dir) = moonlight_exe.parent() else {
        return Ok(());
    };
    let dst = moon_dir.join("discord-rpc.dll");
    let same = match (fs::read(tap_dll), fs::read(&dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        fs::copy(tap_dll, &dst)
            .map_err(|e| format!("Không đồng bộ được mô-đun bắt khung hình vào Moonlight: {e}"))?;
    }
    Ok(())
}

pub fn get_app_data_dir() -> PathBuf {
    crate::profile::app_data_dir(crate::profile::active_slot())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SunshineConfigOpts {
    pub state_dir: String,
    pub host_name: String,
    pub port: u16,
    pub capture_mode: String,
    pub encoder_mode: String,
    pub has_nvidia: bool,
    pub win_build: u32,
    pub view_only: bool,
    pub output_name: String,
}

pub fn resolve_capture_method(capture_mode: &str, win_build: u32) -> &'static str {
    match capture_mode {
        "ddx" => "ddx",
        "wgc" => "wgc",
        _ => {
            if win_build >= 22621 {
                "wgc"
            } else {
                "ddx"
            }
        }
    }
}

pub fn resolve_encoder_method(encoder_mode: &str, has_nvidia: bool) -> &'static str {
    match encoder_mode {
        "nvenc" => "nvenc",
        "quicksync" => "quicksync",
        "amdvce" => "amdvce",
        "software" => "software",
        _ => {
            if has_nvidia {
                "nvenc"
            } else {
                ""
            }
        }
    }
}

pub fn build_sunshine_config(opts: &SunshineConfigOpts) -> String {
    let dir = opts.state_dir.replace('\\', "/");
    let safe_name: String = opts
        .host_name
        .replace(['\r', '\n', '='], " ")
        .trim()
        .chars()
        .take(64)
        .collect();
    let safe_name = if safe_name.is_empty() {
        "LANStream-PC".to_owned()
    } else {
        safe_name
    };

    let capture = resolve_capture_method(&opts.capture_mode, opts.win_build);
    let encoder = resolve_encoder_method(&opts.encoder_mode, opts.has_nvidia);

    let mut lines = vec![
        format!("sunshine_name = {safe_name}"),
        "address_family = ipv4".to_owned(),
        format!("port = {}", opts.port),
        "system_tray = disabled".to_owned(),
        "notify_pre_releases = disabled".to_owned(),
        "upnp = disabled".to_owned(),
        "origin_web_ui_allowed = pc".to_owned(),
        "install_steam_audio_drivers = disabled".to_owned(),
        "stream_audio = enabled".to_owned(),
        "dd_configuration_option = disabled".to_owned(),
        "dd_resolution_option = disabled".to_owned(),
        "dd_refresh_rate_option = disabled".to_owned(),
        "dd_hdr_option = disabled".to_owned(),
        "lan_encryption_mode = 0".to_owned(),
        "wan_encryption_mode = 0".to_owned(),
        format!("capture = {capture}"),
        "fec_percentage = 10".to_owned(),
        "av1_mode = 0".to_owned(),
        "min_threads = 4".to_owned(),
    ];

    if opts.view_only {
        lines.push("mouse = disabled".to_owned());
        lines.push("keyboard = disabled".to_owned());
        lines.push("controller = disabled".to_owned());
    }

    if encoder == "nvenc" {
        lines.push("encoder = nvenc".to_owned());
        lines.push("nvenc_preset = 1".to_owned());
        lines.push("nvenc_twopass = disabled".to_owned());
        lines.push("nvenc_spatial_aq = disabled".to_owned());
        lines.push("nvenc_realtime_hags = enabled".to_owned());
        lines.push("nvenc_latency_over_power = enabled".to_owned());
        lines.push("nvenc_h264_cavlc = enabled".to_owned());
    } else if !encoder.is_empty() {
        lines.push(format!("encoder = {encoder}"));
    }

    if !opts.output_name.trim().is_empty() {
        lines.push(format!("output_name = {}", opts.output_name.trim()));
    }

    lines.push(format!("file_state = {dir}/engine_state.json"));
    lines.push(format!("credentials_file = {dir}/engine_creds.json"));
    lines.push(format!("pkey = {dir}/engine_pkey.pem"));
    lines.push(format!("cert = {dir}/engine_cert.pem"));
    lines.push(format!("log_path = {dir}/engine.log"));
    lines.push(format!("file_apps = {dir}/apps.json"));
    lines.push(String::new());
    lines.join("\n")
}

#[derive(Serialize, Deserialize)]
struct AuthCreds {
    username: String,
    password: String,
}

fn load_or_create_auth(auth_path: &Path) -> AuthCreds {
    if let Ok(raw) = fs::read_to_string(auth_path) {
        if let Ok(parsed) = serde_json::from_str::<AuthCreds>(&raw) {
            if !parsed.username.is_empty() && !parsed.password.is_empty() {
                return parsed;
            }
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(123456789);
    let pass = format!("LS_{:016x}_{}", nanos, std::process::id());
    let creds = AuthCreds {
        username: "lanstream_internal".to_owned(),
        password: pass,
    };
    if let Ok(json) = serde_json::to_string_pretty(&creds) {
        let _ = fs::write(auth_path, json);
    }
    creds
}

fn is_port_busy(port: u16) -> bool {
    TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(250),
    )
    .is_ok()
}

pub fn submit_sunshine_pin(
    admin_port: u16,
    user: &str,
    pass: &str,
    pin: &str,
    client_name: &str,
    remote_ip: &str,
) -> Result<(), String> {
    for attempt in 0..6 {
        if let Ok((200, body)) = winhttp_local_https(admin_port, "GET", "/api/pin", Some((user, pass)), None, 2500) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
                if let Some(arr) = val.get("pairings").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        if attempt < 5 {
                            thread::sleep(Duration::from_millis(180));
                            continue;
                        }
                        return Err("Chưa thấy yêu cầu ghép nối đang chờ trên Máy 1.".to_owned());
                    }

                    let mut ordered_ids: Vec<&str> = Vec::with_capacity(arr.len());
                    if !remote_ip.is_empty() {
                        for entry in arr.iter().rev() {
                            if entry.get("address").and_then(|v| v.as_str()) == Some(remote_ip) {
                                if let Some(id) = entry.get("id").and_then(|v| v.as_str()) {
                                    ordered_ids.push(id);
                                }
                            }
                        }
                    }
                    for entry in arr.iter().rev() {
                        if let Some(id) = entry.get("id").and_then(|v| v.as_str()) {
                            if !ordered_ids.contains(&id) {
                                ordered_ids.push(id);
                            }
                        }
                    }

                    for id in ordered_ids {
                        let post_body = serde_json::json!({
                            "pairing_id": id,
                            "pin": pin,
                            "name": client_name
                        })
                        .to_string();
                        if let Ok((st, resp)) = winhttp_local_https(
                            admin_port,
                            "POST",
                            "/api/pin",
                            Some((user, pass)),
                            Some(&post_body),
                            8000,
                        ) {
                            if (200..300).contains(&st) {
                                let rejected = serde_json::from_str::<serde_json::Value>(&resp)
                                    .ok()
                                    .and_then(|j| j.get("status").and_then(|s| s.as_bool()))
                                    == Some(false);
                                if !rejected {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    return Err("Mã PIN ghép nối không khớp.".to_owned());
                }
            }
        }
        if attempt < 5 {
            thread::sleep(Duration::from_millis(180));
        }
    }

    Err("Không đọc được danh sách ghép nối nội bộ trên Máy 1.".to_owned())
}

pub struct SenderSession {
    pub stream_port: u16,
    #[allow(dead_code)]
    pub admin_port: u16,
    child: Option<Child>,
    hub: Option<SenderHub>,
    _job: Option<JobGuard>,
}

impl SenderSession {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        sunshine_exe: &Path,
        state_dir: &Path,
        host_id: &str,
        host_name: &str,
        gpu_name: &str,
        refresh_hz: u32,
        capture_mode: &str,
        encoder_mode: &str,
        has_nvidia: bool,
        win_build: u32,
        view_only: bool,
        output_name: &str,
        on_client_paired: Arc<dyn Fn(String) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        if !sunshine_exe.exists() {
            return Err(format!("Không tìm thấy bộ phát hình: {}", sunshine_exe.display()));
        }

        fs::create_dir_all(state_dir).map_err(|e| format!("create_dir_all failed: {e}"))?;
        let auth = load_or_create_auth(&state_dir.join("auth.json"));

        let preferred_ports = [DEFAULT_SUNSHINE_PORT, FALLBACK_SUNSHINE_PORT];
        let mut chosen_port = None;
        for port in preferred_ports {
            if !is_port_busy(port) && !is_port_busy(port + 1) {
                chosen_port = Some(port);
                break;
            }
            on_log(format!("Cổng {port}/{} đang bận, thử cổng dự phòng...", port + 1));
        }
        let stream_port = chosen_port.ok_or_else(|| {
            "Cả cổng 47989 và 48189 đều đang bị phần mềm khác chiếm.".to_owned()
        })?;
        let admin_port = stream_port + 1;

        let apps_path = state_dir.join("apps.json");
        let apps_json = serde_json::json!({
            "env": {},
            "apps": [{ "name": "Desktop", "image-path": "desktop.png" }]
        });
        fs::write(&apps_path, serde_json::to_string_pretty(&apps_json).unwrap())
            .map_err(|e| format!("Ghi apps.json thất bại: {e}"))?;

        let conf_path = state_dir.join("engine.conf");
        let conf_text = build_sunshine_config(&SunshineConfigOpts {
            state_dir: state_dir.display().to_string(),
            host_name: host_name.to_owned(),
            port: stream_port,
            capture_mode: capture_mode.to_owned(),
            encoder_mode: encoder_mode.to_owned(),
            has_nvidia,
            win_build,
            view_only,
            output_name: output_name.to_owned(),
        });
        fs::write(&conf_path, conf_text).map_err(|e| format!("Ghi engine.conf thất bại: {e}"))?;

        let bin_dir = sunshine_exe.parent().unwrap_or_else(|| Path::new("."));
        let creds_file = state_dir.join("engine_creds.json");
        if !creds_file.exists() {
            on_log("Khởi tạo chứng chỉ nội bộ LAN (chỉ làm 1 lần)...".to_owned());
            let status = Command::new(sunshine_exe)
                .arg(&conf_path)
                .arg("--creds")
                .arg(&auth.username)
                .arg(&auth.password)
                .current_dir(bin_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map_err(|e| format!("Chạy sunshine --creds thất bại: {e}"))?;
            if !status.success() {
                return Err("Không thể khởi tạo chứng chỉ Sunshine nội bộ.".to_owned());
            }
        }

        let resolved_cap = resolve_capture_method(capture_mode, win_build);
        let resolved_enc = resolve_encoder_method(encoder_mode, has_nvidia);
        on_log(format!(
            "Đang bật phát LAN cổng {stream_port} ({} | {} | {})...",
            resolved_cap.to_ascii_uppercase(),
            if resolved_enc.is_empty() { "AutoHW" } else { resolved_enc },
            if view_only { "Chỉ xem Vanguard-Safe" } else { "Cho điều khiển" }
        ));

        let mut child = Command::new(sunshine_exe)
            .arg(&conf_path)
            .current_dir(bin_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Không thể chạy bộ phát hình: {e}"))?;

        let job = JobGuard::new();
        if let Some(ref j) = job {
            j.assign_pid(child.id());
        }

        if let Some(stdout) = child.stdout.take() {
            let log_cb = Arc::clone(&on_log);
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                let mut audio_logs = 0usize;
                for line in reader.lines().map_while(Result::ok) {
                    let low = line.to_ascii_lowercase();
                    let is_err = (low.contains("error:") || low.contains("fatal:"))
                        && !low.contains("nvapi")
                        && !low.contains("av1_qsv")
                        && !low.contains("encoding format is not supported")
                        && !low.contains("nv_enc_err_device_not_exist");
                    let is_audio_info = low.contains("audio")
                        && (low.contains("capturing audio")
                            || low.contains("audio capture format")
                            || low.contains("audio sink")
                            || low.contains("couldn't")
                            || low.contains("will not have audio")
                            || low.contains("discontinuity")
                            || low.contains("overflow")
                            || low.contains("warning:"));
                    if is_err {
                        log_cb(format!("[Engine] {line}"));
                    } else if is_audio_info && audio_logs < 12 {
                        audio_logs += 1;
                        log_cb(format!("[EngineAudio] {line}"));
                    }
                }
            });
        }

        let deadline = Instant::now() + Duration::from_secs(55);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if let Ok((st, _)) = winhttp_local_https(
                admin_port,
                "GET",
                "/api/apps",
                Some((&auth.username, &auth.password)),
                None,
                1000,
            ) {
                if (200..300).contains(&st) {
                    ready = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(300));
        }

        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Bộ phát hình GPU không khởi động kịp. Hãy kiểm tra driver GPU.".to_owned());
        }

        let meta = SenderMetadata {
            host_id: host_id.to_owned(),
            host_name: host_name.to_owned(),
            gpu_name: gpu_name.to_owned(),
            refresh_hz,
            stream_port,
            capture_method: resolved_cap.to_owned(),
            encoder_method: if resolved_enc.is_empty() {
                "auto".to_owned()
            } else {
                resolved_enc.to_owned()
            },
            view_only,
        };

        let pin_user = auth.username.clone();
        let pin_pass = auth.password.clone();
        let hub = SenderHub::start(
            meta,
            LAN_PAIR_PORT,
            LAN_DISCOVERY_PORT,
            Arc::new(move |pin, client_name, remote_ip| {
                submit_sunshine_pin(admin_port, &pin_user, &pin_pass, pin, client_name, remote_ip)?;
                on_client_paired(format!("{client_name} ({remote_ip})"));
                Ok(())
            }),
            Arc::clone(&on_log),
        )?;

        on_log(format!("Máy 1 đang phát tín hiệu LAN ổn định tại cổng {stream_port}."));
        Ok(Self {
            stream_port,
            admin_port,
            child: Some(child),
            hub: Some(hub),
            _job: job,
        })
    }

    fn stop_inner(&mut self) {
        if let Some(hub) = self.hub.take() {
            hub.stop();
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }
}

impl Drop for SenderSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub fn build_host_target(ip: &str, stream_port: u16) -> String {
    if stream_port == DEFAULT_SUNSHINE_PORT {
        ip.to_owned()
    } else {
        format!("{ip}:{stream_port}")
    }
}

pub fn build_moonlight_stream_args(
    host_target: &str,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    display_mode: &str,
    video_codec: &str,
    software_decoder: bool,
) -> Vec<String> {
    let decoder = if software_decoder {
        "software"
    } else {
        "hardware"
    };
    let codec_arg = match video_codec.trim().to_ascii_uppercase().as_str() {
        "HEVC" | "H265" | "H.265" => "HEVC",
        "AV1" => "AV1",
        "AUTO" => "auto",
        _ => "H.264",
    };
    vec![
        "stream".to_owned(),
        host_target.to_owned(),
        "Desktop".to_owned(),
        "--resolution".to_owned(),
        format!("{width}x{height}"),
        "--fps".to_owned(),
        fps.to_string(),
        "--bitrate".to_owned(),
        bitrate_kbps.to_string(),
        "--packet-size".to_owned(),
        LAN_PACKET_SIZE.to_string(),
        "--display-mode".to_owned(),
        display_mode.to_owned(),
        "--video-decoder".to_owned(),
        decoder.to_owned(),
        "--video-codec".to_owned(),
        codec_arg.to_owned(),
        "--audio-on-host".to_owned(),
        "--no-mute-on-focus-loss".to_owned(),
        "--no-vsync".to_owned(),
        "--no-frame-pacing".to_owned(),
        "--capture-system-keys".to_owned(),
        "never".to_owned(),
        "--no-quit-after".to_owned(),
        "--keep-awake".to_owned(),
    ]
}

pub fn list_moonlight_apps(moonlight_exe: &Path, host_target: &str) -> Result<String, String> {
    let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
    let out = Command::new(moonlight_exe)
        .args(["list", host_target])
        .current_dir(bin_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Chạy Moonlight list thất bại: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && !stdout.is_empty() {
        Ok(stdout)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

fn moonlight_ini_paths(moonlight_exe: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
    let portable_ini = bin_dir
        .join("Moonlight Game Streaming Project")
        .join("Moonlight.ini");
    if portable_ini.exists() {
        paths.push(portable_ini);
    }
    if !bin_dir.join("portable.dat").exists() {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let appdata_ini = PathBuf::from(appdata)
                .join("Moonlight Game Streaming Project")
                .join("Moonlight.ini");
            if appdata_ini.exists() {
                paths.push(appdata_ini);
            }
        }
    }
    paths
}

fn is_empty_srvcert_value(raw_val: &str) -> bool {
    let inner = raw_val
        .trim()
        .trim_matches('"')
        .trim()
        .strip_prefix("@ByteArray(")
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or_else(|| raw_val.trim().trim_matches('"'));
    let stripped = inner
        .replace("-----BEGIN CERTIFICATE-----", "")
        .replace("-----END CERTIFICATE-----", "")
        .replace("\\n", "")
        .replace("\\r", "")
        .replace(['\n', '\r', ' ', '\t'], "");
    stripped.is_empty()
}

fn generate_fresh_moonlight_uniqueid(salt: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x0123_4567_89AB_CDEF);
    let mixed = nanos
        ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        ^ ((salt as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let nonzero = if mixed == 0 { 0xA5A5_5A5A_1234_5678 } else { mixed };
    format!("{nonzero:016x}")
}

/// Generates a 2048-bit RSA key and X.509 client cert backdated -10y..+20y via Moonlight's `libcrypto-3-x64.dll`
/// so cross-PC clock skew cannot cause `X509_V_ERR_CERT_NOT_YET_VALID` on Sunshine port 47984.
pub fn generate_backdated_moonlight_cert_and_key(moonlight_exe: &Path) -> Option<(String, String)> {
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lpLibFileName: *const u16) -> *mut c_void;
        fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *mut c_void;
        fn FreeLibrary(hLibModule: *mut c_void) -> i32;
    }

    struct LibGuard(*mut c_void);
    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
    }

    let dll_path = moonlight_exe.parent()?.join("libcrypto-3-x64.dll");
    if !dll_path.exists() {
        return None;
    }

    let wide_path: Vec<u16> = dll_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let hmod = unsafe { LoadLibraryW(wide_path.as_ptr()) };
    if hmod.is_null() {
        return None;
    }
    let _lib = LibGuard(hmod);

    macro_rules! load_sym {
        ($name:literal, $ty:ty) => {{
            let p = unsafe { GetProcAddress(hmod, concat!($name, "\0").as_ptr()) };
            if p.is_null() {
                return None;
            }
            unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
        }};
    }

    let evp_pkey_q_keygen = load_sym!(
        "EVP_PKEY_Q_keygen",
        unsafe extern "C" fn(*mut c_void, *const u8, *const u8, usize) -> *mut c_void
    );
    let evp_pkey_free = load_sym!("EVP_PKEY_free", unsafe extern "C" fn(*mut c_void));
    let x509_new = load_sym!("X509_new", unsafe extern "C" fn() -> *mut c_void);
    let x509_free = load_sym!("X509_free", unsafe extern "C" fn(*mut c_void));
    let x509_set_version = load_sym!("X509_set_version", unsafe extern "C" fn(*mut c_void, i32) -> i32);
    let x509_get_serial = load_sym!("X509_get_serialNumber", unsafe extern "C" fn(*mut c_void) -> *mut c_void);
    let asn1_integer_set = load_sym!("ASN1_INTEGER_set", unsafe extern "C" fn(*mut c_void, i32) -> i32);
    let x509_gmtime_adj = load_sym!("X509_gmtime_adj", unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void);
    let x509_getm_not_before = load_sym!("X509_getm_notBefore", unsafe extern "C" fn(*mut c_void) -> *mut c_void);
    let x509_getm_not_after = load_sym!("X509_getm_notAfter", unsafe extern "C" fn(*mut c_void) -> *mut c_void);
    let x509_set_pubkey = load_sym!("X509_set_pubkey", unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32);
    let x509_get_subject_name = load_sym!("X509_get_subject_name", unsafe extern "C" fn(*mut c_void) -> *mut c_void);
    let x509_name_add_entry = load_sym!(
        "X509_NAME_add_entry_by_txt",
        unsafe extern "C" fn(*mut c_void, *const u8, i32, *const u8, i32, i32, i32) -> i32
    );
    let x509_set_issuer_name = load_sym!("X509_set_issuer_name", unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32);
    let evp_sha256 = load_sym!("EVP_sha256", unsafe extern "C" fn() -> *mut c_void);
    let x509_sign = load_sym!("X509_sign", unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32);
    let bio_new = load_sym!("BIO_new", unsafe extern "C" fn(*mut c_void) -> *mut c_void);
    let bio_s_mem = load_sym!("BIO_s_mem", unsafe extern "C" fn() -> *mut c_void);
    let bio_free = load_sym!("BIO_free", unsafe extern "C" fn(*mut c_void) -> i32);
    let bio_read = load_sym!("BIO_read", unsafe extern "C" fn(*mut c_void, *mut u8, i32) -> i32);
    let pem_write_bio_x509 = load_sym!("PEM_write_bio_X509", unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32);
    let pem_write_bio_private_key = load_sym!(
        "PEM_write_bio_PrivateKey",
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut u8, i32, *mut c_void, *mut c_void) -> i32
    );

    let to_qt_escaped = |raw_pem: &str| raw_pem.replace("\r\n", "\n").replace('\n', "\\n");

    unsafe {
        let pkey = evp_pkey_q_keygen(null_mut(), null(), b"RSA\0".as_ptr(), 2048);
        if pkey.is_null() {
            return None;
        }
        let x509 = x509_new();
        if x509.is_null() {
            evp_pkey_free(pkey);
            return None;
        }

        let mut ok = x509_set_version(x509, 2) == 1
            && asn1_integer_set(x509_get_serial(x509), 0) == 1
            && !x509_gmtime_adj(x509_getm_not_before(x509), -315_360_000).is_null()
            && !x509_gmtime_adj(x509_getm_not_after(x509), 630_720_000).is_null()
            && x509_set_pubkey(x509, pkey) == 1;

        if ok {
            let subj = x509_get_subject_name(x509);
            let cn = b"NVIDIA GameStream Client";
            ok = !subj.is_null()
                && x509_name_add_entry(subj, b"CN\0".as_ptr(), 0x1001, cn.as_ptr(), cn.len() as i32, -1, 0) == 1
                && x509_set_issuer_name(x509, subj) == 1
                && x509_sign(x509, pkey, evp_sha256()) > 0;
        }

        let read_bio = |write_ok: bool, bio: *mut c_void| -> Option<String> {
            if !write_ok || bio.is_null() {
                if !bio.is_null() {
                    bio_free(bio);
                }
                return None;
            }
            let mut buf = vec![0u8; 16_384];
            let n = bio_read(bio, buf.as_mut_ptr(), buf.len() as i32);
            bio_free(bio);
            if n <= 0 {
                return None;
            }
            String::from_utf8(buf[..n as usize].to_vec()).ok()
        };

        let result = if ok {
            let b_cert = bio_new(bio_s_mem());
            let cert_written = !b_cert.is_null() && pem_write_bio_x509(b_cert, x509) == 1;
            let cert_pem = read_bio(cert_written, b_cert);

            let b_key = bio_new(bio_s_mem());
            let key_written = !b_key.is_null()
                && pem_write_bio_private_key(b_key, pkey, null_mut(), null_mut(), 0, null_mut(), null_mut()) == 1;
            let key_pem = read_bio(key_written, b_key);

            match (cert_pem, key_pem) {
                (Some(c), Some(k)) => Some((
                    format!("\"@ByteArray({})\"", to_qt_escaped(&c)),
                    format!("@ByteArray({})", to_qt_escaped(&k)),
                )),
                _ => None,
            }
        } else {
            None
        };

        x509_free(x509);
        evp_pkey_free(pkey);
        result
    }
}

fn prune_stale_moonlight_hosts_in_file(
    ini_path: &Path,
    host_ip: &str,
    host_name: &str,
    new_uniqueid: Option<&str>,
    new_cert_and_key: Option<(&str, &str)>,
) -> bool {
    let Ok(raw) = fs::read_to_string(ini_path) else {
        return false;
    };
    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };

    enum ParseState {
        BeforeHosts,
        InHosts,
        AfterHosts,
    }

    let mut state = ParseState::BeforeHosts;
    let mut found_hosts = false;
    let mut in_general = false;
    let mut saw_uid_key = false;
    let mut saw_cert_key = false;
    let mut saw_key_key = false;
    let mut general_changed = false;
    let mut before_hosts: Vec<String> = Vec::new();
    let mut hosts_lines: Vec<String> = Vec::new();
    let mut after_hosts: Vec<String> = Vec::new();

    let flush_general_missing = |buf: &mut Vec<String>,
                                 in_gen: bool,
                                 saw_uid: bool,
                                 saw_cert: bool,
                                 saw_key: bool,
                                 changed: &mut bool| {
        if !in_gen {
            return;
        }
        let mut trailing_blanks = 0usize;
        while buf.last().is_some_and(|l| l.trim().is_empty()) {
            buf.pop();
            trailing_blanks += 1;
        }
        if !saw_uid {
            if let Some(new_uid) = new_uniqueid {
                buf.push(format!("uniqueid={new_uid}"));
                *changed = true;
            }
        }
        if let Some((cert_val, key_val)) = new_cert_and_key {
            if !saw_cert {
                buf.push(format!("certificate={cert_val}"));
                *changed = true;
            }
            if !saw_key {
                buf.push(format!("key={key_val}"));
                *changed = true;
            }
        }
        for _ in 0..trailing_blanks {
            buf.push(String::new());
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        match state {
            ParseState::BeforeHosts => {
                if trimmed.eq_ignore_ascii_case("[hosts]") {
                    flush_general_missing(
                        &mut before_hosts,
                        in_general,
                        saw_uid_key,
                        saw_cert_key,
                        saw_key_key,
                        &mut general_changed,
                    );
                    found_hosts = true;
                    in_general = false;
                    state = ParseState::InHosts;
                } else {
                    if trimmed.starts_with('[') && trimmed.ends_with(']') {
                        flush_general_missing(
                            &mut before_hosts,
                            in_general,
                            saw_uid_key,
                            saw_cert_key,
                            saw_key_key,
                            &mut general_changed,
                        );
                        in_general = trimmed.eq_ignore_ascii_case("[general]");
                        saw_uid_key = false;
                        saw_cert_key = false;
                        saw_key_key = false;
                    } else if in_general {
                        if let (Some(new_uid), Some(old_uid)) =
                            (new_uniqueid, trimmed.strip_prefix("uniqueid="))
                        {
                            saw_uid_key = true;
                            if old_uid.trim() != new_uid {
                                general_changed = true;
                                before_hosts.push(format!("uniqueid={new_uid}"));
                                continue;
                            }
                        } else if let (Some((cert_val, _)), Some(old_cert)) =
                            (new_cert_and_key, trimmed.strip_prefix("certificate="))
                        {
                            saw_cert_key = true;
                            if old_cert.trim() != cert_val {
                                general_changed = true;
                                before_hosts.push(format!("certificate={cert_val}"));
                                continue;
                            }
                        } else if let (Some((_, key_val)), Some(old_key)) =
                            (new_cert_and_key, trimmed.strip_prefix("key="))
                        {
                            saw_key_key = true;
                            if old_key.trim() != key_val {
                                general_changed = true;
                                before_hosts.push(format!("key={key_val}"));
                                continue;
                            }
                        }
                    }
                    before_hosts.push(line.to_owned());
                }
            }
            ParseState::InHosts => {
                if trimmed.starts_with('[') && trimmed.ends_with(']') {
                    state = ParseState::AfterHosts;
                    after_hosts.push(line.to_owned());
                } else {
                    hosts_lines.push(line.to_owned());
                }
            }
            ParseState::AfterHosts => {
                after_hosts.push(line.to_owned());
            }
        }
    }

    if !found_hosts {
        flush_general_missing(
            &mut before_hosts,
            in_general,
            saw_uid_key,
            saw_cert_key,
            saw_key_key,
            &mut general_changed,
        );
        if !general_changed {
            return false;
        }
        let mut rewritten = before_hosts.join(newline);
        rewritten.push_str(newline);
        return fs::write(ini_path, rewritten).is_ok();
    }

    let mut entries: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut matching_indices: HashSet<usize> = HashSet::new();
    let mut extras: Vec<String> = Vec::new();

    for line in hosts_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("size=") {
            continue;
        }
        if let Some((idx_str, rest)) = trimmed.split_once('\\') {
            if !idx_str.is_empty() && idx_str.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    entries.entry(idx).or_default().push(rest.to_owned());
                    if let Some((k, v)) = rest.split_once('=') {
                        let val = v.trim().trim_matches('"');
                        let ip_match = !host_ip.is_empty()
                            && matches!(k, "localaddress" | "manualaddress" | "remoteaddress")
                            && val == host_ip;
                        let name_match = (!host_name.is_empty()
                            && k == "hostname"
                            && val.eq_ignore_ascii_case(host_name))
                            || (k == "hostname" && val.eq_ignore_ascii_case("RUST-E2E-PC1"));
                        let empty_cert_match = k == "srvcert" && is_empty_srvcert_value(v);
                        if ip_match || name_match || empty_cert_match {
                            matching_indices.insert(idx);
                        }
                    }
                    continue;
                }
            }
        }
        extras.push(line);
    }

    if matching_indices.is_empty() && !general_changed {
        return false;
    }

    let kept: Vec<Vec<String>> = entries
        .into_iter()
        .filter(|(idx, _)| !matching_indices.contains(idx))
        .map(|(_, lines)| lines)
        .collect();

    let mut out_lines = before_hosts;
    out_lines.push("[hosts]".to_owned());
    out_lines.push(format!("size={}", kept.len()));
    for (i, lines) in kept.into_iter().enumerate() {
        let new_idx = i + 1;
        for rest in lines {
            out_lines.push(format!("{new_idx}\\{rest}"));
        }
    }
    out_lines.extend(extras);
    if !after_hosts.is_empty() {
        out_lines.push(String::new());
        out_lines.extend(after_hosts);
    }

    let mut rewritten = out_lines.join(newline);
    rewritten.push_str(newline);
    fs::write(ini_path, rewritten).is_ok()
}

fn moonlight_ini_has_valid_srvcert_in_file(ini_path: &Path, host_ip: &str, host_name: &str) -> bool {
    let Ok(raw) = fs::read_to_string(ini_path) else {
        return false;
    };
    let mut in_hosts = false;
    let mut entries: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !in_hosts {
            if trimmed.eq_ignore_ascii_case("[hosts]") {
                in_hosts = true;
            }
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            break;
        }
        if let Some((idx_str, rest)) = trimmed.split_once('\\') {
            if !idx_str.is_empty() && idx_str.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    if let Some((k, v)) = rest.split_once('=') {
                        entries
                            .entry(idx)
                            .or_default()
                            .push((k.trim().to_owned(), v.to_owned()));
                    }
                }
            }
        }
    }

    entries.values().any(|kvs| {
        let matched = kvs.iter().any(|(k, v)| {
            let val = v.trim().trim_matches('"');
            (!host_ip.is_empty()
                && matches!(k.as_str(), "localaddress" | "manualaddress" | "remoteaddress")
                && val == host_ip)
                || (!host_name.is_empty()
                    && k == "hostname"
                    && val.eq_ignore_ascii_case(host_name))
        });
        let has_cert = kvs
            .iter()
            .any(|(k, v)| k == "srvcert" && !is_empty_srvcert_value(v));
        matched && has_cert
    })
}

fn moonlight_ini_has_valid_srvcert(moonlight_exe: &Path, host_ip: &str, host_name: &str) -> bool {
    moonlight_ini_paths(moonlight_exe)
        .into_iter()
        .any(|p| moonlight_ini_has_valid_srvcert_in_file(&p, host_ip, host_name))
}

fn prune_stale_moonlight_hosts(
    moonlight_exe: &Path,
    host_ip: &str,
    host_name: &str,
    new_uniqueid: Option<&str>,
    new_cert_and_key: Option<(&str, &str)>,
) {
    let paths = moonlight_ini_paths(moonlight_exe);
    if paths.is_empty() {
        let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
        if bin_dir.join("portable.dat").exists() {
            let ini_dir = bin_dir.join("Moonlight Game Streaming Project");
            if fs::create_dir_all(&ini_dir).is_ok() {
                let mut lines = vec!["[General]".to_owned()];
                if let Some((cert_val, key_val)) = new_cert_and_key {
                    lines.push(format!("certificate={cert_val}"));
                    lines.push(format!("key={key_val}"));
                }
                if let Some(uid) = new_uniqueid {
                    lines.push(format!("uniqueid={uid}"));
                }
                lines.push(String::new());
                lines.push("[hosts]".to_owned());
                lines.push("size=0".to_owned());
                lines.push(String::new());
                let _ = fs::write(ini_dir.join("Moonlight.ini"), lines.join("\n"));
            }
        }
        return;
    }

    for ini_path in paths {
        let _ = prune_stale_moonlight_hosts_in_file(
            &ini_path,
            host_ip,
            host_name,
            new_uniqueid,
            new_cert_and_key,
        );
    }
}

fn auto_pair_if_needed(
    moonlight_exe: &Path,
    host_ip: &str,
    host_name: &str,
    host_target: &str,
    pair_port: u16,
    client_name: &str,
    job: &Option<JobGuard>,
    on_log: &Arc<dyn Fn(String) + Send + Sync>,
) -> Result<(), String> {
    if list_moonlight_apps(moonlight_exe, host_target).is_ok() {
        return Ok(());
    }

    let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
    let mut last_err = "Chưa thấy phản hồi ghép nối từ Máy 1.".to_owned();

    for full_attempt in 0..2u32 {
        let fresh_uid = generate_fresh_moonlight_uniqueid(full_attempt);
        let fresh_cert_key = generate_backdated_moonlight_cert_and_key(moonlight_exe);
        prune_stale_moonlight_hosts(
            moonlight_exe,
            host_ip,
            host_name,
            Some(&fresh_uid),
            fresh_cert_key.as_ref().map(|(c, k)| (c.as_str(), k.as_str())),
        );

        if full_attempt == 0 {
            on_log("Đang ghép nối tự động qua mạng LAN (không cần gõ PIN)...".to_owned());
        } else {
            on_log("Đang thử lại đồng bộ chứng chỉ ghép nối LAN (lần 2)...".to_owned());
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(4209);
        let pin = format!(
            "{:04}",
            1000 + ((nanos.wrapping_add(full_attempt.wrapping_mul(137))) % 9000)
        );

        let mut pair_child = Command::new(moonlight_exe)
            .args(["pair", host_target, "--pin", &pin])
            .current_dir(bin_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Chạy Moonlight pair thất bại: {e}"))?;

        if let Some(ref j) = job {
            j.assign_pid(pair_child.id());
        }

        let saw_pair_error = Arc::new(AtomicBool::new(false));
        let pair_err_line = Arc::new(Mutex::new(None::<String>));
        let err_handle = pair_child.stderr.take().map(|stderr| {
            let err_flag = Arc::clone(&saw_pair_error);
            let err_slot = Arc::clone(&pair_err_line);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if line.contains("Request failed:") || line.contains("Pairing failed") {
                        err_flag.store(true, Ordering::Relaxed);
                        if let Ok(mut g) = err_slot.lock() {
                            *g = Some(line);
                        }
                    }
                }
            })
        });

        let mask_stop = Arc::new(AtomicBool::new(false));
        let mask_thread = spawn_pair_window_mask(pair_child.id(), Arc::clone(&mask_stop));

        let retry_delays_ms = [650u64, 550, 650, 800, 1000, 1200];
        let mut pin_accepted = false;
        for delay in retry_delays_ms {
            if saw_pair_error.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(delay));
            if saw_pair_error.load(Ordering::Relaxed) {
                break;
            }
            match post_auto_pair(host_ip, pair_port, &pin, client_name) {
                Ok(()) => {
                    pin_accepted = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    if let Ok(Some(_)) = pair_child.try_wait() {
                        break;
                    }
                }
            }
        }

        if pin_accepted {
            // `CliPair.qml` opens a modal "Pairing completed successfully" dialog instead of quitting,
            // so poll read-only `Moonlight.ini` for non-empty `srvcert` (up to 9s), then cleanly close `pair_child`.
            for _ in 0..60 {
                if moonlight_ini_has_valid_srvcert(moonlight_exe, host_ip, host_name) {
                    for _ in 0..3 {
                        if let Ok(Some(_)) = pair_child.try_wait() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(150));
                    }
                    break;
                }
                if saw_pair_error.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(Some(_)) = pair_child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(150));
            }
        }

        mask_stop.store(true, Ordering::Relaxed);
        let _ = mask_thread.join();
        let _ = pair_child.kill();
        let _ = pair_child.wait();
        if let Some(eh) = err_handle {
            let _ = eh.join();
        }

        if pin_accepted {
            for _ in 0..3 {
                if list_moonlight_apps(moonlight_exe, host_target).is_ok() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(300));
            }
            last_err = pair_err_line
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Máy 2 chưa lưu xong chứng chỉ ghép nối với Máy 1.".to_owned());
        } else if saw_pair_error.load(Ordering::Relaxed) {
            if let Ok(Some(line)) = pair_err_line.lock().map(|g| g.clone()) {
                last_err = format!("Máy 1 từ chối phiên ghép nối cũ ({line}).");
            }
        }
    }

    Err(last_err)
}

#[derive(Clone)]
pub struct ReceiverLaunchOpts {
    pub host: DiscoveredHost,
    pub client_name: String,
    pub tap_dll: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub display_mode: String,
    pub video_codec: String,
    pub audio_device: String,
    pub available_audio: Vec<String>,
    pub virtual_capture_card: bool,
    pub force_software_decoder: bool,
    pub prevent_minimize_freeze: bool,
    pub auto_reconnect: bool,
}

pub struct ReceiverSession {
    stop_flag: Arc<AtomicBool>,
    child_pid_slot: Arc<Mutex<Option<u32>>>,
    supervisor: Option<thread::JoinHandle<()>>,
    _job: Arc<Option<JobGuard>>,
}

impl ReceiverSession {
    pub fn start(
        moonlight_exe: PathBuf,
        opts: ReceiverLaunchOpts,
        scanner: Arc<Mutex<Option<ReceiverScanner>>>,
        on_status: Arc<dyn Fn(bool, String) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        if !moonlight_exe.exists() {
            return Err(format!("Không tìm thấy trình thu hình: {}", moonlight_exe.display()));
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let child_pid_slot = Arc::new(Mutex::new(None::<u32>));
        let job = Arc::new(JobGuard::new());

        let _ = ensure_moonlight_tap_installed(&moonlight_exe, &opts.tap_dll);

        let initial_audio = resolve_audio_selection(&opts.audio_device, &opts.available_audio, &on_log);
        let initial_target = build_host_target(&opts.host.ip, opts.host.stream_port);

        auto_pair_if_needed(
            &moonlight_exe,
            &opts.host.ip,
            &opts.host.host_name,
            &initial_target,
            opts.host.pair_port,
            &opts.client_name,
            &job,
            &on_log,
        )?;

        let sup_stop = Arc::clone(&stop_flag);
        let sup_pid = Arc::clone(&child_pid_slot);
        let sup_job = Arc::clone(&job);

        let supervisor = thread::spawn(move || {
            let mut active_host = opts.host.clone();
            let mut active_audio = initial_audio;
            let mut use_sw_decode = opts.force_software_decoder;
            let mut stream_attempt: u32 = 0;

            loop {
                if sup_stop.load(Ordering::Relaxed) {
                    break;
                }

                let host_target = build_host_target(&active_host.ip, active_host.stream_port);
                let _ = auto_pair_if_needed(
                    &moonlight_exe,
                    &active_host.ip,
                    &active_host.host_name,
                    &host_target,
                    active_host.pair_port,
                    &opts.client_name,
                    &sup_job,
                    &on_log,
                );

                let args = build_moonlight_stream_args(
                    &host_target,
                    opts.width,
                    opts.height,
                    opts.fps,
                    opts.bitrate_kbps,
                    &opts.display_mode,
                    &opts.video_codec,
                    use_sw_decode,
                );

                let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
                let mut cmd = Command::new(&moonlight_exe);
                cmd.args(&args).current_dir(bin_dir);
                let profile_slot = crate::profile::active_slot();
                if profile_slot > 0 {
                    // The injected tap DLL inherits this and selects the matching
                    // per-profile shared-memory/event/diagnostic namespace.
                    cmd.env(crate::profile::PROFILE_ENV, profile_slot.to_string());
                    cmd.env(crate::profile::MULTI_PROFILE_ENV, "1");
                }
                cmd.env("LANSTREAM_VCAM_MODE", "1");
                cmd.env(
                    "LANSTREAM_CLOAK_WINDOW",
                    if opts.virtual_capture_card { "1" } else { "0" },
                );
                cmd.env("LANSTREAM_VCAM_FPS", opts.fps.to_string());
                if opts.virtual_capture_card {
                    cmd.env("QT_QUICK_BACKEND", "software");
                } else {
                    cmd.env_remove("QT_QUICK_BACKEND");
                }
                cmd.env_remove("SDL_RENDER_DRIVER");
                if active_audio == "Loa mặc định Windows" || active_audio == "default" {
                    cmd.env("LANSTREAM_MUTE_LOCAL_SPEAKERS", "0");
                    cmd.env_remove("SDL_AUDIO_DEVICE_NAME");
                } else {
                    // Virtual capture card and dedicated WASAPI mic bridge modes both tap
                    // Shared Memory, so Moonlight stays muted locally to prevent double audio.
                    cmd.env("LANSTREAM_MUTE_LOCAL_SPEAKERS", "1");
                    cmd.env_remove("SDL_AUDIO_DEVICE_NAME");
                }

                let mode_log = if opts.virtual_capture_card {
                    "Capture Card Ảo (Ẩn cửa sổ)"
                } else {
                    RECEIVER_FEED_TITLE
                };
                let dec_log = if use_sw_decode { "CPU Đa luồng" } else { "GPU D3D11VA" };
                on_log(format!(
                    "Bật {mode_log} ({}x{} @ {} FPS | {} Mbps | {} | {dec_log}) -> Âm thanh: {active_audio}",
                    opts.width,
                    opts.height,
                    opts.fps,
                    opts.bitrate_kbps / 1000,
                    opts.video_codec
                ));

                let diag_path = lanstream_shm::diag_events_file_path();
                let diag_offset_before = fs::metadata(&diag_path).map(|m| m.len()).unwrap_or(0);
                let spawn_started = Instant::now();
                let mut exited_early = false;

                match cmd.spawn() {
                    Ok(mut child) => {
                        let pid = child.id();
                        if let Ok(mut guard) = sup_pid.lock() {
                            *guard = Some(pid);
                        }
                        if let Some(ref j) = *sup_job {
                            j.assign_pid(pid);
                        }

                        let w_stop = Arc::new(AtomicBool::new(false));
                        let w_thread = if opts.virtual_capture_card {
                            spawn_headless_window_cloak(pid, Arc::clone(&w_stop))
                        } else {
                            spawn_receiver_window_guard(
                                pid,
                                RECEIVER_FEED_TITLE.to_owned(),
                                opts.prevent_minimize_freeze,
                                Arc::clone(&w_stop),
                            )
                        };

                        let aud_label = if active_audio == "vcam" {
                            "LANStream Capture Card"
                        } else if active_audio == "mic_auto" {
                            "VB-MicMay1"
                        } else {
                            active_audio.as_str()
                        };
                        on_status(true, format!("{} -> {}", active_host.ip, aud_label));
                        stream_attempt += 1;
                        let (ev_name, ev_msg) = if stream_attempt == 1 {
                            (
                                "ReceiverStarted",
                                format!(
                                    "Moonlight receiver PID {} started ({}x{} @ {} FPS bitrate_kbps={} codec={} decoder={})",
                                    pid,
                                    opts.width,
                                    opts.height,
                                    opts.fps,
                                    opts.bitrate_kbps,
                                    opts.video_codec,
                                    if use_sw_decode { "software" } else { "hardware" }
                                ),
                            )
                        } else {
                            (
                                "ReceiverStreamRestarted",
                                format!(
                                    "Moonlight receiver PID {} restarted after reconnect ({}x{} @ {} FPS bitrate_kbps={} codec={} decoder={})",
                                    pid,
                                    opts.width,
                                    opts.height,
                                    opts.fps,
                                    opts.bitrate_kbps,
                                    opts.video_codec,
                                    if use_sw_decode { "software" } else { "hardware" }
                                ),
                            )
                        };
                        lanstream_shm::append_diag_event(
                            "lanstream_app",
                            "INFO",
                            ev_name,
                            &ev_msg,
                            &format!(
                                "{{\"attempt\":{},\"pid\":{},\"host\":\"{}\",\"vcam\":{},\"width\":{},\"height\":{},\"fps\":{},\"bitrate_kbps\":{}}}",
                                stream_attempt,
                                pid,
                                lanstream_shm::json_escape_str(&active_host.ip),
                                opts.virtual_capture_card,
                                opts.width,
                                opts.height,
                                opts.fps,
                                opts.bitrate_kbps
                            ),
                        );

                        loop {
                            if sup_stop.load(Ordering::Relaxed) {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            if let Ok(Some(_)) = child.try_wait() {
                                exited_early = true;
                                break;
                            }
                            thread::sleep(Duration::from_millis(250));
                        }

                        w_stop.store(true, Ordering::Relaxed);
                        let _ = w_thread.join();
                        lanstream_shm::mark_all_shm_stopped();
                        if let Ok(mut guard) = sup_pid.lock() {
                            *guard = None;
                        }
                    }
                    Err(e) => {
                        on_log(format!("Lỗi mở cửa sổ thu hình: {e}"));
                    }
                }

                if !sup_stop.load(Ordering::Relaxed) && !use_sw_decode && exited_early {
                    let diag_tail = fs::read(&diag_path)
                        .ok()
                        .and_then(|bytes| {
                            let start = (diag_offset_before as usize).min(bytes.len());
                            String::from_utf8(bytes[start..].to_vec()).ok()
                        })
                        .unwrap_or_default();
                    if spawn_started.elapsed() < Duration::from_secs(6)
                        || diag_tail.contains("TapHwFrameTransferFailed")
                    {
                        use_sw_decode = true;
                        on_log(
                            "GPU giải mã gặp giới hạn đọc khung hình; tự động chuyển về giải mã CPU đa luồng."
                                .to_owned(),
                        );
                    }
                }

                if sup_stop.load(Ordering::Relaxed) || !opts.auto_reconnect {
                    break;
                }

                on_log("Mất luồng thu hình; tự kết nối lại sau 2.5 giây...".to_owned());
                on_status(false, "Đang chờ kết nối lại...".to_owned());
                for _ in 0..10 {
                    if sup_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                if sup_stop.load(Ordering::Relaxed) {
                    break;
                }

                if let Ok(guard) = scanner.lock() {
                    if let Some(ref sc) = *guard {
                        sc.scan_now();
                        if let Some(updated) = sc.find_by_host_id(&active_host.host_id) {
                            active_host = updated;
                        }
                    }
                }
                let latest_endpoints = crate::win_native::list_audio_render_endpoints();
                active_audio = resolve_audio_selection(&opts.audio_device, &latest_endpoints, &on_log);
            }

            on_status(false, "--".to_owned());
            on_log("Đã dừng thu hình LAN.".to_owned());
        });

        Ok(Self {
            stop_flag,
            child_pid_slot,
            supervisor: Some(supervisor),
            _job: job,
        })
    }

    fn stop_inner(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.supervisor.take() {
            let _ = h.join();
        }
        if let Ok(mut g) = self.child_pid_slot.lock() {
            *g = None;
        }
        lanstream_shm::mark_all_shm_stopped();
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    #[cfg(test)]
    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid_slot.lock().ok().and_then(|g| *g)
    }
}

impl Drop for ReceiverSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn resolve_audio_selection(
    requested: &str,
    endpoints: &[String],
    on_log: &Arc<dyn Fn(String) + Send + Sync>,
) -> String {
    if requested == "vcam" {
        return "vcam".to_owned();
    }
    if requested == "mic_auto" {
        return "mic_auto".to_owned();
    }
    if requested.is_empty() || requested == "default" {
        return "Loa mặc định Windows".to_owned();
    }
    if endpoints.is_empty() || endpoints.iter().any(|e| e == requested) {
        return requested.to_owned();
    }
    on_log(format!(
        "Thiết bị âm thanh \"{requested}\" vừa ngắt kết nối; tự chuyển về Loa mặc định Windows."
    ));
    "Loa mặc định Windows".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win_native::detect_gpus_and_displays;

    #[test]
    fn sunshine_config_enforces_420hz_0cuda_and_vanguard_safety() {
        let win10_nv = build_sunshine_config(&SunshineConfigOpts {
            state_dir: r"C:\Users\Admin\AppData\Roaming\LANStream\sender".to_owned(),
            host_name: "PC1-VALORANT".to_owned(),
            port: 47989,
            capture_mode: "auto".to_owned(),
            encoder_mode: "auto".to_owned(),
            has_nvidia: true,
            win_build: 19045,
            view_only: true,
            output_name: r"\\.\DISPLAY1".to_owned(),
        });

        assert!(win10_nv.contains("capture = ddx\n"));
        assert!(win10_nv.contains("encoder = nvenc\n"));
        assert!(win10_nv.contains("fec_percentage = 10\n"));
        assert!(win10_nv.contains("min_threads = 4\n"));
        assert!(win10_nv.contains("nvenc_preset = 1\n"));
        assert!(win10_nv.contains("nvenc_twopass = disabled\n"));
        assert!(win10_nv.contains("nvenc_spatial_aq = disabled\n"));
        assert!(win10_nv.contains("nvenc_realtime_hags = enabled\n"));
        assert!(win10_nv.contains("nvenc_latency_over_power = enabled\n"));
        assert!(win10_nv.contains("nvenc_h264_cavlc = enabled\n"));
        assert!(win10_nv.contains("dd_configuration_option = disabled\n"));
        assert!(win10_nv.contains("dd_refresh_rate_option = disabled\n"));
        assert!(win10_nv.contains("lan_encryption_mode = 0\n"));
        assert!(win10_nv.contains("wan_encryption_mode = 0\n"));
        assert!(win10_nv.contains("mouse = disabled\n"));
        assert!(win10_nv.contains("keyboard = disabled\n"));
        assert!(win10_nv.contains("controller = disabled\n"));
        assert!(win10_nv.contains(r"output_name = \\.\DISPLAY1"));
        assert!(!win10_nv.contains("bind_address = 127.0.0.1"));
        assert!(!win10_nv.contains("gamepad = disabled"));

        let win11_intel = build_sunshine_config(&SunshineConfigOpts {
            state_dir: r"C:\Temp\s".to_owned(),
            host_name: "PC2".to_owned(),
            port: 47989,
            capture_mode: "auto".to_owned(),
            encoder_mode: "auto".to_owned(),
            has_nvidia: false,
            win_build: 22631,
            view_only: true,
            output_name: String::new(),
        });
        assert!(win11_intel.contains("capture = wgc\n"));
        assert!(win11_intel.contains("av1_mode = 0\n"));
        assert!(win11_intel.contains("lan_encryption_mode = 0\n"));
        assert!(win11_intel.contains("wan_encryption_mode = 0\n"));
        assert!(!win11_intel.contains("encoder = nvenc"));
    }

    #[test]
    fn moonlight_args_include_host_audio_no_mute_and_decoder_mode() {
        let target = build_host_target("192.168.1.50", 47989);
        assert_eq!(target, "192.168.1.50");
        assert_eq!(build_host_target("192.168.1.50", 48189), "192.168.1.50:48189");

        let hw_args =
            build_moonlight_stream_args(&target, 1920, 1080, 60, 50000, "windowed", "H.264", false);
        assert!(hw_args.contains(&"--audio-on-host".to_owned()));
        assert!(hw_args.contains(&"--no-mute-on-focus-loss".to_owned()));
        assert!(hw_args.contains(&"--no-vsync".to_owned()));
        assert!(hw_args.contains(&"--no-frame-pacing".to_owned()));
        assert!(hw_args.contains(&"1392".to_owned()));
        assert!(hw_args.contains(&"hardware".to_owned()));

        let sw_args =
            build_moonlight_stream_args(&target, 1920, 1080, 60, 50000, "windowed", "H.264", true);
        assert!(sw_args.contains(&"software".to_owned()));
    }

    #[test]
    fn prune_stale_moonlight_hosts_clears_matching_entries_and_reindexes() {
        let tmp_dir = std::env::temp_dir().join(format!("lanstream_ini_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let ini_path = tmp_dir.join("Moonlight.ini");

        let sample = "\
[General]
certificate=\"@ByteArray(CERT_DATA)\"
uniqueid=e11ac87f59e38359

[hosts]
1\\hostname=RUST-E2E-PC1
1\\localaddress=192.168.1.128
1\\manualaddress=
1\\srvcert=@ByteArray()
size=4
2\\hostname=OTHER-HOST
2\\localaddress=192.168.1.99
2\\manualaddress=192.168.1.99
2\\srvcert=@ByteArray(KEEP_CERT)
2\\apps\\1\\name=Desktop
3\\hostname=OLD-NAME
3\\manualaddress=127.0.0.1
3\\srvcert=@ByteArray(STALE_CERT)
4\\hostname=UNRELATED-EMPTY-CERT
4\\localaddress=192.168.1.77
4\\manualaddress=192.168.1.77
4\\srvcert=@ByteArray(-----BEGIN CERTIFICATE-----\\n-----END CERTIFICATE-----\\n)

[gcmapping]
size=0
";
        fs::write(&ini_path, sample).unwrap();

        let fresh_uid = generate_fresh_moonlight_uniqueid(7);
        assert_eq!(fresh_uid.len(), 16);
        assert!(fresh_uid.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        let (backdated_cert, backdated_key) =
            generate_backdated_moonlight_cert_and_key(&resolve_vendor_paths().moonlight_exe)
                .expect("backdated client cert generation should succeed");
        assert!(backdated_cert.starts_with("\"@ByteArray(-----BEGIN CERTIFICATE-----\\n"));
        assert!(backdated_key.starts_with("@ByteArray(-----BEGIN PRIVATE KEY-----\\n"));

        assert!(prune_stale_moonlight_hosts_in_file(
            &ini_path,
            "127.0.0.1",
            "RUST-E2E-PC1",
            Some(&fresh_uid),
            Some((&backdated_cert, &backdated_key)),
        ));
        let updated = fs::read_to_string(&ini_path).unwrap();
        assert!(!updated.contains("certificate=\"@ByteArray(CERT_DATA)\""));
        assert!(updated.contains(&format!("certificate={backdated_cert}")));
        assert!(updated.contains(&format!("key={backdated_key}")));
        assert!(!updated.contains("uniqueid=e11ac87f59e38359"));
        assert!(updated.contains(&format!("uniqueid={fresh_uid}")));
        assert!(updated.contains("size=1"));
        assert!(updated.contains("1\\hostname=OTHER-HOST"));
        assert!(updated.contains("1\\srvcert=@ByteArray(KEEP_CERT)"));
        assert!(updated.contains("1\\apps\\1\\name=Desktop"));
        assert!(!updated.contains("RUST-E2E-PC1"));
        assert!(!updated.contains("127.0.0.1"));
        assert!(!updated.contains("STALE_CERT"));
        assert!(!updated.contains("UNRELATED-EMPTY-CERT"));
        assert!(updated.contains("[gcmapping]"));

        assert!(moonlight_ini_has_valid_srvcert_in_file(
            &ini_path,
            "192.168.1.99",
            "OTHER-HOST",
        ));
        assert!(!moonlight_ini_has_valid_srvcert_in_file(
            &ini_path,
            "127.0.0.1",
            "RUST-E2E-PC1",
        ));

        assert!(!prune_stale_moonlight_hosts_in_file(
            &ini_path,
            "127.0.0.1",
            "RUST-E2E-PC1",
            Some(&fresh_uid),
            Some((&backdated_cert, &backdated_key)),
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    #[ignore]
    fn live_e2e_sunshine_and_moonlight_autopair() {
        let vendor = resolve_vendor_paths();
        assert!(vendor.sunshine_exe.exists(), "sunshine.exe not found");
        assert!(vendor.moonlight_exe.exists(), "Moonlight.exe not found");

        let state_dir = std::env::temp_dir().join("lanstream_rust_e2e_state");
        let moonlight_state_dir = vendor
            .moonlight_exe
            .parent()
            .map(|p| p.join("Moonlight Game Streaming Project"));

        struct E2eCleanupGuard {
            state_dir: PathBuf,
            moonlight_state_dir: Option<PathBuf>,
        }
        impl Drop for E2eCleanupGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.state_dir);
                if let Some(ref dir) = self.moonlight_state_dir {
                    let _ = fs::remove_dir_all(dir);
                }
            }
        }

        let _ = fs::remove_dir_all(&state_dir);
        if let Some(ref dir) = moonlight_state_dir {
            let _ = fs::remove_dir_all(dir);
        }
        fs::create_dir_all(&state_dir).unwrap();
        let _cleanup = E2eCleanupGuard {
            state_dir: state_dir.clone(),
            moonlight_state_dir,
        };

        let hw = detect_gpus_and_displays();
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let logs_c = Arc::clone(&logs);

        let sender = SenderSession::start(
            &vendor.sunshine_exe,
            &state_dir,
            "rust-e2e-host",
            "RUST-E2E-PC1",
            &hw.primary_gpu,
            420,
            "auto",
            "auto",
            hw.has_nvidia,
            crate::win_native::get_windows_build_number(),
            true,
            "",
            Arc::new(|_| {}),
            Arc::new(move |m| {
                if let Ok(mut g) = logs_c.lock() {
                    g.push(m);
                }
            }),
        )
        .expect("SenderSession should boot real sunshine.exe");

        let scanner = ReceiverScanner::start(LAN_DISCOVERY_PORT, LAN_PAIR_PORT)
            .expect("ReceiverScanner should start");

        let mut host = None;
        for _ in 0..30 {
            if let Some(h) = scanner.find_by_host_id("rust-e2e-host") {
                host = Some(h);
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }

        let found = host.expect("ReceiverScanner should find SenderSession via UDP LAN");
        let target = build_host_target("127.0.0.1", found.stream_port);
        let noop_log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|_| {});

        auto_pair_if_needed(
            &vendor.moonlight_exe,
            "127.0.0.1",
            &found.host_name,
            &target,
            found.pair_port,
            "RUST-E2E-PC2",
            &None,
            &noop_log,
        )
        .expect("Moonlight should auto-pair cleanly");

        let apps = list_moonlight_apps(&vendor.moonlight_exe, &target)
            .expect("Moonlight list should return Desktop");
        assert!(apps.contains("Desktop"), "Expected Desktop app, got {apps}");

        let engine_log = fs::read_to_string(state_dir.join("engine.log")).unwrap_or_default();
        for bad in ["Unrecognized flag", "unknown nvenc", "unknown capture", "Invalid config"] {
            assert!(!engine_log.contains(bad), "engine.log contained config error `{bad}`");
        }

        scanner.stop();
        sender.stop();
    }

    #[test]
    #[ignore]
    fn live_e2e_wireless_capture_card_dshow() {
        use std::ffi::c_void;
        use std::mem::zeroed;
        use std::ptr::{null, null_mut};

        #[repr(C)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        struct Guid {
            d1: u32,
            d2: u16,
            d3: u16,
            d4: [u8; 8],
        }
        #[repr(C)]
        struct Variant {
            vt: u16,
            r1: u16,
            r2: u16,
            r3: u16,
            val: usize,
            pad: usize,
        }
        #[repr(C)]
        struct AmMediaTypeRaw {
            majortype: Guid,
            subtype: Guid,
            fixed: i32,
            temp: i32,
            sample_size: u32,
            formattype: Guid,
            p_unk: *mut c_void,
            cb_format: u32,
            pb_format: *mut u8,
        }
        #[link(name = "ole32")]
        extern "system" {
            fn CoInitializeEx(pvReserved: *const c_void, dwCoInit: u32) -> i32;
            fn CoUninitialize();
            fn CoTaskMemFree(pv: *mut c_void);
            fn CoCreateInstance(
                rclsid: *const Guid,
                pUnkOuter: *const c_void,
                dwClsContext: u32,
                riid: *const Guid,
                ppv: *mut *mut c_void,
            ) -> i32;
        }
        #[link(name = "oleaut32")]
        extern "system" {
            fn VariantClear(pvarg: *mut Variant) -> i32;
        }

        const CLSID_SYS_DEV_ENUM: Guid = Guid {
            d1: 0x62BE_5D10,
            d2: 0x60EB,
            d3: 0x11D0,
            d4: [0xBD, 0x3B, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
        };
        const IID_ICREATE_DEV_ENUM: Guid = Guid {
            d1: 0x2984_0822,
            d2: 0x5B84,
            d3: 0x11D0,
            d4: [0xBD, 0x3B, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
        };
        const CLSID_VIDEO_INPUT: Guid = Guid {
            d1: 0x860B_B310,
            d2: 0x5D01,
            d3: 0x11D0,
            d4: [0xBD, 0x3B, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
        };
        const CLSID_AUDIO_INPUT: Guid = Guid {
            d1: 0x33D9_A762,
            d2: 0x90C8,
            d3: 0x11D0,
            d4: [0xBD, 0x43, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
        };
        const IID_IPROPERTY_BAG: Guid = Guid {
            d1: 0x5527_2A00,
            d2: 0x42CB,
            d3: 0x11CE,
            d4: [0x81, 0x35, 0x00, 0xAA, 0x00, 0x4B, 0xB8, 0x51],
        };
        const IID_IBASE_FILTER: Guid = Guid {
            d1: 0x56A8_6895,
            d2: 0x0AD4,
            d3: 0x11CE,
            d4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
        };
        const IID_IUNKNOWN: Guid = Guid {
            d1: 0x0000_0000,
            d2: 0x0000,
            d3: 0x0000,
            d4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
        };
        const IID_IPIN: Guid = Guid {
            d1: 0x56A8_6891,
            d2: 0x0AD4,
            d3: 0x11CE,
            d4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
        };
        const IID_IMEM_INPUT_PIN: Guid = Guid {
            d1: 0x56A8_689D,
            d2: 0x0AD4,
            d3: 0x11CE,
            d4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
        };
        const MEDIASUBTYPE_NV12: Guid = Guid {
            d1: 0x3231_564E,
            d2: 0x0000,
            d3: 0x0010,
            d4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        const MEDIASUBTYPE_YUY2: Guid = Guid {
            d1: 0x3259_5559,
            d2: 0x0000,
            d3: 0x0010,
            d4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        const MEDIASUBTYPE_MJPG: Guid = Guid {
            d1: 0x4750_4A4D,
            d2: 0x0000,
            d3: 0x0010,
            d4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        const MEDIASUBTYPE_PCM: Guid = Guid {
            d1: 0x0000_0001,
            d2: 0x0000,
            d3: 0x0010,
            d4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        const IID_IAM_VIDEO_PROC_AMP: Guid = Guid {
            d1: 0xC6E1_3360,
            d2: 0x30AC,
            d3: 0x11D0,
            d4: [0xA1, 0x8C, 0x00, 0xA0, 0xC9, 0x11, 0x89, 0x56],
        };
        const IID_IKS_PROPERTY_SET: Guid = Guid {
            d1: 0x31EF_AC30,
            d2: 0x515C,
            d3: 0x11D0,
            d4: [0xA9, 0xAA, 0x00, 0xAA, 0x00, 0x61, 0xBE, 0x93],
        };
        const IID_IAM_BUFFER_NEGOTIATION: Guid = Guid {
            d1: 0x56ED_71A0,
            d2: 0xAF5F,
            d3: 0x11D0,
            d4: [0xB3, 0xF0, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5],
        };
        const AMPROPSETID_PIN: Guid = Guid {
            d1: 0x9B00_F101,
            d2: 0x1567,
            d3: 0x11D1,
            d4: [0xB3, 0xF1, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5],
        };
        const PIN_CATEGORY_CAPTURE: Guid = Guid {
            d1: 0xFB6C_4281,
            d2: 0x0353,
            d3: 0x11D1,
            d4: [0x90, 0x5F, 0x00, 0x00, 0xC0, 0xCC, 0x16, 0xBA],
        };
        const MEDIATYPE_AUDIO: Guid = Guid {
            d1: 0x7364_7561,
            d2: 0x0000,
            d3: 0x0010,
            d4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        };
        #[repr(C)]
        struct AllocatorPropsRaw {
            c_buffers: i32,
            cb_buffer: i32,
            cb_align: i32,
            cb_prefix: i32,
        }

        unsafe fn com_rel(obj: *mut c_void) {
            if !obj.is_null() {
                let vt = *(obj as *const *const *const c_void);
                let f: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vt.add(2));
                f(obj);
            }
        }
        unsafe fn com_add(obj: *mut c_void) -> u32 {
            let vt = *(obj as *const *const *const c_void);
            let f: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vt.add(1));
            f(obj)
        }

        // Minimal in-memory DirectShow IPin + IMemInputPin sink to receive real Video/Audio IMediaSamples.
        #[repr(C)]
        struct TestSink {
            ipin_vt: *const [*const c_void; 18],
            mem_vt: *const [*const c_void; 9],
            refs: std::sync::atomic::AtomicU32,
            accept_subtype: Guid,
            req_audio_hz: u32,
            received_count: std::sync::atomic::AtomicU32,
            last_byte_len: std::sync::atomic::AtomicI32,
            head_magic: std::sync::atomic::AtomicU16,
            has_variance: std::sync::atomic::AtomicBool,
            upstream_pin: Mutex<*mut c_void>,
            allocator: Mutex<*mut c_void>,
        }
        unsafe fn sink_from_mem(this: *mut c_void) -> *mut TestSink {
            (this as *mut u8).sub(std::mem::offset_of!(TestSink, mem_vt)) as *mut TestSink
        }
        unsafe extern "system" fn sink_qi(this: *mut c_void, riid: *const Guid, ppv: *mut *mut c_void) -> i32 {
            let s = this as *mut TestSink;
            if *riid == IID_IUNKNOWN || *riid == IID_IPIN {
                *ppv = &mut (*s).ipin_vt as *mut _ as *mut c_void;
                (*s).refs.fetch_add(1, Ordering::Relaxed);
                0
            } else if *riid == IID_IMEM_INPUT_PIN {
                *ppv = &mut (*s).mem_vt as *mut _ as *mut c_void;
                (*s).refs.fetch_add(1, Ordering::Relaxed);
                0
            } else {
                *ppv = null_mut();
                -2147467262
            }
        }
        unsafe extern "system" fn sink_add_ref(this: *mut c_void) -> u32 {
            (*(this as *mut TestSink)).refs.fetch_add(1, Ordering::Relaxed) + 1
        }
        unsafe extern "system" fn sink_rel(this: *mut c_void) -> u32 {
            let s = this as *mut TestSink;
            let rem = (*s).refs.fetch_sub(1, Ordering::AcqRel) - 1;
            if rem == 0 {
                if let Ok(mut g) = (*s).allocator.lock() {
                    if !g.is_null() {
                        com_rel(*g);
                        *g = null_mut();
                    }
                }
                if let Ok(mut g) = (*s).upstream_pin.lock() {
                    if !g.is_null() {
                        com_rel(*g);
                        *g = null_mut();
                    }
                }
                drop(Box::from_raw(s));
            }
            rem
        }
        unsafe extern "system" fn sink_recv_conn(this: *mut c_void, pin: *mut c_void, mt: *const AmMediaTypeRaw) -> i32 {
            let s = &*(this as *const TestSink);
            if (*mt).subtype != s.accept_subtype {
                return -2147220992;
            }
            if s.req_audio_hz > 0 && !(*mt).pb_format.is_null() && (*mt).cb_format >= 8 {
                let sample_rate = std::ptr::read_unaligned((*mt).pb_format.add(4) as *const u32);
                if sample_rate != s.req_audio_hz {
                    return -2147220992;
                }
            }
            com_add(pin);
            *s.upstream_pin.lock().unwrap() = pin;
            0
        }
        unsafe extern "system" fn sink_disconnect(this: *mut c_void) -> i32 {
            let s = &*(this as *const TestSink);
            let mut g = s.upstream_pin.lock().unwrap();
            if !g.is_null() {
                com_rel(*g);
                *g = null_mut();
            }
            0
        }
        unsafe extern "system" fn sink_q_dir(_this: *mut c_void, dir: *mut i32) -> i32 {
            *dir = 0; // PINDIR_INPUT
            0
        }
        unsafe extern "system" fn sink_ok(_this: *mut c_void) -> i32 { 0 }
        unsafe extern "system" fn sink_notimpl() -> i32 { -2147467263 }
        unsafe extern "system" fn sink_new_seg(_this: *mut c_void, _a: i64, _b: i64, _r: f64) -> i32 { 0 }

        unsafe extern "system" fn mem_qi(this: *mut c_void, riid: *const Guid, ppv: *mut *mut c_void) -> i32 {
            sink_qi(sink_from_mem(this) as *mut c_void, riid, ppv)
        }
        unsafe extern "system" fn mem_add(this: *mut c_void) -> u32 {
            sink_add_ref(sink_from_mem(this) as *mut c_void)
        }
        unsafe extern "system" fn mem_rel(this: *mut c_void) -> u32 {
            sink_rel(sink_from_mem(this) as *mut c_void)
        }
        unsafe extern "system" fn mem_get_alloc(_this: *mut c_void, pp: *mut *mut c_void) -> i32 {
            *pp = null_mut();
            -2147467259 // trigger CLSID_MemoryAllocator fallback path just like OBS/TikTok!
        }
        unsafe extern "system" fn mem_notify_alloc(this: *mut c_void, alloc: *mut c_void, _ro: i32) -> i32 {
            let s = &*sink_from_mem(this);
            com_add(alloc);
            let old = std::mem::replace(&mut *s.allocator.lock().unwrap(), alloc);
            if !old.is_null() {
                com_rel(old);
            }
            0
        }
        unsafe extern "system" fn mem_receive(this: *mut c_void, sample: *mut c_void) -> i32 {
            let s = &*sink_from_mem(this);
            let vt = *(sample as *const *const *const c_void);
            let get_ptr: extern "system" fn(*mut c_void, *mut *mut u8) -> i32 = std::mem::transmute(*vt.add(3));
            let get_len: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vt.add(11));
            let mut ptr: *mut u8 = null_mut();
            let actual = get_len(sample);
            if get_ptr(sample, &mut ptr) >= 0 && !ptr.is_null() && actual > 0 {
                s.last_byte_len.store(actual, Ordering::Relaxed);
                if actual >= 2 {
                    let b0 = *ptr;
                    let b1 = *ptr.add(1);
                    s.head_magic.store(((b0 as u16) << 8) | (b1 as u16), Ordering::Relaxed);
                }
                let sample_bytes = std::slice::from_raw_parts(ptr, (actual as usize).min(1920 * 1080));
                let min_y = *sample_bytes.iter().step_by(97).min().unwrap_or(&0);
                let max_y = *sample_bytes.iter().step_by(97).max().unwrap_or(&0);
                if max_y > min_y {
                    s.has_variance.store(true, Ordering::Relaxed);
                }
            }
            s.received_count.fetch_add(1, Ordering::Relaxed);
            0
        }
        unsafe extern "system" fn mem_can_block(_this: *mut c_void) -> i32 { 0 }

        let sink_ipin_vt: &'static [*const c_void; 18] = Box::leak(Box::new([
            sink_qi as *const c_void, sink_add_ref as *const c_void, sink_rel as *const c_void,
            sink_notimpl as *const c_void, sink_recv_conn as *const c_void, sink_disconnect as *const c_void,
            sink_notimpl as *const c_void, sink_notimpl as *const c_void, sink_notimpl as *const c_void,
            sink_q_dir as *const c_void, sink_notimpl as *const c_void, sink_ok as *const c_void,
            sink_notimpl as *const c_void, sink_notimpl as *const c_void, sink_ok as *const c_void,
            sink_ok as *const c_void, sink_ok as *const c_void, sink_new_seg as *const c_void,
        ]));
        let sink_mem_vt: &'static [*const c_void; 9] = Box::leak(Box::new([
            mem_qi as *const c_void, mem_add as *const c_void, mem_rel as *const c_void,
            mem_get_alloc as *const c_void, mem_notify_alloc as *const c_void, sink_notimpl as *const c_void,
            mem_receive as *const c_void, sink_notimpl as *const c_void, mem_can_block as *const c_void,
        ]));

        let vendor = resolve_vendor_paths();
        assert!(vendor.vcam_dll.exists(), "vcam DLL not found at {}", vendor.vcam_dll.display());
        assert!(vendor.tap_dll.exists(), "tap DLL not found at {}", vendor.tap_dll.display());

        let elevated = crate::win_native::is_process_elevated();
        assert!(
            crate::win_native::register_vcam_dll(&vendor.vcam_dll, elevated)
                .expect("regsvr32 on vcam DLL should succeed"),
            "check_vcam_registered should be true"
        );

        // Verify DirectShow COM enumerator discovers BOTH Video and Audio Capture Card filters.
        unsafe {
            let co = CoInitializeEx(null(), 0);
            let mut dev_enum: *mut c_void = null_mut();
            assert_eq!(
                CoCreateInstance(&CLSID_SYS_DEV_ENUM, null(), 1, &IID_ICREATE_DEV_ENUM, &mut dev_enum),
                0
            );
            let de_vt = *(dev_enum as *const *const *const c_void);
            let create_cat_enum: extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void, u32) -> i32 =
                std::mem::transmute(*de_vt.add(3));

            let find_filter = |category: &Guid, expected_name: &str| -> *mut c_void {
                let mut enum_mon: *mut c_void = null_mut();
                assert_eq!(create_cat_enum(dev_enum, category, &mut enum_mon, 0), 0);
                assert!(!enum_mon.is_null());
                let em_vt = *(enum_mon as *const *const *const c_void);
                let next_fn: extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> i32 =
                    std::mem::transmute(*em_vt.add(3));

                let mut found_filter: *mut c_void = null_mut();
                loop {
                    let mut moniker: *mut c_void = null_mut();
                    let mut fetched = 0u32;
                    if next_fn(enum_mon, 1, &mut moniker, &mut fetched) != 0 || fetched == 0 || moniker.is_null() {
                        break;
                    }
                    let m_vt = *(moniker as *const *const *const c_void);
                    let bind_storage: extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                        std::mem::transmute(*m_vt.add(9));
                    let bind_obj: extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                        std::mem::transmute(*m_vt.add(8));
                    let mut bag: *mut c_void = null_mut();
                    if bind_storage(moniker, null_mut(), null_mut(), &IID_IPROPERTY_BAG, &mut bag) >= 0 && !bag.is_null() {
                        let b_vt = *(bag as *const *const *const c_void);
                        let read_prop: extern "system" fn(*mut c_void, *const u16, *mut Variant, *mut c_void) -> i32 =
                            std::mem::transmute(*b_vt.add(3));
                        let prop_w: Vec<u16> = "FriendlyName\0".encode_utf16().collect();
                        let mut v: Variant = zeroed();
                        if read_prop(bag, prop_w.as_ptr(), &mut v, null_mut()) >= 0 && v.vt == 8 && v.val != 0 {
                            let ptr = v.val as *const u16;
                            let mut n = 0usize;
                            while *ptr.add(n) != 0 && n < 128 { n += 1; }
                            let fname = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, n));
                            if fname == expected_name {
                                assert_eq!(
                                    bind_obj(moniker, null_mut(), null_mut(), &IID_IBASE_FILTER, &mut found_filter),
                                    0
                                );
                            }
                        }
                        VariantClear(&mut v);
                        com_rel(bag);
                    }
                    com_rel(moniker);
                    if !found_filter.is_null() {
                        break;
                    }
                }
                com_rel(enum_mon);
                found_filter
            };

            let video_filter = find_filter(&CLSID_VIDEO_INPUT, "LANStream Capture Card");
            assert!(!video_filter.is_null(), "OBS/TikTok DirectShow must enumerate LANStream Capture Card");
            let audio_filter = find_filter(&CLSID_AUDIO_INPUT, "LANStream Capture Card");
            assert!(!audio_filter.is_null(), "TikTok EnumAudioCapFormatWithDShowName must enumerate LANStream Capture Card");
            com_rel(dev_enum);

            // Verify IAMVideoProcAmp succeeds on Video filter (required by TikTok SetAntiFlickerInCaptureFilter)
            let vf_vt = *(video_filter as *const *const *const c_void);
            let vf_qi: extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 = std::mem::transmute(*vf_vt.add(0));
            let mut proc_amp: *mut c_void = null_mut();
            assert_eq!(vf_qi(video_filter, &IID_IAM_VIDEO_PROC_AMP, &mut proc_amp), 0);
            assert!(!proc_amp.is_null());
            let pa_vt = *(proc_amp as *const *const *const c_void);
            let pa_set: extern "system" fn(*mut c_void, i32, i32, i32) -> i32 = std::mem::transmute(*pa_vt.add(4));
            assert_eq!(pa_set(proc_amp, 10, 2, 2), 0);
            com_rel(proc_amp);

            let enum_pins: extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*vf_vt.add(10));
            let vf_stop: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vf_vt.add(4));
            let vf_run: extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*vf_vt.add(6));

            let mut ep: *mut c_void = null_mut();
            assert_eq!(enum_pins(video_filter, &mut ep), 0);
            let ep_vt = *(ep as *const *const *const c_void);
            let ep_next: extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> i32 =
                std::mem::transmute(*ep_vt.add(3));
            let mut out_pin: *mut c_void = null_mut();
            let mut comp_aud_pin: *mut c_void = null_mut();
            let mut pf = 0u32;
            assert_eq!(ep_next(ep, 1, &mut out_pin, &mut pf), 0);
            assert_eq!(pf, 1);
            assert_eq!(ep_next(ep, 1, &mut comp_aud_pin, &mut pf), 0);
            assert_eq!(pf, 1);
            com_rel(ep);

            // Verify Pin 1 on CLSID_LANSTREAM_VIDEO is a PIN_CATEGORY_CAPTURE + MEDIATYPE_AUDIO pin (TikTok composite mode)
            let ca_vt = *(comp_aud_pin as *const *const *const c_void);
            let ca_qi: extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                std::mem::transmute(*ca_vt.add(0));
            let ca_connect: extern "system" fn(*mut c_void, *mut c_void, *const c_void) -> i32 =
                std::mem::transmute(*ca_vt.add(3));
            let ca_disconnect: extern "system" fn(*mut c_void) -> i32 =
                std::mem::transmute(*ca_vt.add(5));
            let ca_enum_mt: extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
                std::mem::transmute(*ca_vt.add(12));

            let mut ks_ptr: *mut c_void = null_mut();
            assert_eq!(ca_qi(comp_aud_pin, &IID_IKS_PROPERTY_SET, &mut ks_ptr), 0);
            let ks_vt = *(ks_ptr as *const *const *const c_void);
            let ks_get: extern "system" fn(*mut c_void, *const Guid, u32, *mut c_void, u32, *mut c_void, u32, *mut u32) -> i32 =
                std::mem::transmute(*ks_vt.add(4));
            let mut pin_cat = Guid { d1: 0, d2: 0, d3: 0, d4: [0; 8] };
            let mut pin_cat_bytes = 0u32;
            assert_eq!(
                ks_get(
                    ks_ptr,
                    &AMPROPSETID_PIN,
                    0,
                    null_mut(),
                    0,
                    &mut pin_cat as *mut _ as *mut c_void,
                    size_of::<Guid>() as u32,
                    &mut pin_cat_bytes,
                ),
                0
            );
            assert_eq!(pin_cat, PIN_CATEGORY_CAPTURE);
            com_rel(ks_ptr);

            let mut em_ptr: *mut c_void = null_mut();
            assert_eq!(ca_enum_mt(comp_aud_pin, &mut em_ptr), 0);
            let em_vt = *(em_ptr as *const *const *const c_void);
            let em_next: extern "system" fn(*mut c_void, u32, *mut *mut AmMediaTypeRaw, *mut u32) -> i32 =
                std::mem::transmute(*em_vt.add(3));
            let mut amt: *mut AmMediaTypeRaw = null_mut();
            let mut amt_f = 0u32;
            assert_eq!(em_next(em_ptr, 1, &mut amt, &mut amt_f), 0);
            assert_eq!((*amt).majortype, MEDIATYPE_AUDIO);
            if (*amt).cb_format > 0 && !(*amt).pb_format.is_null() {
                CoTaskMemFree((*amt).pb_format as *mut c_void);
            }
            CoTaskMemFree(amt as *mut c_void);
            com_rel(em_ptr);

            let mut bn_ptr: *mut c_void = null_mut();
            assert_eq!(ca_qi(comp_aud_pin, &IID_IAM_BUFFER_NEGOTIATION, &mut bn_ptr), 0);
            let bn_vt = *(bn_ptr as *const *const *const c_void);
            let bn_suggest: extern "system" fn(*mut c_void, *const AllocatorPropsRaw) -> i32 =
                std::mem::transmute(*bn_vt.add(3));
            let req_props = AllocatorPropsRaw {
                c_buffers: 4,
                cb_buffer: 4096,
                cb_align: 1,
                cb_prefix: 0,
            };
            assert_eq!(bn_suggest(bn_ptr, &req_props), 0);
            com_rel(bn_ptr);

            let make_sink = |accept_subtype: Guid, req_audio_hz: u32| -> *mut TestSink {
                Box::into_raw(Box::new(TestSink {
                    ipin_vt: sink_ipin_vt,
                    mem_vt: sink_mem_vt,
                    refs: std::sync::atomic::AtomicU32::new(1),
                    accept_subtype,
                    req_audio_hz,
                    received_count: std::sync::atomic::AtomicU32::new(0),
                    last_byte_len: std::sync::atomic::AtomicI32::new(0),
                    head_magic: std::sync::atomic::AtomicU16::new(0),
                    has_variance: std::sync::atomic::AtomicBool::new(false),
                    upstream_pin: Mutex::new(null_mut()),
                    allocator: Mutex::new(null_mut()),
                }))
            };

            let op_vt = *(out_pin as *const *const *const c_void);
            let op_connect: extern "system" fn(*mut c_void, *mut c_void, *const c_void) -> i32 =
                std::mem::transmute(*op_vt.add(3));
            let op_disconnect: extern "system" fn(*mut c_void) -> i32 =
                std::mem::transmute(*op_vt.add(5));

            // 1. Verify legacy YUY2 and MJPG requests are strictly rejected (pure NV12 60 FPS only)
            let yuy2_sink = make_sink(MEDIASUBTYPE_YUY2, 0);
            assert!(op_connect(out_pin, yuy2_sink as *mut c_void, null()) < 0);
            sink_rel(yuy2_sink as *mut c_void);

            let mjpg_sink = make_sink(MEDIASUBTYPE_MJPG, 0);
            assert!(op_connect(out_pin, mjpg_sink as *mut c_void, null()) < 0);
            sink_rel(mjpg_sink as *mut c_void);

            // 2. Connect NV12 Video Pin 0 AND Composite Audio Pin 1 (44.1 kHz, 4096B) on the SAME video_filter!
            let sink = make_sink(MEDIASUBTYPE_NV12, 0);
            let comp_aud_sink = make_sink(MEDIASUBTYPE_PCM, 44_100);
            assert_eq!(op_connect(out_pin, sink as *mut c_void, null()), 0);
            assert_eq!(ca_connect(comp_aud_pin, comp_aud_sink as *mut c_void, null()), 0);
            assert_eq!(vf_run(video_filter, 0), 0);

            // Verify Audio filter also connects & streams 44100 Hz 2ch PCM (TikTok default)
            let af_vt = *(audio_filter as *const *const *const c_void);
            let a_enum_pins: extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*af_vt.add(10));
            let a_stop: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*af_vt.add(4));
            let a_run: extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*af_vt.add(6));
            let mut aep: *mut c_void = null_mut();
            assert_eq!(a_enum_pins(audio_filter, &mut aep), 0);
            let aep_vt = *(aep as *const *const *const c_void);
            let aep_next: extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> i32 = std::mem::transmute(*aep_vt.add(3));
            let mut a_pin: *mut c_void = null_mut();
            let mut apf = 0u32;
            assert_eq!(aep_next(aep, 1, &mut a_pin, &mut apf), 0);
            com_rel(aep);
            let ap_vt = *(a_pin as *const *const *const c_void);
            let ap_connect: extern "system" fn(*mut c_void, *mut c_void, *const c_void) -> i32 = std::mem::transmute(*ap_vt.add(3));
            let ap_disconnect: extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*ap_vt.add(5));
            let aud_sink = make_sink(MEDIASUBTYPE_PCM, 44_100);
            assert_eq!(ap_connect(a_pin, aud_sink as *mut c_void, null()), 0);
            assert_eq!(a_run(audio_filter, 0), 0);

            // Start Sunshine + Cloaked ReceiverSession over loopback!
            let state_dir = std::env::temp_dir().join("lanstream_vcam_e2e_state");
            let moonlight_state_dir = vendor
                .moonlight_exe
                .parent()
                .map(|p| p.join("Moonlight Game Streaming Project"));
            let _ = fs::remove_dir_all(&state_dir);
            if let Some(ref d) = moonlight_state_dir {
                let _ = fs::remove_dir_all(d);
            }
            fs::create_dir_all(&state_dir).unwrap();

            let hw = detect_gpus_and_displays();
            let sender = SenderSession::start(
                &vendor.sunshine_exe,
                &state_dir,
                "vcam-e2e-host",
                "VCAM-E2E-PC1",
                &hw.primary_gpu,
                60,
                "auto",
                "auto",
                hw.has_nvidia,
                crate::win_native::get_windows_build_number(),
                true,
                "",
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .expect("SenderSession should boot");

            let scanner = Arc::new(Mutex::new(Some(
                ReceiverScanner::start(LAN_DISCOVERY_PORT, LAN_PAIR_PORT).unwrap(),
            )));
            let mut found = None;
            for _ in 0..35 {
                if let Some(h) = scanner.lock().unwrap().as_ref().unwrap().find_by_host_id("vcam-e2e-host") {
                    found = Some(h);
                    break;
                }
                thread::sleep(Duration::from_millis(120));
            }
            let mut host = found.expect("Scanner should find loopback SenderSession");
            host.ip = "127.0.0.1".to_owned();

            let rec = ReceiverSession::start(
                vendor.moonlight_exe.clone(),
                ReceiverLaunchOpts {
                    host,
                    client_name: "VCAM-E2E-PC2".to_owned(),
                    tap_dll: vendor.tap_dll.clone(),
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate_kbps: 20_000,
                    display_mode: "windowed".to_owned(),
                    video_codec: "H.264".to_owned(),
                    audio_device: "vcam".to_owned(),
                    available_audio: vec![],
                    virtual_capture_card: true,
                    force_software_decoder: true,
                    prevent_minimize_freeze: true,
                    auto_reconnect: false,
                },
                Arc::clone(&scanner),
                Arc::new(|_, _| {}),
                Arc::new(|_| {}),
            )
            .expect("ReceiverSession should start headless capture card");

            let reader = lanstream_shm::ShmVideoReader::open_default().unwrap();
            let mut shm_ok = false;
            for _ in 0..240 {
                let tel = reader.peek_telemetry();
                if tel.active && tel.seq >= 15 {
                    shm_ok = true;
                }
                if shm_ok && (*sink).received_count.load(Ordering::Acquire) >= 15 {
                    break;
                }
                thread::sleep(Duration::from_millis(150));
            }
            let pid_after_stream = rec.child_pid();
            let cloak_ok = pid_after_stream
                .map(crate::win_native::inspect_process_windows_cloaked)
                .unwrap_or(false);

            assert!(shm_ok, "ShmVideoReader should see >= 15 live NV12 frames from Moonlight tap");
            assert!(cloak_ok, "Moonlight.exe window must remain 100% cloaked (zero desktop window)");
            assert!(
                (*sink).received_count.load(Ordering::Acquire) >= 10,
                "DirectShow Capture Card output pin must deliver >= 10 IMediaSamples"
            );
            assert_eq!(
                (*sink).last_byte_len.load(Ordering::Acquire),
                (1920 * 1080 * 3) / 2,
                "DirectShow NV12 IMediaSample byte size must equal 1920*1080*3/2"
            );
            assert!(
                (*sink).has_variance.load(Ordering::Acquire),
                "Delivered NV12 frame must contain non-blank pixels from host screen"
            );

            // Deadlock-free Stop < 500ms check + verify both standalone audio and composite Pin 1 audio
            assert!(
                (*comp_aud_sink).received_count.load(Ordering::Acquire) >= 4,
                "Composite video_filter Pin 1 must deliver 44.1kHz PCM samples"
            );
            assert_eq!(
                (*comp_aud_sink).last_byte_len.load(Ordering::Acquire),
                4096,
                "Composite audio pin must honor TikTok 4096-byte (1024-frame) IAMBufferNegotiation chunk size"
            );
            assert!((*aud_sink).received_count.load(Ordering::Acquire) >= 2, "Audio filter must deliver 44.1kHz PCM samples");
            assert_eq!(a_stop(audio_filter), 0);
            assert_eq!(ap_disconnect(a_pin), 0);
            com_rel(a_pin);
            com_rel(audio_filter);
            sink_rel(aud_sink as *mut c_void);

            let t0 = Instant::now();
            assert_eq!(vf_stop(video_filter), 0);
            assert!(t0.elapsed() < Duration::from_millis(500), "DirectShow Stop took {:?}", t0.elapsed());
            assert_eq!(ca_disconnect(comp_aud_pin), 0);
            assert_eq!(op_disconnect(out_pin), 0);
            com_rel(comp_aud_pin);
            com_rel(out_pin);
            com_rel(video_filter);
            sink_rel(comp_aud_sink as *mut c_void);
            sink_rel(sink as *mut c_void);

            let diag_log = std::fs::read_to_string(lanstream_shm::diag_events_file_path()).unwrap_or_default();
            assert!(diag_log.contains("\"VCamFirstFrame\""), "diag_events.jsonl must record VCamFirstFrame");
            assert!(
                diag_log.contains("\"TapUdpRcvBufUpgraded\""),
                "diag_events.jsonl must record TapUdpRcvBufUpgraded (16 MiB SO_RCVBUF)"
            );

            rec.stop();
            assert!(!reader.peek_telemetry().active, "ReceiverSession::stop must mark SHM idle");
            if let Some(sc) = scanner.lock().unwrap().take() {
                sc.stop();
            }
            sender.stop();
            let _ = fs::remove_dir_all(&state_dir);
            if let Some(ref d) = moonlight_state_dir {
                let _ = fs::remove_dir_all(d);
            }
            if co == 0 || co == 1 {
                CoUninitialize();
            }
        }
    }

    unsafe fn assert_mp4_playable_via_mf(saved_mp4: &Path) {
        use windows::core::PCWSTR;
        use windows::Win32::Media::MediaFoundation::{
            IMFSourceReader, MFCreateSourceReaderFromURL, MFShutdown, MFStartup,
            MFSTARTUP_NOSOCKET, MF_MT_FRAME_SIZE, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
            MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        };
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

        let co = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(0x0002_0070, MFSTARTUP_NOSOCKET).expect("MFStartup ok");

        let wide_path: Vec<u16> = saved_mp4
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let reader: IMFSourceReader =
            MFCreateSourceReaderFromURL(PCWSTR(wide_path.as_ptr()), None)
                .expect("Windows MFCreateSourceReaderFromURL must open saved fMP4 cleanly");

        let v_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let a_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let v_mt = reader
            .GetNativeMediaType(v_idx, 0)
            .expect("Video native media type present in MP4");
        let frame_size = v_mt
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .expect("MF_MT_FRAME_SIZE readable");
        let vw = (frame_size >> 32) as u32;
        let vh = (frame_size & 0xFFFF_FFFF) as u32;
        assert_eq!((vw, vh), (1920, 1080), "MP4 video dimensions must be 1920x1080");

        let _a_mt = reader
            .GetNativeMediaType(a_idx, 0)
            .expect("AAC audio native media type present in MP4");

        let mut v_samples_read = 0usize;
        for _ in 0..15 {
            let mut flags = 0u32;
            let mut sample = None;
            reader
                .ReadSample(v_idx, 0, None, Some(&mut flags), None, Some(&mut sample))
                .expect("ReadSample video ok");
            if sample.is_some() {
                v_samples_read += 1;
            }
            if v_samples_read >= 5 {
                break;
            }
        }
        assert!(
            v_samples_read >= 5,
            "Expected >= 5 video samples readable by Windows MF, got {v_samples_read}"
        );

        let mut a_samples_read = 0usize;
        for _ in 0..10 {
            let mut flags = 0u32;
            let mut sample = None;
            reader
                .ReadSample(a_idx, 0, None, Some(&mut flags), None, Some(&mut sample))
                .expect("ReadSample audio ok");
            if sample.is_some() {
                a_samples_read += 1;
            }
            if a_samples_read >= 2 {
                break;
            }
        }
        assert!(
            a_samples_read >= 2,
            "Expected >= 2 AAC audio samples readable by Windows MF, got {a_samples_read}"
        );

        drop(reader);
        let _ = MFShutdown();
        if co.is_ok() {
            CoUninitialize();
        }
    }

    #[test]
    #[ignore]
    fn live_e2e_unlimited_fhd_nas_recording_and_disconnect_finalize() {
        use crate::recorder::{NasVaultServer, RecordTarget, RecorderOpts, RecorderSession};

        let vendor = resolve_vendor_paths();
        assert!(vendor.sunshine_exe.exists(), "sunshine.exe missing");
        assert!(vendor.moonlight_exe.exists(), "moonlight.exe missing");
        assert!(vendor.tap_dll.exists(), "lanstream_tap.dll missing");

        let base = std::env::temp_dir().join("lanstream_live_nas_rec_e2e");
        let vault_dir = base.join("nas_vault");
        let spool_dir = base.join("spool");
        let state_dir = base.join("sender_state");
        let moonlight_state_dir = vendor
            .moonlight_exe
            .parent()
            .map(|p| p.join("Moonlight Game Streaming Project"));

        let _ = fs::remove_dir_all(&base);
        if let Some(ref d) = moonlight_state_dir {
            let _ = fs::remove_dir_all(d);
        }
        fs::create_dir_all(&state_dir).unwrap();

        let nas_srv = NasVaultServer::start(
            vault_dir.clone(),
            "e2e-nas-vault".to_owned(),
            "E2E-NAS-PC3".to_owned(),
            0,
            0,
            0,
            Arc::new(|_| {}),
        )
        .expect("NasVaultServer should start on ephemeral ports");

        let hw = detect_gpus_and_displays();
        let sender = SenderSession::start(
            &vendor.sunshine_exe,
            &state_dir,
            "nas-e2e-host",
            "NAS-E2E-PC1",
            &hw.primary_gpu,
            60,
            "auto",
            "auto",
            hw.has_nvidia,
            crate::win_native::get_windows_build_number(),
            true,
            "",
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .expect("SenderSession should boot");

        let scanner = Arc::new(Mutex::new(Some(
            ReceiverScanner::start(LAN_DISCOVERY_PORT, LAN_PAIR_PORT).unwrap(),
        )));
        let mut found = None;
        for _ in 0..35 {
            if let Some(h) = scanner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .find_by_host_id("nas-e2e-host")
            {
                found = Some(h);
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
        let mut host = found.expect("Scanner should discover loopback SenderSession");
        host.ip = "127.0.0.1".to_owned();

        let recorder = RecorderSession::start(
            RecorderOpts {
                target: RecordTarget::LanStreamNas {
                    endpoint: format!("127.0.0.1:{}", nas_srv.tcp_port),
                },
                min_free_gb: 0,
                split_minutes: 0,
                spool_dir: spool_dir.clone(),
                host_label: "NAS-E2E-PC1".to_owned(),
                wifi_zero_lag_spool: false,
                ..Default::default()
            },
            Arc::new(|_| {}),
        )
        .expect("RecorderSession should arm before stream start");

        let rec = ReceiverSession::start(
            vendor.moonlight_exe.clone(),
            ReceiverLaunchOpts {
                host,
                client_name: "NAS-E2E-PC2".to_owned(),
                tap_dll: vendor.tap_dll.clone(),
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                display_mode: "windowed".to_owned(),
                video_codec: "H.264".to_owned(),
                audio_device: "vcam".to_owned(),
                available_audio: vec![],
                virtual_capture_card: true,
                force_software_decoder: true,
                prevent_minimize_freeze: true,
                auto_reconnect: false,
            },
            Arc::clone(&scanner),
            Arc::new(|_, _| {}),
            Arc::new(|_| {}),
        )
        .expect("ReceiverSession should start");

        let mut captured_live = false;
        for _ in 0..300 {
            let rst = recorder.status();
            let nst = nas_srv.stats();
            if rst.recording && rst.video_frames >= 90 && nst.bytes_received >= 100_000 {
                captured_live = true;
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        assert!(
            captured_live,
            "RecorderSession should capture >= 90 FHD frames (>100KB) into NAS: {:?}",
            recorder.status()
        );

        let rec_st = recorder.status();
        assert_eq!((rec_st.width, rec_st.height), (1920, 1080));
        assert!(!rec_st.using_spool_failover);

        sender.stop();

        let mut finalized_on_disconnect = false;
        for _ in 0..220 {
            let rst = recorder.status();
            let nst = nas_srv.stats();
            if !rst.recording && rst.segments_saved >= 1 && nst.active_streams == 0 && nst.files_saved >= 1 {
                finalized_on_disconnect = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            finalized_on_disconnect,
            "RecorderSession must auto-finalize completed MP4 on Máy 1 disconnect: rec={:?}, nas={:?}",
            recorder.status(),
            nas_srv.stats()
        );

        recorder.stop();
        rec.stop();
        if let Some(sc) = scanner.lock().unwrap().take() {
            sc.stop();
        }
        let nas_stats = nas_srv.stats();
        nas_srv.stop();

        let saved_mp4 = fs::read_dir(&vault_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|s| s.to_str()) == Some("mp4"))
            .expect("Expected saved LANStream_*.mp4 inside NAS vault");
        let meta = fs::metadata(&saved_mp4).unwrap();
        assert!(meta.len() >= 100_000, "Saved MP4 too small: {}", meta.len());
        assert!(nas_stats.files_saved >= 1);

        unsafe {
            assert_mp4_playable_via_mf(&saved_mp4);
        }

        let _ = fs::remove_dir_all(&base);
        if let Some(ref d) = moonlight_state_dir {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    #[ignore]
    fn live_e2e_real_linux_nas_192_168_1_200_if_online() {
        use crate::discovery::{
            probe_manual_nas_ip, NasScanner, LAN_NAS_DISCOVERY_PORT, LAN_NAS_PORT,
        };
        use crate::recorder::{RecordTarget, RecorderOpts, RecorderSession};
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let Ok(probed) = probe_manual_nas_ip("192.168.1.200", LAN_NAS_PORT) else {
            return;
        };
        assert_eq!(probed.host_name, "NAS-N150");

        let nas_scanner = NasScanner::start(LAN_NAS_DISCOVERY_PORT, LAN_NAS_PORT)
            .expect("NasScanner should start");
        let mut udp_discovered = false;
        for _ in 0..30 {
            if nas_scanner
                .nodes()
                .iter()
                .any(|n| n.ip == "192.168.1.200" && n.nas_port == LAN_NAS_PORT)
            {
                udp_discovered = true;
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
        nas_scanner.stop();
        assert!(
            udp_discovered,
            "NasScanner must discover real Linux NAS at 192.168.1.200"
        );

        let vendor = resolve_vendor_paths();
        let base = std::env::temp_dir().join("lanstream_real_linux_nas_e2e");
        let spool_dir = base.join("spool");
        let state_dir = base.join("sender_state");
        let moonlight_state_dir = vendor
            .moonlight_exe
            .parent()
            .map(|p| p.join("Moonlight Game Streaming Project"));
        let _ = fs::remove_dir_all(&base);
        if let Some(ref d) = moonlight_state_dir {
            let _ = fs::remove_dir_all(d);
        }
        fs::create_dir_all(&state_dir).unwrap();

        let hw = detect_gpus_and_displays();
        let sender = SenderSession::start(
            &vendor.sunshine_exe,
            &state_dir,
            "real-nas-e2e-host",
            "REAL-NAS-PC1",
            &hw.primary_gpu,
            60,
            "auto",
            "auto",
            hw.has_nvidia,
            crate::win_native::get_windows_build_number(),
            true,
            "",
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .expect("SenderSession should boot");

        let scanner = Arc::new(Mutex::new(Some(
            ReceiverScanner::start(LAN_DISCOVERY_PORT, LAN_PAIR_PORT).unwrap(),
        )));
        let mut found = None;
        for _ in 0..35 {
            if let Some(h) = scanner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .find_by_host_id("real-nas-e2e-host")
            {
                found = Some(h);
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
        let mut host = found.expect("Scanner should discover loopback SenderSession");
        host.ip = "127.0.0.1".to_owned();

        let recorder = RecorderSession::start(
            RecorderOpts {
                target: RecordTarget::LanStreamNas {
                    endpoint: "192.168.1.200:48197".to_owned(),
                },
                min_free_gb: 0,
                split_minutes: 0,
                spool_dir,
                host_label: "REAL-NAS-PC1".to_owned(),
                wifi_zero_lag_spool: false,
                ..Default::default()
            },
            Arc::new(|_| {}),
        )
        .expect("RecorderSession should arm for real NAS");

        let rec = ReceiverSession::start(
            vendor.moonlight_exe.clone(),
            ReceiverLaunchOpts {
                host,
                client_name: "REAL-NAS-PC2".to_owned(),
                tap_dll: vendor.tap_dll.clone(),
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                display_mode: "windowed".to_owned(),
                video_codec: "H.264".to_owned(),
                audio_device: "vcam".to_owned(),
                available_audio: vec![],
                virtual_capture_card: true,
                force_software_decoder: true,
                prevent_minimize_freeze: true,
                auto_reconnect: false,
            },
            Arc::clone(&scanner),
            Arc::new(|_, _| {}),
            Arc::new(|_| {}),
        )
        .expect("ReceiverSession should start");

        let mut active_file = String::new();
        let mut captured_live = false;
        for _ in 0..300 {
            let rst = recorder.status();
            if rst.recording && rst.video_frames >= 90 && rst.bytes_written >= 100_000 {
                active_file = rst.active_file.clone();
                captured_live = true;
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        assert!(captured_live, "Expected >= 90 live frames sent to 192.168.1.200 NAS: {:?}", recorder.status());
        assert!(!recorder.status().using_spool_failover);

        sender.stop();
        let mut finalized = false;
        for _ in 0..220 {
            let rst = recorder.status();
            if !rst.recording && rst.segments_saved >= 1 {
                finalized = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(finalized, "Expected RecorderSession auto-finalize on disconnect");

        recorder.stop();
        rec.stop();
        if let Some(sc) = scanner.lock().unwrap().take() {
            sc.stop();
        }

        let z_path = Path::new(r"Z:\LANStream").join(&active_file);
        assert!(z_path.exists(), "Recorded MP4 should appear at Z:\\LANStream\\{active_file}");
        let z_meta = fs::metadata(&z_path).unwrap();
        assert!(z_meta.len() >= 100_000);

        unsafe {
            assert_mp4_playable_via_mf(&z_path);
        }

        let http_exchange = |req: &str| -> String {
            let mut s = TcpStream::connect("192.168.1.200:48199").expect("connect :48199 ok");
            s.write_all(req.as_bytes()).unwrap();
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        };

        let list_resp = http_exchange(
            "GET /api/files HTTP/1.1\r\nHost: 192.168.1.200:48199\r\nConnection: close\r\n\r\n",
        );
        assert!(list_resp.contains(&active_file), "HTTP /api/files must list {active_file}");

        let range_req = format!(
            "GET /media/{active_file} HTTP/1.1\r\nHost: 192.168.1.200:48199\r\nRange: bytes=0-1023\r\nConnection: close\r\n\r\n"
        );
        let range_resp = http_exchange(&range_req);
        assert!(
            range_resp.starts_with("HTTP/1.1 206 Partial Content"),
            "Expected HTTP 206 Range reply for {active_file}, got {}",
            range_resp.lines().next().unwrap_or("")
        );

        let lite_req = format!(
            "GET /live-lite/{active_file}?start=0 HTTP/1.1\r\nHost: 192.168.1.200:48199\r\nConnection: close\r\n\r\n"
        );
        let mut lite_sock = TcpStream::connect("192.168.1.200:48199").expect("connect :48199 lite ok");
        let _ = lite_sock.set_read_timeout(Some(Duration::from_secs(6)));
        lite_sock.write_all(lite_req.as_bytes()).unwrap();
        let mut lite_head = Vec::new();
        let mut tmp = [0u8; 4096];
        while lite_head.len() < 8192 {
            match std::io::Read::read(&mut lite_sock, &mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    lite_head.extend_from_slice(&tmp[..n]);
                    if lite_head.windows(4).any(|w| w == b"ftyp") {
                        break;
                    }
                }
            }
        }
        drop(lite_sock);
        assert!(
            lite_head.starts_with(b"HTTP/1.1 200")
                && lite_head.windows(4).any(|w| w == b"ftyp"),
            "Expected HTTP 200 fMP4 from /live-lite/{active_file}, got head len={}",
            lite_head.len()
        );

        let del_req = format!(
            "DELETE /api/files/{active_file} HTTP/1.1\r\nHost: 192.168.1.200:48199\r\nConnection: close\r\n\r\n"
        );
        let del_resp = http_exchange(&del_req);
        assert!(del_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(!z_path.exists(), "Test MP4 cleanup should remove Z:\\LANStream\\{active_file}");

        let _ = fs::remove_dir_all(&base);
        if let Some(ref d) = moonlight_state_dir {
            let _ = fs::remove_dir_all(d);
        }
    }
}
