#![cfg_attr(not(test), windows_subsystem = "windows")]

mod discovery;
mod engine;
mod telemetry;
mod theme;
mod transport;
mod updater;
mod win_native;

use discovery::{
    now_epoch_ms, probe_manual_ip, DiscoveredHost, ReceiverScanner, LAN_DISCOVERY_PORT,
    LAN_PAIR_PORT,
};
use eframe::egui::{
    self, Align, ComboBox, Event, Frame, Grid, Key, Layout, Margin, RichText, Rounding,
    ScrollArea, Stroke, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};
use engine::{
    get_app_data_dir, resolve_capture_method, resolve_encoder_method, resolve_vendor_paths,
    ReceiverLaunchOpts, ReceiverSession, SenderSession, VendorPaths,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use theme::{
    apply_graphite_visuals, compact_button, draw_h_rule, draw_kv_table, draw_led,
    install_vietnamese_fonts, ip_pill_button, pane_frame, primary_button, save_color_image_png,
    secondary_button, stop_button, table_frame, truncate_text, well_frame, ACCENT, AMBER, BG,
    DECK, FG, FG_DIM, FG_MUTE, HAIR, OK, PANEL, PANEL_HI, RADIUS_CTRL, RED, RED_TEXT, WELL,
};
use win_native::{
    check_firewall_ready, check_vcam_registered, detect_gpus_and_displays,
    get_windows_build_number, install_firewall_rules, is_process_elevated,
    list_audio_render_endpoints, list_lan_interfaces, pick_preferred_vb_cable, register_vcam_dll,
    GpuDisplayReport, LanInterface, SingleInstanceGuard,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TabMode {
    Sender,
    Receiver,
}

fn default_resolution() -> String {
    "1920x1080".to_owned()
}

fn default_fps() -> u32 {
    60
}

fn default_bitrate_mbps() -> u32 {
    50
}

fn default_audio_device() -> String {
    "vcam".to_owned()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppSettings {
    mode: TabMode,
    #[serde(default)]
    host_id: String,
    #[serde(default)]
    output_name: String,
    #[serde(default = "default_resolution")]
    resolution: String,
    #[serde(default = "default_fps")]
    fps: u32,
    #[serde(default = "default_bitrate_mbps")]
    bitrate_mbps: u32,
    #[serde(default = "default_audio_device")]
    audio_device: String,
    #[serde(default)]
    manual_ip: String,
    #[serde(default)]
    auto_start_sender: bool,
    #[serde(default = "default_true")]
    virtual_capture_card: bool,
    #[serde(default)]
    transport_mode: transport::TransportMode,
}

#[derive(Debug, Clone)]
struct SystemSnapshot {
    win_build: u32,
    elevated: bool,
    firewall_ready: bool,
    vcam_ready: bool,
    hw: GpuDisplayReport,
    nics: Vec<LanInterface>,
    audio_endpoints: Vec<String>,
    vb_cable: Option<String>,
}

impl SystemSnapshot {
    fn collect() -> Self {
        let win_build = get_windows_build_number();
        let elevated = is_process_elevated();
        let firewall_ready = check_firewall_ready();
        let vcam_ready = check_vcam_registered();
        let hw = detect_gpus_and_displays();
        let nics = list_lan_interfaces();
        let audio_endpoints = list_audio_render_endpoints();
        let vb_cable = pick_preferred_vb_cable(&audio_endpoints);
        Self {
            win_build,
            elevated,
            firewall_ready,
            vcam_ready,
            hw,
            nics,
            audio_endpoints,
            vb_cable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateUiState {
    Idle,
    Checking { manual: bool },
    UpToDate,
    Available(updater::ReleaseInfo),
    Downloading { version: String, percent: u8 },
    Applying,
}

enum UiEvent {
    Log(String),
    Error(String),
    CapabilitiesRefreshed(SystemSnapshot),
    FirewallDone {
        result: Result<bool, String>,
        silent: bool,
    },
    VcamRegistered {
        result: Result<bool, String>,
        silent: bool,
    },
    SenderStarted(u16, SenderSession),
    SenderFailed(String),
    SenderStopped,
    SenderPaired(String),
    ManualHostFound(DiscoveredHost),
    ReceiverStarted(ReceiverSession),
    ReceiverFailed(String),
    ReceiverStatus(bool, String),
    ReceiverStopped,
    UpdateChecked {
        outcome: updater::UpdateCheckOutcome,
        manual: bool,
    },
    UpdateDownloadProgress {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    UpdateReadyToApply(PathBuf),
    UpdateFailed(String),
    TelemetryFlushed(Result<usize, String>),
    HostIssueUpdated(Option<String>),
}

struct CliArgs {
    smoke_test: bool,
    send_diag_test: bool,
    status_file: Option<PathBuf>,
    screenshot_dir: Option<PathBuf>,
    mode_override: Option<TabMode>,
}

fn parse_cli() -> CliArgs {
    let mut args = CliArgs {
        smoke_test: false,
        send_diag_test: false,
        status_file: None,
        screenshot_dir: None,
        mode_override: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if arg == "--smoke-test" {
            args.smoke_test = true;
        } else if arg == "--send-diag-test" {
            args.send_diag_test = true;
        } else if let Some(v) = arg.strip_prefix("--status-file=") {
            args.status_file = Some(PathBuf::from(v));
        } else if let Some(v) = arg.strip_prefix("--screenshot-test=") {
            args.screenshot_dir = Some(PathBuf::from(v));
        } else if arg == "--screenshot-test" {
            if let Some(v) = it.next() {
                args.screenshot_dir = Some(PathBuf::from(v));
            }
        } else if arg == "--mode=sender" {
            args.mode_override = Some(TabMode::Sender);
        } else if arg == "--mode=receiver" {
            args.mode_override = Some(TabMode::Receiver);
        }
    }
    args
}

fn local_computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "LANStream-PC".to_owned())
}

fn load_or_default_settings(caps: &SystemSnapshot, mode_override: Option<TabMode>) -> AppSettings {
    let path = get_app_data_dir().join("settings.json");
    let has_wired = caps.nics.iter().any(|n| n.kind != win_native::NicKind::Wifi);
    let default_host_id = format!("ls-{}-{:x}", std::process::id(), now_epoch_ms());

    let mut cfg = AppSettings {
        mode: if caps.hw.has_nvidia {
            TabMode::Sender
        } else {
            TabMode::Receiver
        },
        host_id: default_host_id.clone(),
        output_name: String::new(),
        resolution: default_resolution(),
        fps: default_fps(),
        bitrate_mbps: if has_wired { 50 } else { 35 },
        audio_device: default_audio_device(),
        manual_ip: String::new(),
        auto_start_sender: false,
        virtual_capture_card: true,
        transport_mode: transport::TransportMode::default(),
    };

    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(saved) = serde_json::from_str::<AppSettings>(&raw) {
            cfg = saved;
            if !raw.contains("virtual_capture_card") {
                cfg.virtual_capture_card = true;
                cfg.audio_device = default_audio_device();
            }
            if cfg.host_id.trim().is_empty() {
                cfg.host_id = default_host_id;
            }
            if cfg.manual_ip.trim().is_empty() {
                if let transport::TransportMode::OnlineDirect { ref endpoint } = cfg.transport_mode
                {
                    let trimmed = endpoint.trim();
                    if !trimmed.is_empty() {
                        cfg.manual_ip = trimmed.to_owned();
                    }
                }
            }
            if cfg.audio_device != "vcam"
                && cfg.audio_device != "default"
                && (cfg.audio_device.is_empty() || !caps.audio_endpoints.contains(&cfg.audio_device))
            {
                cfg.audio_device = caps
                    .vb_cable
                    .clone()
                    .unwrap_or_else(default_audio_device);
            }
            if caps.hw.displays.len() <= 1
                || (!cfg.output_name.is_empty()
                    && !caps
                        .hw
                        .displays
                        .iter()
                        .any(|d| d.device_name == cfg.output_name))
            {
                cfg.output_name.clear();
            }
        }
    }

    if let Some(m) = mode_override {
        cfg.mode = m;
    }
    cfg
}

fn save_settings(cfg: &AppSettings) {
    let dir = get_app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(dir.join("settings.json"), json);
    }
}

fn resolve_target_install_dir(app_exe: &Path) -> PathBuf {
    if let Some(parent) = app_exe.parent() {
        if parent
            .join("vendor")
            .join("streamer")
            .join("sunshine.exe")
            .exists()
        {
            return parent.to_path_buf();
        }
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Programs")
        .join("LANStream")
}

struct ScreenshotState {
    dir: PathBuf,
    step: u8,
    frames_waited: u8,
    waiting_shot: bool,
}

struct LanStreamApp {
    vendor: VendorPaths,
    caps: SystemSnapshot,
    settings: AppSettings,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    sender_session: Option<SenderSession>,
    sender_busy: bool,
    sender_port: u16,
    paired_count: u32,
    last_paired_client: String,
    scanner: Arc<Mutex<Option<ReceiverScanner>>>,
    discovered_hosts: Vec<DiscoveredHost>,
    selected_host_key: String,
    receiver_session: Option<ReceiverSession>,
    receiver_busy: bool,
    receiver_connected: bool,
    receiver_status_detail: String,
    shm_reader: Option<lanstream_shm::ShmVideoReader>,
    vcam_telemetry: lanstream_shm::VideoTelemetry,
    logs: Vec<String>,
    banner_error: Option<String>,
    update_state: UpdateUiState,
    telemetry: Option<telemetry::TelemetryClient>,
    host_issue: Option<String>,
    telemetry_sending: bool,
    last_status_push_ms: u64,
    smoke_mode: bool,
    status_file: Option<PathBuf>,
    smoke_frames: u8,
    screenshot: Option<ScreenshotState>,
}

fn build_snapshot_from(
    caps: &SystemSnapshot,
    mode: TabMode,
    vcam_tel: &lanstream_shm::VideoTelemetry,
    host_issue: Option<String>,
) -> telemetry::HostStatusSnapshot {
    telemetry::HostStatusSnapshot {
        host: local_computer_name(),
        role: match mode {
            TabMode::Sender => "sender".to_owned(),
            TabMode::Receiver => "receiver".to_owned(),
        },
        app_version: updater::APP_VERSION.to_owned(),
        vcam_registered: caps.vcam_ready,
        shm_active: vcam_tel.active,
        shm_fps: if vcam_tel.active { vcam_tel.fps } else { 0 },
        shm_width: if vcam_tel.active { vcam_tel.width } else { 0 },
        shm_height: if vcam_tel.active { vcam_tel.height } else { 0 },
        gpu: caps.hw.primary_gpu.clone(),
        host_issue,
    }
}

impl LanStreamApp {
    fn new(cc: &eframe::CreationContext<'_>, cli: CliArgs) -> Self {
        install_vietnamese_fonts(&cc.egui_ctx);
        apply_graphite_visuals(&cc.egui_ctx);

        let vendor = resolve_vendor_paths();
        let caps = SystemSnapshot::collect();
        let settings = load_or_default_settings(&caps, cli.mode_override);
        let (tx, rx) = mpsc::channel();
        let scanner = Arc::new(Mutex::new(None));

        let mut app = Self {
            vendor,
            caps,
            settings,
            tx,
            rx,
            sender_session: None,
            sender_busy: false,
            sender_port: 47989,
            paired_count: 0,
            last_paired_client: String::new(),
            scanner,
            discovered_hosts: Vec::new(),
            selected_host_key: String::new(),
            receiver_session: None,
            receiver_busy: false,
            receiver_connected: false,
            receiver_status_detail: "Sẵn sàng".to_owned(),
            shm_reader: lanstream_shm::ShmVideoReader::open_default().ok(),
            vcam_telemetry: lanstream_shm::VideoTelemetry::default(),
            logs: Vec::new(),
            banner_error: None,
            update_state: UpdateUiState::Idle,
            telemetry: None,
            host_issue: None,
            telemetry_sending: false,
            last_status_push_ms: 0,
            smoke_mode: cli.smoke_test,
            status_file: cli.status_file,
            smoke_frames: 0,
            screenshot: cli.screenshot_dir.map(|dir| ScreenshotState {
                dir,
                step: 0,
                frames_waited: 0,
                waiting_shot: false,
            }),
        };

        if !app.smoke_mode && app.screenshot.is_none() {
            let init_snap = build_snapshot_from(
                &app.caps,
                app.settings.mode,
                &app.vcam_telemetry,
                None,
            );
            let tx_issue = app.tx.clone();
            let tc = telemetry::TelemetryClient::start(init_snap, move |issue| {
                let _ = tx_issue.send(UiEvent::HostIssueUpdated(issue));
            });
            tc.record_event(
                "INFO",
                "lanstream_app",
                "AppStarted",
                &format!(
                    "LANStream v{} started (GPU={} vcam={} fw={})",
                    updater::APP_VERSION,
                    app.caps.hw.primary_gpu,
                    app.caps.vcam_ready,
                    app.caps.firewall_ready
                ),
                serde_json::json!({
                    "gpu": app.caps.hw.primary_gpu,
                    "win_build": app.caps.win_build,
                    "vcam_ready": app.caps.vcam_ready,
                    "firewall_ready": app.caps.firewall_ready
                }),
            );
            app.telemetry = Some(tc);

            if !app.caps.firewall_ready && app.caps.elevated {
                app.spawn_install_firewall(true);
            }
            if !app.caps.vcam_ready && app.caps.elevated {
                app.spawn_register_vcam(true);
            }
            if app.settings.mode == TabMode::Receiver {
                app.ensure_scanner_started();
            }
            app.spawn_update_check(false);
            if app.settings.mode == TabMode::Sender && app.settings.auto_start_sender {
                app.start_sender();
            }
        }
        app.push_log(format!(
            "Sẵn sàng | GPU: {} | {} Hz | OS Build {}",
            app.caps.hw.primary_gpu, app.caps.hw.max_refresh_hz, app.caps.win_build
        ));
        app
    }

    fn build_telemetry_status(&self) -> telemetry::HostStatusSnapshot {
        build_snapshot_from(
            &self.caps,
            self.settings.mode,
            &self.vcam_telemetry,
            self.host_issue.clone(),
        )
    }

    fn send_manual_diag_snapshot(&mut self) {
        if self.telemetry_sending {
            return;
        }
        self.telemetry_sending = true;
        let status = self.build_telemetry_status();
        let tx = self.tx.clone();
        let recent_logs: Vec<String> = self.logs.iter().rev().take(25).cloned().collect();
        let extra = vec![telemetry::PendingDiagEvent {
            ts_ms: now_epoch_ms(),
            source: "lanstream_app".to_owned(),
            host_process: "LANStream.exe".to_owned(),
            level: "INFO".to_owned(),
            event: "ManualDiagSnapshot".to_owned(),
            message: format!(
                "User clicked Gui Loi (vcam={} shm={}x{}@{})",
                status.vcam_registered, status.shm_width, status.shm_height, status.shm_fps
            ),
            details: serde_json::json!({
                "recent_logs": recent_logs,
                "firewall_ready": self.caps.firewall_ready,
                "receiver_connected": self.receiver_connected,
                "sender_active": self.sender_session.is_some()
            }),
        }];

        if let Some(ref tc) = self.telemetry {
            tc.update_status(status);
            tc.flush_now(extra, move |res| {
                let _ = tx.send(UiEvent::TelemetryFlushed(res));
            });
        } else {
            thread::spawn(move || {
                let res = telemetry::send_snapshot_sync(status, extra);
                let _ = tx.send(UiEvent::TelemetryFlushed(res));
            });
        }
    }

    fn record_error_telemetry(&self, event: &str, err: &str) {
        if let Some(ref tc) = self.telemetry {
            tc.record_event(
                "ERROR",
                "lanstream_app",
                event,
                err,
                serde_json::json!({
                    "role": match self.settings.mode {
                        TabMode::Sender => "sender",
                        TabMode::Receiver => "receiver",
                    }
                }),
            );
        }
    }

    fn push_log(&mut self, msg: String) {
        let now_s = now_epoch_ms() / 1000;
        let h = (now_s / 3600) % 24;
        let m = (now_s / 60) % 60;
        let s = now_s % 60;
        if let Some(ref tc) = self.telemetry {
            let lower = msg.to_lowercase();
            let lvl = if lower.contains("thất bại") || lower.contains("lỗi") || lower.contains("treo") {
                "WARN"
            } else {
                "INFO"
            };
            tc.record_event(lvl, "lanstream_app", "AppLog", &msg, serde_json::json!({}));
        }
        self.logs.push(format!("[{h:02}:{m:02}:{s:02}] {msg}"));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    fn ensure_scanner_started(&mut self) {
        if let Ok(mut guard) = self.scanner.lock() {
            if guard.is_none() {
                if let Ok(sc) = ReceiverScanner::start(LAN_DISCOVERY_PORT, LAN_PAIR_PORT) {
                    *guard = Some(sc);
                }
            }
        }
    }

    fn sync_discovered_hosts(&mut self) {
        if let Ok(guard) = self.scanner.lock() {
            if let Some(ref sc) = *guard {
                self.discovered_hosts = sc.hosts();
                let still_exists = self
                    .discovered_hosts
                    .iter()
                    .any(|h| format!("{}:{}", h.ip, h.stream_port) == self.selected_host_key);
                if !still_exists {
                    self.selected_host_key = self
                        .discovered_hosts
                        .first()
                        .map(|h| format!("{}:{}", h.ip, h.stream_port))
                        .unwrap_or_default();
                }
            }
        }
    }

    fn selected_host(&self) -> Option<DiscoveredHost> {
        self.discovered_hosts
            .iter()
            .find(|h| format!("{}:{}", h.ip, h.stream_port) == self.selected_host_key)
            .cloned()
            .or_else(|| self.discovered_hosts.first().cloned())
    }

    fn spawn_refresh_caps(&mut self) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let caps = SystemSnapshot::collect();
            let _ = tx.send(UiEvent::CapabilitiesRefreshed(caps));
        });
    }

    fn spawn_install_firewall(&mut self, silent: bool) {
        let tx = self.tx.clone();
        let app_exe = self.vendor.app_exe.clone();
        let sun_exe = self.vendor.sunshine_exe.clone();
        let moon_exe = self.vendor.moonlight_exe.clone();
        let elevated = self.caps.elevated;
        thread::spawn(move || {
            let result = install_firewall_rules(&app_exe, &sun_exe, &moon_exe, elevated);
            let _ = tx.send(UiEvent::FirewallDone { result, silent });
        });
    }

    fn spawn_register_vcam(&mut self, silent: bool) {
        let tx = self.tx.clone();
        let vcam_dll = self.vendor.vcam_dll.clone();
        let elevated = self.caps.elevated;
        thread::spawn(move || {
            let result = register_vcam_dll(&vcam_dll, elevated);
            let _ = tx.send(UiEvent::VcamRegistered { result, silent });
        });
    }

    fn spawn_update_check(&mut self, manual: bool) {
        if matches!(
            self.update_state,
            UpdateUiState::Downloading { .. } | UpdateUiState::Applying
        ) {
            return;
        }
        if manual && matches!(self.update_state, UpdateUiState::Checking { manual: true }) {
            return;
        }
        self.update_state = UpdateUiState::Checking { manual };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let outcome = updater::check_github_update();
            let _ = tx.send(UiEvent::UpdateChecked { outcome, manual });
        });
    }

    fn start_update_download(&mut self, info: updater::ReleaseInfo) {
        if matches!(
            self.update_state,
            UpdateUiState::Downloading { .. } | UpdateUiState::Applying
        ) {
            return;
        }
        let ver = info.version.trim_start_matches(['v', 'V']).to_owned();
        self.banner_error = None;
        self.update_state = UpdateUiState::Downloading {
            version: ver.clone(),
            percent: 0,
        };
        self.push_log(format!("Đang tải bản cập nhật v{ver}..."));

        let tx = self.tx.clone();
        thread::spawn(move || {
            let last_pct = AtomicU8::new(0);
            let res = updater::download_update_installer(&info, &|downloaded, total| {
                let pct = match total {
                    Some(t) if t > 0 => ((downloaded.saturating_mul(100)) / t).min(100) as u8,
                    _ => 0,
                };
                let prev = last_pct.load(Ordering::Relaxed);
                if pct != prev {
                    last_pct.store(pct, Ordering::Relaxed);
                    let _ = tx.send(UiEvent::UpdateDownloadProgress {
                        version: ver.clone(),
                        downloaded,
                        total,
                    });
                }
            });
            match res {
                Ok(path) => {
                    let _ = tx.send(UiEvent::UpdateReadyToApply(path));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::UpdateFailed(e));
                }
            }
        });
    }

    fn apply_downloaded_update(&mut self, ctx: &egui::Context, installer_path: PathBuf) {
        self.update_state = UpdateUiState::Applying;
        if let Some(sess) = self.receiver_session.take() {
            sess.stop();
        }
        self.receiver_busy = false;
        self.receiver_connected = false;
        self.receiver_status_detail = "Sẵn sàng".to_owned();

        if let Some(sess) = self.sender_session.take() {
            sess.stop();
        }
        self.sender_busy = false;

        if let Ok(mut guard) = self.scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }

        let target_install_dir = resolve_target_install_dir(&self.vendor.app_exe);
        match updater::spawn_self_update_and_relaunch(&installer_path, &target_install_dir) {
            Ok(()) => {
                save_settings(&self.settings);
                self.push_log("Đang cài đặt bản cập nhật và khởi động lại...".to_owned());
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Err(e) => {
                self.banner_error = Some(e);
                self.update_state = UpdateUiState::Idle;
            }
        }
    }

    fn start_sender(&mut self) {
        if self.sender_busy || self.sender_session.is_some() {
            return;
        }

        self.banner_error = None;
        self.sender_busy = true;
        save_settings(&self.settings);

        let tx = self.tx.clone();
        let sunshine_exe = self.vendor.sunshine_exe.clone();
        let state_dir = get_app_data_dir().join("sender-engine");
        let host_id = self.settings.host_id.clone();
        let host_name = local_computer_name();
        let output_name = if self.caps.hw.displays.len() > 1 {
            self.settings.output_name.clone()
        } else {
            String::new()
        };
        let caps = self.caps.clone();

        thread::spawn(move || {
            let log_tx = tx.clone();
            let pair_tx = tx.clone();
            let res = SenderSession::start(
                &sunshine_exe,
                &state_dir,
                &host_id,
                &host_name,
                &caps.hw.primary_gpu,
                caps.hw.max_refresh_hz,
                "auto",
                "auto",
                caps.hw.has_nvidia,
                caps.win_build,
                true,
                &output_name,
                Arc::new(move |who| {
                    let _ = pair_tx.send(UiEvent::SenderPaired(who));
                }),
                Arc::new(move |m| {
                    let _ = log_tx.send(UiEvent::Log(m));
                }),
            );
            match res {
                Ok(sess) => {
                    let p = sess.stream_port;
                    let _ = tx.send(UiEvent::SenderStarted(p, sess));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::SenderFailed(e));
                }
            }
        });
    }

    fn stop_sender(&mut self) {
        if let Some(sess) = self.sender_session.take() {
            let tx = self.tx.clone();
            self.sender_busy = true;
            thread::spawn(move || {
                sess.stop();
                let _ = tx.send(UiEvent::SenderStopped);
            });
        }
    }

    fn probe_manual_ip_async(&mut self) {
        let ip = self.settings.manual_ip.trim().to_owned();
        if ip.is_empty() {
            self.banner_error =
                Some("Nhập địa chỉ IP LAN của Máy 1 (VD: 192.168.1.50).".to_owned());
            return;
        }
        self.banner_error = None;
        save_settings(&self.settings);
        let tx = self.tx.clone();
        thread::spawn(move || match probe_manual_ip(&ip, LAN_PAIR_PORT) {
            Ok(h) => {
                let _ = tx.send(UiEvent::Log(format!(
                    "Tìm thấy Máy 1 tại {}: {} ({})",
                    h.ip, h.host_name, h.gpu_name
                )));
                let _ = tx.send(UiEvent::ManualHostFound(h));
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(e));
            }
        });
    }

    fn start_receiver(&mut self) {
        if self.receiver_busy || self.receiver_session.is_some() {
            return;
        }
        let host_opt = self.selected_host();
        if host_opt.is_none() && self.settings.manual_ip.trim().is_empty() {
            self.banner_error =
                Some("Chưa chọn Máy 1 đang phát hoặc chưa nhập IP thủ công.".to_owned());
            return;
        }

        self.banner_error = None;
        self.receiver_busy = true;
        self.receiver_status_detail = "Đang kết nối...".to_owned();
        save_settings(&self.settings);

        let tx = self.tx.clone();
        let moon_exe = self.vendor.moonlight_exe.clone();
        let tap_dll = self.vendor.tap_dll.clone();
        let cfg = self.settings.clone();
        let client_name = local_computer_name();
        let available_audio = self.caps.audio_endpoints.clone();
        let scanner = Arc::clone(&self.scanner);

        thread::spawn(move || {
            let target_host = match host_opt {
                Some(h) => h,
                None => match probe_manual_ip(cfg.manual_ip.trim(), LAN_PAIR_PORT) {
                    Ok(h) => {
                        let _ = tx.send(UiEvent::ManualHostFound(h.clone()));
                        h
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::ReceiverFailed(e));
                        return;
                    }
                },
            };

            let mut parts = cfg.resolution.split('x');
            let width = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1920);
            let height = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1080);

            let status_tx = tx.clone();
            let log_tx = tx.clone();

            let res = ReceiverSession::start(
                moon_exe,
                ReceiverLaunchOpts {
                    host: target_host,
                    client_name,
                    tap_dll,
                    width,
                    height,
                    fps: cfg.fps,
                    bitrate_kbps: cfg.bitrate_mbps * 1000,
                    display_mode: "windowed".to_owned(),
                    video_codec: "H.264".to_owned(),
                    audio_device: cfg.audio_device.clone(),
                    available_audio,
                    virtual_capture_card: cfg.virtual_capture_card,
                    prevent_minimize_freeze: true,
                    auto_reconnect: true,
                },
                scanner,
                Arc::new(move |connected, detail| {
                    let _ = status_tx.send(UiEvent::ReceiverStatus(connected, detail));
                }),
                Arc::new(move |m| {
                    let _ = log_tx.send(UiEvent::Log(m));
                }),
            );

            match res {
                Ok(sess) => {
                    let _ = tx.send(UiEvent::ReceiverStarted(sess));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::ReceiverFailed(e));
                }
            }
        });
    }

    fn stop_receiver(&mut self) {
        if let Some(sess) = self.receiver_session.take() {
            let tx = self.tx.clone();
            self.receiver_busy = true;
            self.receiver_status_detail = "Đang ngắt...".to_owned();
            thread::spawn(move || {
                sess.stop();
                let _ = tx.send(UiEvent::ReceiverStopped);
            });
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::Log(m) => self.push_log(m),
                UiEvent::Error(e) => {
                    self.record_error_telemetry("UiError", &e);
                    self.banner_error = Some(e);
                }
                UiEvent::CapabilitiesRefreshed(caps) => {
                    self.caps = caps;
                    self.push_log(
                        "Đã cập nhật lại GPU, màn hình, mạng LAN và thiết bị âm thanh."
                            .to_owned(),
                    );
                }
                UiEvent::FirewallDone { result: Ok(ok), silent } => {
                    self.caps.firewall_ready = ok;
                    if ok {
                        self.push_log("Đã mở quy tắc Tường lửa LAN thành công.".to_owned());
                    } else if !silent {
                        self.push_log("Chưa xác nhận được quy tắc Tường lửa LAN.".to_owned());
                    }
                }
                UiEvent::FirewallDone { result: Err(e), silent } => {
                    if !silent {
                        self.record_error_telemetry("FirewallError", &e);
                        self.banner_error = Some(e);
                    }
                }
                UiEvent::VcamRegistered { result: Ok(ok), silent } => {
                    self.caps.vcam_ready = ok;
                    if ok {
                        self.push_log("Đã kích hoạt thiết bị LANStream Capture Card thành công.".to_owned());
                    } else if !silent {
                        self.push_log("Chưa xác nhận được driver LANStream Capture Card.".to_owned());
                    }
                }
                UiEvent::VcamRegistered { result: Err(e), silent } => {
                    if !silent {
                        self.record_error_telemetry("VcamRegError", &e);
                        self.banner_error = Some(e);
                    }
                }
                UiEvent::SenderStarted(port, sess) => {
                    self.sender_busy = false;
                    self.sender_port = port;
                    self.sender_session = Some(sess);
                }
                UiEvent::SenderFailed(e) => {
                    self.sender_busy = false;
                    self.record_error_telemetry("SenderFailed", &e);
                    self.banner_error = Some(e);
                }
                UiEvent::SenderStopped => {
                    self.sender_busy = false;
                    self.paired_count = 0;
                    self.last_paired_client.clear();
                    self.push_log("Đã dừng phát tín hiệu LAN.".to_owned());
                }
                UiEvent::SenderPaired(who) => {
                    self.paired_count += 1;
                    self.last_paired_client = who;
                }
                UiEvent::ManualHostFound(host) => {
                    self.selected_host_key = format!("{}:{}", host.ip, host.stream_port);
                    if let Ok(guard) = self.scanner.lock() {
                        if let Some(ref sc) = *guard {
                            sc.upsert_manual(host.clone());
                        }
                    }
                    if !self
                        .discovered_hosts
                        .iter()
                        .any(|h| h.host_id == host.host_id)
                    {
                        self.discovered_hosts.push(host);
                    }
                }
                UiEvent::ReceiverStarted(sess) => {
                    self.receiver_busy = false;
                    self.receiver_connected = true;
                    self.receiver_session = Some(sess);
                }
                UiEvent::ReceiverFailed(e) => {
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                    self.record_error_telemetry("ReceiverFailed", &e);
                    self.banner_error = Some(e);
                }
                UiEvent::ReceiverStatus(connected, detail) => {
                    self.receiver_connected = connected;
                    self.receiver_status_detail = detail;
                }
                UiEvent::ReceiverStopped => {
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                }
                UiEvent::UpdateChecked { outcome, manual } => {
                    if matches!(
                        self.update_state,
                        UpdateUiState::Downloading { .. } | UpdateUiState::Applying
                    ) {
                        continue;
                    }
                    if !manual && matches!(self.update_state, UpdateUiState::Checking { manual: true })
                    {
                        continue;
                    }
                    match outcome {
                        updater::UpdateCheckOutcome::Offline(_reason) => {
                            self.update_state = UpdateUiState::Idle;
                            if manual {
                                self.push_log(
                                    "Không có kết nối Internet để kiểm tra bản mới (Chế độ Local LAN vẫn hoạt động bình thường)."
                                        .to_owned(),
                                );
                            }
                        }
                        updater::UpdateCheckOutcome::UpToDate(v) => {
                            self.update_state = UpdateUiState::UpToDate;
                            if manual {
                                let ver = v.trim_start_matches(['v', 'V']);
                                self.push_log(format!("Đã ở phiên bản mới nhất v{ver}."));
                            }
                        }
                        updater::UpdateCheckOutcome::Available(info) => {
                            let ver = info.version.trim_start_matches(['v', 'V']).to_owned();
                            self.update_state = UpdateUiState::Available(info);
                            self.push_log(format!(
                                "Có bản cập nhật mới v{ver} trên GitHub Releases."
                            ));
                        }
                    }
                }
                UiEvent::UpdateDownloadProgress {
                    version,
                    downloaded,
                    total,
                } => {
                    let percent = match total {
                        Some(t) if t > 0 => ((downloaded.saturating_mul(100)) / t).min(100) as u8,
                        _ => 0,
                    };
                    self.update_state = UpdateUiState::Downloading { version, percent };
                }
                UiEvent::UpdateReadyToApply(installer_path) => {
                    self.apply_downloaded_update(ctx, installer_path);
                }
                UiEvent::UpdateFailed(e) => {
                    self.update_state = UpdateUiState::Idle;
                    self.record_error_telemetry("UpdateFailed", &e);
                    self.banner_error = Some(e.clone());
                    self.push_log(format!("Cập nhật thất bại: {e}"));
                }
                UiEvent::TelemetryFlushed(res) => {
                    self.telemetry_sending = false;
                    match res {
                        Ok(n) => self.push_log(format!(
                            "Đã gửi {n} bản ghi lỗi lên trang Cloudflare online."
                        )),
                        Err(e) => self.push_log(format!(
                            "Không gửi được log lên Cloudflare: {e}"
                        )),
                    }
                }
                UiEvent::HostIssueUpdated(issue) => {
                    if issue.is_some() && issue != self.host_issue {
                        if let Some(ref msg) = issue {
                            self.push_log(format!("Cảnh báo host ngoài: {msg}"));
                        }
                    }
                    self.host_issue = issue;
                }
            }
        }
    }

    fn handle_automation(&mut self, ctx: &egui::Context) {
        if self.smoke_mode {
            self.smoke_frames += 1;
            ctx.request_repaint();
            if self.smoke_frames >= 3 {
                if let Some(ref path) = self.status_file {
                    let _ = std::fs::write(path, "LANSTREAM_SMOKE_OK\n");
                }
                println!("LANSTREAM_SMOKE_OK");
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            return;
        }

        if let Some(mut shot) = self.screenshot.take() {
            let captured_image = ctx.input(|i| {
                i.events.iter().find_map(|ev| match ev {
                    Event::Screenshot { image, .. } => Some(Arc::clone(image)),
                    _ => None,
                })
            });

            if let Some(img) = captured_image {
                let file_name = if shot.step == 0 {
                    "sender.png"
                } else {
                    "receiver.png"
                };
                let _ = save_color_image_png(&img, &shot.dir.join(file_name));
                shot.waiting_shot = false;
                shot.frames_waited = 0;
                if shot.step == 0 {
                    shot.step = 1;
                    self.settings.mode = TabMode::Receiver;
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
            } else if !shot.waiting_shot {
                if shot.step == 0 {
                    self.settings.mode = TabMode::Sender;
                } else {
                    self.settings.mode = TabMode::Receiver;
                }
                shot.frames_waited += 1;
                if shot.frames_waited >= 3 {
                    shot.waiting_shot = true;
                    ctx.send_viewport_cmd(ViewportCommand::Screenshot);
                }
            }

            self.screenshot = Some(shot);
            ctx.request_repaint();
        }
    }

    fn draw_topbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_deck")
            .frame(Frame::none().fill(DECK).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;

                // Flush 34px Topbar
                Frame::none()
                    .fill(DECK)
                    .inner_margin(Margin::symmetric(12.0, 6.0))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 22.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let led = if self.sender_session.is_some()
                                    || self.receiver_connected
                                {
                                    OK
                                } else if self.sender_busy || self.receiver_busy {
                                    AMBER
                                } else {
                                    FG_MUTE
                                };
                                draw_led(ui, led);
                                ui.label(RichText::new("LANStream").color(FG).strong().size(13.0));

                                let ver_badge = format!("v{}", updater::APP_VERSION.trim_start_matches(['v', 'V']));
                                Frame::none()
                                    .fill(PANEL)
                                    .stroke(Stroke::new(1.0_f32, HAIR))
                                    .rounding(Rounding::same(RADIUS_CTRL))
                                    .inner_margin(Margin::symmetric(7.0, 4.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(ver_badge)
                                                .color(FG_DIM)
                                                .monospace()
                                                .size(11.0),
                                        );
                                    });

                                let state_label = if self.sender_session.is_some() {
                                    "ĐANG PHÁT"
                                } else if self.receiver_connected {
                                    "ĐANG THU"
                                } else if self.sender_busy || self.receiver_busy {
                                    "ĐANG XỬ LÝ"
                                } else {
                                    "SẴN SÀNG"
                                };
                                ui.label(
                                    RichText::new(state_label)
                                        .color(FG_DIM)
                                        .monospace()
                                        .size(11.5),
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let send_label = if self.telemetry_sending {
                                        "Đang gửi..."
                                    } else {
                                        "Gửi Lỗi"
                                    };
                                    if compact_button(
                                        ui,
                                        send_label,
                                        false,
                                        !self.telemetry_sending,
                                    )
                                    .on_hover_text("Đẩy toàn bộ log lỗi lên Cloudflare Workers")
                                    .clicked()
                                    {
                                        self.send_manual_diag_snapshot();
                                    }

                                    if compact_button(ui, "Lỗi Online", false, true)
                                        .on_hover_text(telemetry::CLOUD_LOGS_URL)
                                        .clicked()
                                    {
                                        telemetry::open_online_logs_browser();
                                    }

                                    if compact_button(ui, "Làm mới", false, true).clicked() {
                                        self.spawn_refresh_caps();
                                    }

                                    match self.update_state {
                                        UpdateUiState::Available(ref info) => {
                                            let ver = info.version.trim_start_matches(['v', 'V']);
                                            let info_clone = info.clone();
                                            if compact_button(
                                                ui,
                                                &format!("Cập nhật v{ver}"),
                                                true,
                                                true,
                                            )
                                            .clicked()
                                            {
                                                self.start_update_download(info_clone);
                                            }
                                        }
                                        UpdateUiState::Downloading {
                                            ref version,
                                            percent,
                                        } => {
                                            let _ = compact_button(
                                                ui,
                                                &format!("Tải v{version} {percent}%"),
                                                true,
                                                false,
                                            );
                                        }
                                        UpdateUiState::Applying => {
                                            let _ = compact_button(
                                                ui,
                                                "Đang cài đặt...",
                                                true,
                                                false,
                                            );
                                        }
                                        UpdateUiState::Checking { manual: true } => {
                                            let _ = compact_button(
                                                ui,
                                                "Đang kiểm tra",
                                                false,
                                                false,
                                            );
                                        }
                                        UpdateUiState::Idle
                                        | UpdateUiState::Checking { manual: false }
                                        | UpdateUiState::UpToDate => {
                                            if compact_button(ui, "Cập nhật", false, true).clicked()
                                            {
                                                self.spawn_update_check(true);
                                            }
                                        }
                                    }

                                    let primary_ip =
                                        self.caps.nics.first().map(|n| n.address.to_string());
                                    let ip_txt = self
                                        .caps
                                        .nics
                                        .first()
                                        .map(|n| {
                                            format!("IP: {} ({})", n.address, n.kind.label_vi())
                                        })
                                        .unwrap_or_else(|| "IP: --".to_owned());
                                    let ip_resp =
                                        ip_pill_button(ui, &ip_txt, primary_ip.is_some());
                                    if let Some(ip) = primary_ip {
                                        if ip_resp
                                            .on_hover_text("Bấm để sao chép IP LAN")
                                            .clicked()
                                        {
                                            ui.ctx().copy_text(ip.clone());
                                            self.push_log(format!(
                                                "Đã sao chép địa chỉ IP LAN: {ip}"
                                            ));
                                        }
                                    }
                                });
                            },
                        );
                    });

                draw_h_rule(ui);

                // Flush 30px 2-Tab Strip
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.add_space(12.0);
                    let tabs = [
                        (TabMode::Sender, "Máy 1: Phát Tín Hiệu"),
                        (TabMode::Receiver, "Máy 2: Capture Card Không Dây"),
                    ];
                    for (tab, label) in tabs {
                        let active = self.settings.mode == tab;
                        let fill = if active { BG } else { DECK };
                        let txt_col = if active { FG } else { FG_DIM };
                        let resp = ui.add(
                            egui::Button::new(
                                RichText::new(label).color(txt_col).strong().size(12.0),
                            )
                            .fill(fill)
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::ZERO)
                            .min_size(Vec2::new(204.0, 30.0)),
                        );
                        if active {
                            let r = resp.rect;
                            ui.painter().rect_filled(
                                egui::Rect::from_min_max(
                                    r.min,
                                    egui::pos2(r.max.x, r.min.y + 2.0),
                                ),
                                0.0,
                                ACCENT,
                            );
                        }
                        if resp.clicked() && !active {
                            self.settings.mode = tab;
                            self.banner_error = None;
                            if tab == TabMode::Receiver {
                                self.ensure_scanner_started();
                            }
                            save_settings(&self.settings);
                        }
                    }
                });

                draw_h_rule(ui);
            });
    }

    fn draw_sender_tab(&mut self, ui: &mut egui::Ui) {
        ui.columns(2, |cols| {
            let pc_name = local_computer_name();
            let nic_text = if self.caps.nics.is_empty() {
                "--".to_owned()
            } else {
                self.caps
                    .nics
                    .iter()
                    .map(|n| format!("{} ({})", n.address, n.kind.label_vi()))
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            let disp_text = self
                .caps
                .hw
                .displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| self.caps.hw.displays.first())
                .map(|d| format!("{}x{} @ {} Hz", d.width, d.height, d.refresh_hz))
                .unwrap_or_else(|| format!("{} Hz", self.caps.hw.max_refresh_hz));

            let cap_method = resolve_capture_method("auto", self.caps.win_build);
            let enc_method = resolve_encoder_method("auto", self.caps.hw.has_nvidia);
            let mode_text = format!(
                "{} | {} | Chỉ xem",
                cap_method.to_ascii_uppercase(),
                if enc_method == "nvenc" {
                    "NVENC P1 (0% CUDA)"
                } else {
                    "Auto HW"
                }
            );

            let (status_text, status_led) = if self.sender_session.is_some() {
                if self.paired_count > 0 {
                    (
                        format!("ĐANG PHÁT :{} ({} thu)", self.sender_port, self.paired_count),
                        OK,
                    )
                } else {
                    (format!("ĐANG PHÁT :{}", self.sender_port), OK)
                }
            } else if self.sender_busy {
                ("ĐANG KHỞI ĐỘNG".to_owned(), AMBER)
            } else {
                ("CHƯA PHÁT".to_owned(), FG_MUTE)
            };

            let rows = vec![
                ("Tên máy", pc_name, None),
                ("Mạng LAN", nic_text, None),
                ("GPU", self.caps.hw.primary_gpu.clone(), None),
                ("Màn hình gốc", disp_text, None),
                ("Chế độ phát", mode_text, None),
                ("Âm thanh Máy 1", "Giữ nguyên 0ms (Song song)".to_owned(), None),
                ("Trạng thái", status_text, Some(status_led)),
            ];
            draw_kv_table(&mut cols[0], "Thông số Máy 1", "Giá trị", &rows, Some(34));

            pane_frame().show(&mut cols[1], |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Điều khiển Phát").color(FG).strong().size(12.5));
                ui.add_space(8.0);

                let locked = self.sender_session.is_some() || self.sender_busy;
                if self.caps.hw.displays.len() > 1 {
                    ui.add_enabled_ui(!locked, |ui| {
                        ui.label(RichText::new("Màn hình phát").color(FG_DIM).size(11.5));
                        ui.add_space(3.0);
                        let disp_label = if self.settings.output_name.is_empty() {
                            "Tự động (Màn chính)".to_owned()
                        } else {
                            self.caps
                                .hw
                                .displays
                                .iter()
                                .find(|d| d.device_name == self.settings.output_name)
                                .map(|d| d.label.clone())
                                .unwrap_or_else(|| self.settings.output_name.clone())
                        };
                        ComboBox::from_id_salt("sender_disp")
                            .width(ui.available_width())
                            .selected_text(disp_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.settings.output_name,
                                    String::new(),
                                    "Tự động (Màn chính)",
                                );
                                for d in &self.caps.hw.displays {
                                    ui.selectable_value(
                                        &mut self.settings.output_name,
                                        d.device_name.clone(),
                                        &d.label,
                                    );
                                }
                            });
                    });
                } else {
                    well_frame().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            draw_led(ui, OK);
                            ui.label(
                                RichText::new("Tự động khóa giữ nguyên tần số màn chính")
                                    .color(FG_DIM)
                                    .size(11.5),
                            );
                        });
                    });
                }

                ui.add_space(8.0);
                if ui
                    .add_enabled(
                        !locked,
                        egui::Checkbox::new(
                            &mut self.settings.auto_start_sender,
                            RichText::new("Tự động phát khi mở ứng dụng")
                                .color(if locked { FG_MUTE } else { FG_DIM })
                                .size(11.5),
                        ),
                    )
                    .changed()
                {
                    save_settings(&self.settings);
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if self.sender_session.is_some() {
                        if stop_button(ui, "Dừng Phát", !self.sender_busy).clicked() {
                            self.stop_sender();
                        }
                    } else if primary_button(
                        ui,
                        if self.sender_busy {
                            "Đang khởi động..."
                        } else {
                            "Bật Phát Tín Hiệu"
                        },
                        !self.sender_busy,
                    )
                    .clicked()
                    {
                        self.start_sender();
                    }

                    if !self.caps.firewall_ready
                        && secondary_button(ui, "Mở Tường Lửa LAN", !self.sender_busy).clicked()
                    {
                        self.spawn_install_firewall(false);
                    }
                });

                if self.sender_session.is_some() && !self.last_paired_client.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("Máy thu gần nhất: {}", self.last_paired_client))
                            .color(FG_DIM)
                            .monospace()
                            .size(11.0),
                    );
                }
            });
        });
    }

    fn draw_receiver_tab(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered_hosts();
        let mut start_host_key: Option<String> = None;

        pane_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Máy 1 trong LAN").color(FG).strong().size(12.5));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.caps.firewall_ready
                        && secondary_button(ui, "Mở Tường Lửa", true).clicked()
                    {
                        self.spawn_install_firewall(false);
                    }
                    if secondary_button(ui, "Quét mạng", true).clicked() {
                        self.ensure_scanner_started();
                        if let Ok(g) = self.scanner.lock() {
                            if let Some(ref sc) = *g {
                                sc.scan_now();
                            }
                        }
                        self.push_log("Đang quét mạng LAN (UDP + /24)...".to_owned());
                    }
                    if secondary_button(ui, "Kết nối IP", true).clicked() {
                        self.probe_manual_ip_async();
                    }
                    let ip_resp = ui.add(
                        TextEdit::singleline(&mut self.settings.manual_ip)
                            .hint_text("IP Máy 1")
                            .desired_width(132.0),
                    );
                    if ip_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        self.probe_manual_ip_async();
                    }
                });
            });

            ui.add_space(6.0);
            table_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if self.discovered_hosts.is_empty() {
                    Frame::none()
                        .fill(WELL)
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new(
                                    "Chưa thấy Máy 1. Bấm Bật Phát Tín Hiệu trên Máy 1, bấm Quét mạng hoặc nhập IP Máy 1.",
                                )
                                .color(FG_DIM)
                                .size(11.5),
                            );
                        });
                } else {
                    Frame::none()
                        .fill(WELL)
                        .inner_margin(Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ScrollArea::vertical().max_height(84.0).show(ui, |ui| {
                                Grid::new("hosts_grid")
                                    .num_columns(4)
                                    .spacing([12.0, 5.0])
                                    .show(ui, |ui| {
                                        for hdr in
                                            ["Máy phát", "Địa chỉ IP", "GPU / Tần số", "Thao tác"]
                                        {
                                            ui.label(
                                                RichText::new(hdr)
                                                    .color(FG_MUTE)
                                                    .strong()
                                                    .size(11.0),
                                            );
                                        }
                                        ui.end_row();

                                        let hosts_snapshot = self.discovered_hosts.clone();
                                        let can_start_receiver =
                                            !self.receiver_busy && self.receiver_session.is_none();

                                        for h in hosts_snapshot {
                                            let key = format!("{}:{}", h.ip, h.stream_port);
                                            let selected = key == self.selected_host_key;

                                            let name_resp = ui.add(
                                                egui::Label::new(
                                                    RichText::new(truncate_text(&h.host_name, 18))
                                                        .color(if selected { FG } else { FG_DIM })
                                                        .size(12.0),
                                                )
                                                .sense(egui::Sense::click()),
                                            );
                                            if name_resp.clicked() {
                                                self.selected_host_key = key.clone();
                                            }
                                            if name_resp.double_clicked() {
                                                self.selected_host_key = key.clone();
                                                if can_start_receiver {
                                                    start_host_key = Some(key.clone());
                                                }
                                            }

                                            let ip_resp = ui.add(
                                                egui::Label::new(
                                                    RichText::new(&key)
                                                        .color(if selected { ACCENT } else { FG })
                                                        .monospace()
                                                        .size(11.5),
                                                )
                                                .sense(egui::Sense::click()),
                                            );
                                            if ip_resp.clicked() {
                                                self.selected_host_key = key.clone();
                                            }
                                            if ip_resp.double_clicked() {
                                                self.selected_host_key = key.clone();
                                                if can_start_receiver {
                                                    start_host_key = Some(key.clone());
                                                }
                                            }

                                            let gpu_resp = ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!(
                                                        "{} | {} Hz",
                                                        truncate_text(&h.gpu_name, 22),
                                                        h.refresh_hz
                                                    ))
                                                    .color(FG_DIM)
                                                    .monospace()
                                                    .size(11.5),
                                                )
                                                .sense(egui::Sense::click()),
                                            );
                                            if gpu_resp.clicked() {
                                                self.selected_host_key = key.clone();
                                            }
                                            if gpu_resp.double_clicked() {
                                                self.selected_host_key = key.clone();
                                                if can_start_receiver {
                                                    start_host_key = Some(key.clone());
                                                }
                                            }

                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if compact_button(
                                                    ui,
                                                    if selected { "Đang chọn" } else { "Chọn" },
                                                    selected,
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    self.selected_host_key = key.clone();
                                                }
                                                if compact_button(
                                                    ui,
                                                    "Thu ngay",
                                                    false,
                                                    can_start_receiver,
                                                )
                                                .clicked()
                                                {
                                                    self.selected_host_key = key.clone();
                                                    start_host_key = Some(key);
                                                }
                                            });
                                            ui.end_row();
                                        }
                                    });
                            });
                        });
                }
            });
        });

        if let Some(key) = start_host_key {
            self.selected_host_key = key;
            self.start_receiver();
        }

        ui.add_space(8.0);
        ui.columns(2, |cols| {
            pane_frame().show(&mut cols[0], |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("Thiết lập Thu").color(FG).strong().size(12.5));
                ui.add_space(6.0);

                let locked = self.receiver_session.is_some() || self.receiver_busy;
                ui.add_enabled_ui(!locked, |ui| {
                    ui.columns(2, |c| {
                        c[0].label(RichText::new("Độ phân giải & FPS").color(FG_DIM).size(11.5));
                        let rf_lbl = format!("{} @ {} FPS", self.settings.resolution, self.settings.fps);
                        ComboBox::from_id_salt("rec_res_fps")
                            .width(c[0].available_width())
                            .selected_text(rf_lbl)
                            .show_ui(&mut c[0], |ui| {
                                for (res, fps, lbl) in [
                                    ("1920x1080", 60u32, "1920x1080 @ 60 FPS"),
                                    ("1920x1080", 120, "1920x1080 @ 120 FPS"),
                                    ("1280x720", 60, "1280x720 @ 60 FPS"),
                                    ("2560x1440", 60, "2560x1440 @ 60 FPS"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            self.settings.resolution == res
                                                && self.settings.fps == fps,
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.settings.resolution = res.to_owned();
                                        self.settings.fps = fps;
                                    }
                                }
                            });

                        c[1].label(RichText::new("Băng thông").color(FG_DIM).size(11.5));
                        let br_label = match self.settings.bitrate_mbps {
                            50 => "50 Mbps (LAN Dây)",
                            35 => "35 Mbps (Wi-Fi 6E)",
                            80 => "80 Mbps (LAN Cao)",
                            _ => "20 Mbps (Nhẹ)",
                        };
                        ComboBox::from_id_salt("rec_bitrate")
                            .width(c[1].available_width())
                            .selected_text(br_label)
                            .show_ui(&mut c[1], |ui| {
                                ui.selectable_value(
                                    &mut self.settings.bitrate_mbps,
                                    50,
                                    "50 Mbps (LAN Dây)",
                                );
                                ui.selectable_value(
                                    &mut self.settings.bitrate_mbps,
                                    35,
                                    "35 Mbps (Wi-Fi 6E)",
                                );
                                ui.selectable_value(
                                    &mut self.settings.bitrate_mbps,
                                    80,
                                    "80 Mbps (LAN Cao)",
                                );
                                ui.selectable_value(
                                    &mut self.settings.bitrate_mbps,
                                    20,
                                    "20 Mbps (Nhẹ)",
                                );
                            });
                    });

                    ui.add_space(6.0);
                    ui.columns(2, |c| {
                        c[0].label(RichText::new("Chế độ xuất").color(FG_DIM).size(11.5));
                        let out_lbl = if self.settings.virtual_capture_card {
                            "Capture Card Ảo (Ẩn cửa sổ)"
                        } else {
                            "Capture Card + Cửa sổ xem"
                        };
                        ComboBox::from_id_salt("rec_out_mode")
                            .width(c[0].available_width())
                            .selected_text(truncate_text(out_lbl, 26))
                            .show_ui(&mut c[0], |ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.virtual_capture_card,
                                        true,
                                        "Capture Card Ảo (Ẩn cửa sổ)",
                                    )
                                    .changed()
                                {
                                    save_settings(&self.settings);
                                }
                                if ui
                                    .selectable_value(
                                        &mut self.settings.virtual_capture_card,
                                        false,
                                        "Capture Card + Cửa sổ xem",
                                    )
                                    .changed()
                                {
                                    save_settings(&self.settings);
                                }
                            });

                        c[1].label(RichText::new("Đầu ra Âm thanh").color(FG_DIM).size(11.5));
                        let aud_lbl = if self.settings.audio_device == "vcam" {
                            "Capture Card Ảo (Tắt loa Máy 2)".to_owned()
                        } else if self.settings.audio_device == "default" {
                            "Loa mặc định Windows".to_owned()
                        } else {
                            self.settings.audio_device.clone()
                        };
                        ComboBox::from_id_salt("rec_audio")
                            .width(c[1].available_width())
                            .selected_text(truncate_text(&aud_lbl, 26))
                            .show_ui(&mut c[1], |ui| {
                                ui.selectable_value(
                                    &mut self.settings.audio_device,
                                    "vcam".to_owned(),
                                    "Capture Card Ảo (Tắt loa Máy 2)",
                                );
                                for ep in &self.caps.audio_endpoints {
                                    ui.selectable_value(
                                        &mut self.settings.audio_device,
                                        ep.clone(),
                                        ep,
                                    );
                                }
                                ui.selectable_value(
                                    &mut self.settings.audio_device,
                                    "default".to_owned(),
                                    "Loa mặc định Windows",
                                );
                            });
                    });
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if self.receiver_session.is_some() {
                        if stop_button(ui, "Ngắt Thu", !self.receiver_busy).clicked() {
                            self.stop_receiver();
                        }
                    } else if primary_button(
                        ui,
                        if self.receiver_busy {
                            "Đang kết nối..."
                        } else {
                            "Bắt Đầu Thu"
                        },
                        !self.receiver_busy,
                    )
                    .clicked()
                    {
                        self.start_receiver();
                    }
                    ui.label(
                        RichText::new(truncate_text(&self.receiver_status_detail, 26))
                            .color(FG_DIM)
                            .monospace()
                            .size(11.0),
                    );
                });
            });

            pane_frame().show(&mut cols[1], |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("Gắn vào OBS / TikTok LIVE")
                        .color(FG)
                        .strong()
                        .size(12.5),
                );
                ui.add_space(6.0);

                let (drv_txt, drv_led) = if self.caps.vcam_ready {
                    ("ĐÃ SẴN SÀNG".to_owned(), OK)
                } else {
                    ("CHƯA ĐĂNG KÝ".to_owned(), AMBER)
                };
                let (sig_txt, sig_led) = if self.vcam_telemetry.active {
                    (
                        format!(
                            "{}x{} @ {} FPS (YUY2 / MJPEG / NV12)",
                            self.vcam_telemetry.width,
                            self.vcam_telemetry.height,
                            self.vcam_telemetry.fps
                        ),
                        OK,
                    )
                } else {
                    ("Chờ tín hiệu (Standby 1080p60)".to_owned(), FG_MUTE)
                };

                let rows = vec![
                    ("Driver Capture Card", drv_txt, Some(drv_led)),
                    ("Thiết bị Hình", "LANStream Capture Card".to_owned(), None),
                    (
                        "Thiết bị Tiếng",
                        "LANStream Capture Card (Tự khớp)".to_owned(),
                        None,
                    ),
                    ("Tín hiệu Capture", sig_txt, Some(sig_led)),
                ];
                draw_kv_table(ui, "Mục", "Giá trị", &rows, None);

                if let Some(ref issue) = self.host_issue {
                    ui.add_space(6.0);
                    Frame::none()
                        .fill(WELL)
                        .stroke(Stroke::new(1.0_f32, RED))
                        .rounding(Rounding::same(RADIUS_CTRL))
                        .inner_margin(Margin::symmetric(8.0, 5.0))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(RichText::new(issue).color(RED_TEXT).size(11.5));
                        });
                }

                if !self.caps.vcam_ready {
                    ui.add_space(8.0);
                    if secondary_button(ui, "Kích hoạt Capture Card", true).clicked() {
                        self.spawn_register_vcam(false);
                    }
                }
            });
        });
    }
}

impl eframe::App for LanStreamApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
        if self.settings.mode == TabMode::Receiver {
            if let Some(ref reader) = self.shm_reader {
                self.vcam_telemetry = reader.peek_telemetry();
            }
        }
        let now_ms = now_epoch_ms();
        if now_ms.saturating_sub(self.last_status_push_ms) >= 5000 {
            self.last_status_push_ms = now_ms;
            if self.telemetry.is_some() {
                let st = self.build_telemetry_status();
                if let Some(ref tc) = self.telemetry {
                    tc.update_status(st);
                }
            }
        }
        self.draw_topbar(ctx);

        egui::CentralPanel::default()
            .frame(Frame::none().fill(BG).inner_margin(Margin::symmetric(12.0, 10.0)))
            .show(ctx, |ui| {
                if let Some(err) = self.banner_error.clone() {
                    Frame::none()
                        .fill(PANEL_HI)
                        .stroke(Stroke::new(1.0_f32, RED))
                        .rounding(Rounding::same(RADIUS_CTRL))
                        .inner_margin(Margin::symmetric(10.0, 5.0))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(err).color(RED_TEXT).size(12.0));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if compact_button(ui, "Đóng", false, true).clicked() {
                                        self.banner_error = None;
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }

                match self.settings.mode {
                    TabMode::Sender => self.draw_sender_tab(ui),
                    TabMode::Receiver => self.draw_receiver_tab(ui),
                }

                ui.add_space(8.0);
                let rem_h = ui.available_height().max(68.0);
                Frame::none()
                    .fill(WELL)
                    .stroke(Stroke::new(1.0_f32, HAIR))
                    .rounding(Rounding::same(RADIUS_CTRL))
                    .inner_margin(Margin::same(1.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height((rem_h - 2.0).max(66.0));
                        ui.spacing_mut().item_spacing = Vec2::ZERO;
                        Frame::none()
                            .fill(PANEL)
                            .inner_margin(Margin::symmetric(10.0, 3.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("NHẬT KÝ")
                                            .color(FG_MUTE)
                                            .strong()
                                            .size(10.5),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("{} dòng", self.logs.len()))
                                                .color(FG_MUTE)
                                                .monospace()
                                                .size(10.5),
                                        );
                                    });
                                });
                            });
                        draw_h_rule(ui);
                        Frame::none()
                            .fill(WELL)
                            .inner_margin(Margin::symmetric(10.0, 5.0))
                            .show(ui, |ui| {
                                let inner_h = (ui.available_height() - 1.0).max(40.0);
                                ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .max_height(inner_h)
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        for line in &self.logs {
                                            ui.label(
                                                RichText::new(line)
                                                    .color(FG_DIM)
                                                    .monospace()
                                                    .size(11.0),
                                            );
                                        }
                                    });
                            });
                    });
            });

        self.handle_automation(ctx);

        if self.settings.mode == TabMode::Receiver
            || self.sender_busy
            || self.receiver_busy
            || self.sender_session.is_some()
            || self.receiver_session.is_some()
            || !matches!(
                self.update_state,
                UpdateUiState::Idle | UpdateUiState::UpToDate | UpdateUiState::Available(_)
            )
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(sess) = self.receiver_session.take() {
            sess.stop();
        }
        if let Some(sess) = self.sender_session.take() {
            sess.stop();
        }
        if let Ok(mut guard) = self.scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }
        if !self.smoke_mode && self.screenshot.is_none() {
            save_settings(&self.settings);
        }
    }
}

fn main() {
    let cli = parse_cli();
    if cli.send_diag_test {
        let caps = SystemSnapshot::collect();
        let vcam_tel = lanstream_shm::peek_default_video_telemetry();
        let role = if caps.hw.has_nvidia {
            TabMode::Sender
        } else {
            TabMode::Receiver
        };
        let status = build_snapshot_from(&caps, role, &vcam_tel, telemetry::detect_external_host_issue());
        let extra = vec![telemetry::PendingDiagEvent {
            ts_ms: now_epoch_ms(),
            source: "lanstream_app".to_owned(),
            host_process: "LANStream.exe".to_owned(),
            level: "INFO".to_owned(),
            event: "DiagTestSnapshot".to_owned(),
            message: format!(
                "Diagnostic CLI ingest check (vcam_ready={} gpu={})",
                caps.vcam_ready, caps.hw.primary_gpu
            ),
            details: serde_json::json!({
                "win_build": caps.win_build,
                "firewall_ready": caps.firewall_ready,
                "shm_active": vcam_tel.active
            }),
        }];
        let out_path = cli.status_file.unwrap_or_else(|| {
            std::env::temp_dir()
                .join("LANStream")
                .join("diag_test_result.txt")
        });
        if let Some(dir) = out_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match telemetry::send_snapshot_sync(status, extra) {
            Ok(n) => {
                let _ = std::fs::write(&out_path, format!("LANSTREAM_DIAG_OK sent={n}\n"));
                std::process::exit(0);
            }
            Err(e) => {
                let _ = std::fs::write(&out_path, format!("LANSTREAM_DIAG_ERR {e}\n"));
                std::process::exit(1);
            }
        }
    }

    let _instance_guard = if cli.smoke_test || cli.screenshot_dir.is_some() {
        None
    } else {
        match SingleInstanceGuard::try_acquire() {
            Some(g) => Some(g),
            None => return,
        }
    };

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_inner_size([880.0, 560.0])
            .with_min_inner_size([780.0, 500.0])
            .with_title("LANStream"),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "LANStream",
        options,
        Box::new(move |cc| Ok(Box::new(LanStreamApp::new(cc, cli)))),
    );
}
