use crate::discovery::{
    post_auto_pair, DiscoveredHost, ReceiverScanner, SenderHub, SenderMetadata, LAN_DISCOVERY_PORT,
    LAN_PAIR_PORT,
};
use crate::win_native::{
    spawn_pair_window_mask, spawn_receiver_window_guard, winhttp_local_https, JobGuard,
    CREATE_NO_WINDOW,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
}

pub fn resolve_vendor_paths() -> VendorPaths {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("LANStream.exe"));
    let exe_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));

    let find_rel = |rel: &str| -> PathBuf {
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
        exe_dir.join(rel)
    };

    let sunshine_exe = find_rel(r"vendor\streamer\sunshine.exe");
    let moonlight_exe = find_rel(r"vendor\moonlight\Moonlight.exe");

    VendorPaths {
        app_exe: exe_path,
        sunshine_exe,
        moonlight_exe,
    }
}

pub fn get_app_data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("LANStream")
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
        "fec_percentage = 15".to_owned(),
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
) -> Result<(), String> {
    if let Ok((200, body)) = winhttp_local_https(admin_port, "GET", "/api/pin", Some((user, pass)), None, 2500) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(arr) = val.get("pairings").and_then(|v| v.as_array()) {
                if arr.is_empty() {
                    return Err("Chưa thấy yêu cầu ghép nối đang chờ trên Máy 1.".to_owned());
                }
                for entry in arr {
                    let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
                        continue;
                    };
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
                        3000,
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

    let post_body = serde_json::json!({ "pin": pin, "name": client_name }).to_string();
    let (st, resp) = winhttp_local_https(
        admin_port,
        "POST",
        "/api/pin",
        Some((user, pass)),
        Some(&post_body),
        3000,
    )?;
    if !(200..300).contains(&st) {
        return Err(format!("Sunshine /api/pin trả về HTTP {st}: {resp}"));
    }
    Ok(())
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
                for line in reader.lines().map_while(Result::ok) {
                    let low = line.to_ascii_lowercase();
                    if (low.contains("error:") || low.contains("fatal:"))
                        && !low.contains("nvapi")
                        && !low.contains("av1_qsv")
                    {
                        log_cb(format!("[Engine] {line}"));
                    }
                }
            });
        }

        let deadline = Instant::now() + Duration::from_secs(30);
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
                submit_sunshine_pin(admin_port, &pin_user, &pin_pass, pin, client_name)?;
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
) -> Vec<String> {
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
        "hardware".to_owned(),
        "--video-codec".to_owned(),
        video_codec.to_owned(),
        "--audio-on-host".to_owned(),
        "--no-mute-on-focus-loss".to_owned(),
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

fn prune_stale_moonlight_hosts_in_file(ini_path: &Path, host_ip: &str, host_name: &str) -> bool {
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
    let mut before_hosts: Vec<String> = Vec::new();
    let mut hosts_lines: Vec<String> = Vec::new();
    let mut after_hosts: Vec<String> = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        match state {
            ParseState::BeforeHosts => {
                if trimmed.eq_ignore_ascii_case("[hosts]") {
                    found_hosts = true;
                    state = ParseState::InHosts;
                } else {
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
        return false;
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
                        let name_match = !host_name.is_empty()
                            && k == "hostname"
                            && val.eq_ignore_ascii_case(host_name);
                        if ip_match || name_match {
                            matching_indices.insert(idx);
                        }
                    }
                    continue;
                }
            }
        }
        extras.push(line);
    }

    if matching_indices.is_empty() {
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

fn prune_stale_moonlight_hosts(moonlight_exe: &Path, host_ip: &str, host_name: &str) {
    for ini_path in moonlight_ini_paths(moonlight_exe) {
        let _ = prune_stale_moonlight_hosts_in_file(&ini_path, host_ip, host_name);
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

    prune_stale_moonlight_hosts(moonlight_exe, host_ip, host_name);

    on_log("Đang ghép nối tự động qua mạng LAN (không cần gõ PIN)...".to_owned());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(4209);
    let pin = format!("{:04}", 1000 + (nanos % 9000));

    let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
    let mut pair_child = Command::new(moonlight_exe)
        .args(["pair", host_target, "--pin", &pin])
        .current_dir(bin_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Chạy Moonlight pair thất bại: {e}"))?;

    if let Some(ref j) = job {
        j.assign_pid(pair_child.id());
    }

    let mask_stop = Arc::new(AtomicBool::new(false));
    let mask_thread = spawn_pair_window_mask(pair_child.id(), Arc::clone(&mask_stop));

    let retry_delays_ms = [450u64, 800, 1100, 1400, 1800];
    let mut last_err = "Chưa thấy phản hồi ghép nối từ Máy 1.".to_owned();
    let mut paired_ok = false;

    for delay in retry_delays_ms {
        thread::sleep(Duration::from_millis(delay));
        match post_auto_pair(host_ip, pair_port, &pin, client_name) {
            Ok(()) => {
                for _ in 0..6 {
                    thread::sleep(Duration::from_millis(450));
                    if list_moonlight_apps(moonlight_exe, host_target).is_ok() {
                        paired_ok = true;
                        break;
                    }
                }
                if paired_ok {
                    break;
                }
            }
            Err(e) => {
                last_err = e;
            }
        }
    }

    mask_stop.store(true, Ordering::Relaxed);
    let _ = mask_thread.join();
    let _ = pair_child.kill();
    let _ = pair_child.wait();

    if paired_ok {
        Ok(())
    } else {
        Err(last_err)
    }
}

#[derive(Clone)]
pub struct ReceiverLaunchOpts {
    pub host: DiscoveredHost,
    pub client_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub display_mode: String,
    pub video_codec: String,
    pub audio_device: String,
    pub available_audio: Vec<String>,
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
                );

                let bin_dir = moonlight_exe.parent().unwrap_or_else(|| Path::new("."));
                let mut cmd = Command::new(&moonlight_exe);
                cmd.args(&args).current_dir(bin_dir);
                if active_audio != "Loa mặc định Windows" {
                    cmd.env("SDL_AUDIO_DEVICE_NAME", &active_audio);
                } else {
                    cmd.env_remove("SDL_AUDIO_DEVICE_NAME");
                }

                on_log(format!(
                    "Mở cửa sổ \"{RECEIVER_FEED_TITLE}\" ({}x{} @ {} FPS | {}) -> Âm thanh: {active_audio}",
                    opts.width, opts.height, opts.fps, opts.video_codec
                ));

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
                        let w_thread = spawn_receiver_window_guard(
                            pid,
                            RECEIVER_FEED_TITLE.to_owned(),
                            opts.prevent_minimize_freeze,
                            Arc::clone(&w_stop),
                        );

                        on_status(true, format!("{} -> {}", active_host.ip, active_audio));

                        loop {
                            if sup_stop.load(Ordering::Relaxed) {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            if let Ok(Some(_)) = child.try_wait() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(250));
                        }

                        w_stop.store(true, Ordering::Relaxed);
                        let _ = w_thread.join();
                        if let Ok(mut guard) = sup_pid.lock() {
                            *guard = None;
                        }
                    }
                    Err(e) => {
                        on_log(format!("Lỗi mở cửa sổ thu hình: {e}"));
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

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.supervisor.take() {
            let _ = h.join();
        }
        if let Ok(mut g) = self.child_pid_slot.lock() {
            *g = None;
        }
    }
}

fn resolve_audio_selection(
    requested: &str,
    endpoints: &[String],
    on_log: &Arc<dyn Fn(String) + Send + Sync>,
) -> String {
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
        assert!(win10_nv.contains("nvenc_preset = 1\n"));
        assert!(win10_nv.contains("nvenc_twopass = disabled\n"));
        assert!(win10_nv.contains("nvenc_spatial_aq = disabled\n"));
        assert!(win10_nv.contains("nvenc_realtime_hags = enabled\n"));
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
        assert!(win11_intel.contains("lan_encryption_mode = 0\n"));
        assert!(win11_intel.contains("wan_encryption_mode = 0\n"));
        assert!(!win11_intel.contains("encoder = nvenc"));
    }

    #[test]
    fn moonlight_args_include_host_audio_no_mute_and_hardware_decoder() {
        let target = build_host_target("192.168.1.50", 47989);
        assert_eq!(target, "192.168.1.50");
        assert_eq!(build_host_target("192.168.1.50", 48189), "192.168.1.50:48189");

        let args = build_moonlight_stream_args(&target, 1920, 1080, 60, 50000, "windowed", "H.264");
        assert!(args.contains(&"--audio-on-host".to_owned()));
        assert!(args.contains(&"--no-mute-on-focus-loss".to_owned()));
        assert!(args.contains(&"1392".to_owned()));
        assert!(args.contains(&"hardware".to_owned()));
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
size=3
2\\hostname=OTHER-HOST
2\\localaddress=192.168.1.99
2\\manualaddress=192.168.1.99
2\\srvcert=@ByteArray(KEEP_CERT)
2\\apps\\1\\name=Desktop
3\\hostname=OLD-NAME
3\\manualaddress=127.0.0.1
3\\srvcert=@ByteArray(STALE_CERT)

[gcmapping]
size=0
";
        fs::write(&ini_path, sample).unwrap();

        assert!(prune_stale_moonlight_hosts_in_file(
            &ini_path,
            "127.0.0.1",
            "RUST-E2E-PC1"
        ));
        let updated = fs::read_to_string(&ini_path).unwrap();
        assert!(updated.contains("uniqueid=e11ac87f59e38359"));
        assert!(updated.contains("size=1"));
        assert!(updated.contains("1\\hostname=OTHER-HOST"));
        assert!(updated.contains("1\\srvcert=@ByteArray(KEEP_CERT)"));
        assert!(updated.contains("1\\apps\\1\\name=Desktop"));
        assert!(!updated.contains("RUST-E2E-PC1"));
        assert!(!updated.contains("127.0.0.1"));
        assert!(!updated.contains("STALE_CERT"));
        assert!(updated.contains("[gcmapping]"));

        assert!(!prune_stale_moonlight_hosts_in_file(
            &ini_path,
            "127.0.0.1",
            "RUST-E2E-PC1"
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
}
