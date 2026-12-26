#![cfg_attr(not(test), windows_subsystem = "windows")]

mod aac_mft;
mod discovery;
mod engine;
mod fmp4;
mod mic_bridge;
mod profile;
mod recorder;
mod telemetry;
mod theme;
mod transport;
mod updater;
mod vault_hash;
mod vault_transfer;
mod virtual_mic;
mod win_native;

use discovery::{
    now_epoch_ms, probe_manual_ip, DiscoveredHost, ReceiverScanner, LAN_DISCOVERY_PORT,
    LAN_PAIR_PORT,
};
use eframe::egui::{
    self, Align, ComboBox, DragValue, Event, Frame, Grid, Key, Layout, Margin, RichText, Rounding,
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
    ensure_tailscale_lan_access, get_windows_build_number, install_firewall_rules,
    is_process_elevated, list_audio_render_endpoints_detailed, list_lan_interfaces,
    pick_folder_dialog, pick_preferred_dedicated_mic_cable, query_disk_space, register_vcam_dll,
    AudioRenderEndpointInfo, GpuDisplayReport, LanInterface, SingleInstanceGuard,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TabMode {
    Sender,
    Receiver,
    NasVault,
}

fn default_resolution() -> String {
    "1600x900".to_owned()
}

fn default_fps() -> u32 {
    60
}

fn default_bitrate_mbps() -> u32 {
    60
}

fn default_video_codec() -> String {
    "H.264".to_owned()
}

fn default_mic_display_name() -> String {
    "Micro May 1 (LANStream)".to_owned()
}

fn default_audio_device() -> String {
    profile::default_audio_device(profile::active_slot()).to_owned()
}

fn default_mic_gain_pct() -> u32 {
    100
}

fn default_true() -> bool {
    true
}

fn default_videos_dir(sub: &str) -> String {
    let sub = match profile::record_profile_subfolder(profile::active_slot()) {
        Some(profile_dir) => format!("{sub}\\{profile_dir}"),
        None => sub.to_owned(),
    };
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile)
            .join("Videos")
            .join(&sub)
            .to_string_lossy()
            .into_owned();
    }
    get_app_data_dir()
        .join(&sub)
        .to_string_lossy()
        .into_owned()
}

fn default_record_path() -> String {
    default_videos_dir("LANStream")
}

fn default_nas_vault_dir() -> String {
    default_videos_dir("LANStream-NAS")
}

fn default_nas_min_free_gb() -> u64 {
    3
}

fn default_nas_transfer_ip() -> String {
    vault_transfer::DEFAULT_NAS_IP.to_owned()
}

fn default_nas_transfer_category() -> String {
    vault_transfer::DEFAULT_CATEGORY.to_owned()
}

fn default_record_split_bytes() -> u64 {
    4 * 1024 * 1024 * 1024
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
    #[serde(default = "default_video_codec")]
    video_codec: String,
    #[serde(default)]
    gpu_hardware_decode: bool,
    #[serde(default)]
    migrated_sw_decode_igpu: bool,
    #[serde(default = "default_audio_device")]
    audio_device: String,
    #[serde(default = "default_mic_gain_pct")]
    mic_gain_pct: u32,
    #[serde(default)]
    mic_muted: bool,
    /// Name applied to Machine 2's capture endpoint so TikTok/OBS list Machine 1's audio
    /// as a real microphone instead of `CABLE Output (VB-Audio Virtual Cable)`.
    #[serde(default = "default_mic_display_name")]
    mic_display_name: String,
    #[serde(default)]
    migrated_mic_mode: bool,
    #[serde(default)]
    manual_ip: String,
    #[serde(default)]
    last_sender_ip: String,
    #[serde(default)]
    auto_start_sender: bool,
    #[serde(default = "default_true")]
    virtual_capture_card: bool,
    #[serde(default)]
    transport_mode: transport::TransportMode,
    #[serde(default = "default_true")]
    auto_record_fhd: bool,
    #[serde(default = "default_true")]
    wifi_zero_lag_spool: bool,
    #[serde(default)]
    record_use_lan_nas: bool,
    #[serde(default = "default_record_path")]
    record_path: String,
    #[serde(default)]
    record_smb_user: String,
    #[serde(default)]
    record_smb_pass: String,
    #[serde(default)]
    record_nas_ip: String,
    #[serde(default = "default_nas_vault_dir")]
    nas_vault_dir: String,
    #[serde(default)]
    nas_auto_start: bool,
    #[serde(default = "default_nas_min_free_gb")]
    nas_min_free_gb: u64,
    #[serde(default = "default_nas_transfer_ip")]
    nas_transfer_ip: String,
    #[serde(default = "default_nas_transfer_category")]
    nas_transfer_category: String,
    #[serde(default = "default_record_split_bytes")]
    record_split_bytes: u64,
    #[serde(default)]
    migrated_900p60_default: bool,
    #[serde(default)]
    migrated_70mbps_default: bool,
    #[serde(default)]
    migrated_60mbps_default: bool,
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
    audio_details: Vec<AudioRenderEndpointInfo>,
    dedicated_mic_cable: Option<AudioRenderEndpointInfo>,
    dedicated_mic_pair_label: Option<String>,
    /// Whether the virtual microphone driver is usable, needs a reboot, or is missing.
    virtual_mic: virtual_mic::VirtualMicState,
}

/// Windows shows `PKEY_Device_FriendlyName` to applications. When it is empty the shell
/// composes `"<DeviceDesc> (<adapter>)"` instead, which is what we fall back to here.
fn capture_endpoint_display_name(cap: &win_native::AudioCaptureEndpointInfo) -> String {
    let friendly = cap.friendly_name.trim();
    if !friendly.is_empty() {
        return friendly.to_owned();
    }
    win_native::compose_endpoint_label(&cap.desc, &cap.interface)
}

impl SystemSnapshot {
    fn collect() -> Self {
        Self::collect_with_preferred_mic_label("")
    }

    /// `preferred_mic_label` is the name the user gave Machine 2's microphone. It keeps the
    /// same virtual cable selected even after Windows re-enumerates or the adapter index shifts.
    fn collect_with_preferred_mic_label(preferred_mic_label: &str) -> Self {
        let win_build = get_windows_build_number();
        let elevated = is_process_elevated();
        let firewall_ready = check_firewall_ready();
        let vcam_ready = check_vcam_registered();
        let hw = detect_gpus_and_displays();
        let nics = list_lan_interfaces();
        let mut audio_details = list_audio_render_endpoints_detailed();
        let captures = win_native::list_audio_capture_endpoints_info();
        // Report the exact label Windows hands to apps (TikTok/OBS), so the UI shows the
        // real microphone name instead of a guessed "<desc> (<adapter>)" composition.
        for ep in audio_details.iter_mut().filter(|ep| ep.is_virtual_cable) {
            if let Some(cap) = captures.iter().find(|cap| {
                !cap.desc.is_empty()
                    && win_native::capture_matches_render_adapter(&ep.name, &cap.interface)
            }) {
                ep.mic_pair_name = Some(capture_endpoint_display_name(cap));
            }
        }
        let audio_endpoints: Vec<String> = audio_details.iter().map(|e| e.name.clone()).collect();
        let dedicated_mic_cable =
            pick_preferred_dedicated_mic_cable(&audio_details, preferred_mic_label);
        let dedicated_mic_pair_label = dedicated_mic_cable.as_ref().and_then(|render| {
            captures
                .iter()
                .find(|cap| {
                    win_native::capture_matches_render_adapter(&render.name, &cap.interface)
                })
                .map(capture_endpoint_display_name)
                .or_else(|| render.mic_pair_name.clone())
        });
        // Machine 1's audio must reach a cable TikTok accepts. `OnlyPrimaryCable` means it
        // will not, so the user is offered the Hi-Fi Cable installer instead.
        let virtual_mic = virtual_mic::detect_state_for_endpoints(&audio_details);
        Self {
            win_build,
            elevated,
            firewall_ready,
            vcam_ready,
            hw,
            nics,
            audio_endpoints,
            audio_details,
            dedicated_mic_cable,
            dedicated_mic_pair_label,
            virtual_mic,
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
    ManualNasFound(discovery::DiscoveredNas),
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
    RecorderStopped(Option<String>),
    VirtualMicInstallerReady(PathBuf),
    VirtualMicInstallFailed(String),
}

struct CliArgs {
    smoke_test: bool,
    send_diag_test: bool,
    status_file: Option<PathBuf>,
    screenshot_dir: Option<PathBuf>,
    mode_override: Option<TabMode>,
    /// Elevated one-shot action: apply this microphone label then exit.
    set_mic_name: Option<String>,
    /// Elevated one-shot action: restore the driver-composed microphone label then exit.
    restore_mic_name: bool,
    /// Render endpoint the elevated one-shot actions apply to.
    mic_render_endpoint: Option<String>,
}

fn parse_cli() -> CliArgs {
    let mut args = CliArgs {
        smoke_test: false,
        send_diag_test: false,
        status_file: None,
        screenshot_dir: None,
        mode_override: None,
        set_mic_name: None,
        restore_mic_name: false,
        mic_render_endpoint: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if arg == "--smoke-test" {
            args.smoke_test = true;
        } else if arg == "--send-diag-test" {
            args.send_diag_test = true;
        } else if let Some(v) = arg.strip_prefix("--set-mic-name=") {
            args.set_mic_name = Some(v.to_owned());
        } else if arg == "--restore-mic-name" {
            args.restore_mic_name = true;
        } else if let Some(v) = arg.strip_prefix("--mic-render=") {
            args.mic_render_endpoint = Some(v.to_owned());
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
        } else if arg == "--mode=nas" {
            args.mode_override = Some(TabMode::NasVault);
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

fn is_wifi_only_nics(nics: &[LanInterface]) -> bool {
    !nics.is_empty() && nics.iter().all(|n| n.kind == win_native::NicKind::Wifi)
}

fn is_intel_igpu_only(hw: &GpuDisplayReport) -> bool {
    hw.has_intel && !hw.has_nvidia && !hw.has_amd
}

fn normalize_loaded_settings_for_gpu(cfg: &mut AppSettings, intel_igpu_only: bool) -> bool {
    let mut changed = normalize_loaded_settings(cfg);
    if intel_igpu_only && !cfg.migrated_sw_decode_igpu {
        if cfg.gpu_hardware_decode {
            cfg.gpu_hardware_decode = false;
        }
        cfg.migrated_sw_decode_igpu = true;
        changed = true;
    }
    changed
}

fn normalize_loaded_settings(cfg: &mut AppSettings) -> bool {
    let mut changed = false;
    if !cfg.migrated_900p60_default {
        cfg.resolution = default_resolution();
        cfg.migrated_900p60_default = true;
        changed = true;
    }
    if !cfg.migrated_60mbps_default {
        cfg.bitrate_mbps = 60;
        cfg.migrated_70mbps_default = true;
        cfg.migrated_60mbps_default = true;
        changed = true;
    }
    if !cfg.migrated_mic_mode {
        if cfg.audio_device == "vcam" || cfg.audio_device.is_empty() {
            cfg.audio_device = default_audio_device();
        }
        cfg.mic_gain_pct = 100;
        cfg.mic_muted = false;
        cfg.migrated_mic_mode = true;
        changed = true;
    }
    cfg.mic_gain_pct = cfg.mic_gain_pct.clamp(0, 300);
    if cfg.mic_display_name.trim().is_empty() {
        cfg.mic_display_name = default_mic_display_name();
        changed = true;
    }
    if cfg.resolution != "1600x900" && cfg.resolution != "1920x1080" {
        cfg.resolution = default_resolution();
        changed = true;
    }
    if cfg.fps != 60 {
        cfg.fps = 60;
        changed = true;
    }
    cfg.bitrate_mbps = cfg.bitrate_mbps.clamp(10, 500);
    if cfg.video_codec.trim().is_empty() {
        cfg.video_codec = default_video_codec();
    }
    changed
}

fn load_or_default_settings(caps: &SystemSnapshot, mode_override: Option<TabMode>) -> (AppSettings, bool) {
    let path = get_app_data_dir().join("settings.json");
    let wifi_only = is_wifi_only_nics(&caps.nics);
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
        bitrate_mbps: default_bitrate_mbps(),
        video_codec: default_video_codec(),
        gpu_hardware_decode: false,
        migrated_sw_decode_igpu: true,
        audio_device: default_audio_device(),
        mic_gain_pct: default_mic_gain_pct(),
        mic_muted: false,
        mic_display_name: default_mic_display_name(),
        migrated_mic_mode: true,
        manual_ip: String::new(),
        last_sender_ip: String::new(),
        auto_start_sender: false,
        virtual_capture_card: true,
        transport_mode: transport::TransportMode::default(),
        auto_record_fhd: true,
        wifi_zero_lag_spool: wifi_only,
        record_use_lan_nas: false,
        record_path: default_record_path(),
        record_smb_user: String::new(),
        record_smb_pass: String::new(),
        record_nas_ip: String::new(),
        nas_vault_dir: default_nas_vault_dir(),
        nas_auto_start: false,
        nas_min_free_gb: default_nas_min_free_gb(),
        nas_transfer_ip: default_nas_transfer_ip(),
        nas_transfer_category: default_nas_transfer_category(),
        record_split_bytes: default_record_split_bytes(),
        migrated_900p60_default: true,
        migrated_70mbps_default: true,
        migrated_60mbps_default: true,
    };

    let mut migrated = false;
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(saved) = serde_json::from_str::<AppSettings>(&raw) {
            cfg = saved;
            if !raw.contains("virtual_capture_card") {
                cfg.virtual_capture_card = true;
                cfg.audio_device = default_audio_device();
            }
            if !raw.contains("wifi_zero_lag_spool") {
                cfg.wifi_zero_lag_spool = wifi_only;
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
                && cfg.audio_device != "mic_auto"
                && cfg.audio_device != "default"
                && (cfg.audio_device.is_empty() || !caps.audio_endpoints.contains(&cfg.audio_device))
            {
                cfg.audio_device = default_audio_device();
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
    if normalize_loaded_settings_for_gpu(&mut cfg, is_intel_igpu_only(&caps.hw)) {
        migrated = true;
    }
    (cfg, migrated)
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
    nas_scanner: Arc<Mutex<Option<discovery::NasScanner>>>,
    discovered_nas: Vec<discovery::DiscoveredNas>,
    receiver_session: Option<ReceiverSession>,
    receiver_busy: bool,
    receiver_connected: bool,
    receiver_status_detail: String,
    recorder_session: Option<recorder::RecorderSession>,
    /// True while the user wants a receiver session running (set on start, cleared on explicit stop).
    user_wants_receiver: bool,
    warned_recorder_error: bool,
    pending_recorder_restart: bool,
    recorder_stopping: bool,
    recorder_stop_handle: Option<thread::JoinHandle<()>>,
    last_record_summary: Option<String>,
    nas_server: Option<recorder::NasVaultServer>,
    vault: Option<vault_transfer::VaultHandle>,
    shm_reader: Option<lanstream_shm::ShmVideoReader>,
    vcam_telemetry: lanstream_shm::VideoTelemetry,
    mic_bridge: Option<mic_bridge::MicBridgeHandle>,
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
            TabMode::NasVault => "nas".to_owned(),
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
        let mut caps = SystemSnapshot::collect();
        let (settings, settings_migrated) = load_or_default_settings(&caps, cli.mode_override);
        // Re-scan only when the remembered microphone name could change cable selection, so
        // startup does not pay for a second full device enumeration.
        let wanted_label = settings.mic_display_name.trim();
        if !wanted_label.is_empty()
            && caps.dedicated_mic_pair_label.as_deref() != Some(wanted_label)
        {
            caps = SystemSnapshot::collect_with_preferred_mic_label(wanted_label);
        }
        if settings_migrated && !cli.smoke_test && cli.screenshot_dir.is_none() {
            save_settings(&settings);
        }
        // Materialize fresh P2/P3 profile folders immediately so each profile's
        // independent settings file exists even before its first UI change.
        if profile::is_scoped() && !cli.smoke_test && cli.screenshot_dir.is_none() {
            let settings_path = get_app_data_dir().join("settings.json");
            if !settings_path.is_file() {
                save_settings(&settings);
            }
        }
        let (tx, rx) = mpsc::channel();
        let scanner = Arc::new(Mutex::new(None));
        let nas_scanner = Arc::new(Mutex::new(None));

        let mut app = Self {            vendor,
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
            nas_scanner,
            discovered_nas: Vec::new(),
            receiver_session: None,
            receiver_busy: false,
            receiver_connected: false,
            receiver_status_detail: "Sẵn sàng".to_owned(),
            recorder_session: None,
            user_wants_receiver: false,
            warned_recorder_error: false,
            pending_recorder_restart: false,
            recorder_stopping: false,
            recorder_stop_handle: None,
            last_record_summary: None,
            nas_server: None,
            vault: None,
            shm_reader: lanstream_shm::ShmVideoReader::open_default().ok(),
            vcam_telemetry: lanstream_shm::VideoTelemetry::default(),
            mic_bridge: None,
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
            if !profile::is_scoped() {
                app.ensure_vault_started();
            }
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

            if !profile::is_scoped() && !app.caps.firewall_ready && app.caps.elevated {
                app.spawn_install_firewall(true);
            }
            if !app.caps.vcam_ready && app.caps.elevated {
                app.spawn_register_vcam(true);
            }
            app.sync_mic_bridge();
            // Only auto-apply on launch when already elevated; otherwise the user triggers
            // the one-time UAC prompt from the "Áp dụng" button.
            if app.caps.elevated {
                app.ensure_mic_name_applied(true);
            }
            if !profile::is_scoped() {
                let tx_ts = app.tx.clone();
                let sc_ts = Arc::clone(&app.scanner);
                let nas_ts = Arc::clone(&app.nas_scanner);
                thread::spawn(move || {
                    if let Some(msg) = ensure_tailscale_lan_access() {
                        let _ = tx_ts.send(UiEvent::Log(msg));
                        if let Ok(guard) = sc_ts.lock() {
                            if let Some(ref sc) = *guard {
                                sc.scan_now();
                            }
                        }
                        if let Ok(guard) = nas_ts.lock() {
                            if let Some(ref sc) = *guard {
                                sc.scan_now();
                            }
                        }
                    }
                });
            }
            if app.settings.mode == TabMode::Receiver || app.settings.mode == TabMode::NasVault {
                app.ensure_scanner_started();
            }
            if !profile::is_scoped() {
                app.spawn_update_check(false);
            }
            if app.settings.mode == TabMode::Sender && app.settings.auto_start_sender {
                app.start_sender();
            }
            if app.settings.nas_auto_start && !profile::is_scoped() {
                app.start_nas_server();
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
                        TabMode::NasVault => "nas",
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
            if let Some(ref sc) = *guard {
                if !self.settings.last_sender_ip.trim().is_empty() {
                    sc.add_seed_ip(&self.settings.last_sender_ip);
                }
                if !self.settings.manual_ip.trim().is_empty() {
                    sc.add_seed_ip(&self.settings.manual_ip);
                }
            }
        }
        if let Ok(mut guard) = self.nas_scanner.lock() {
            if guard.is_none() {
                if let Ok(sc) = discovery::NasScanner::start(
                    discovery::LAN_NAS_DISCOVERY_PORT,
                    discovery::LAN_NAS_PORT,
                ) {
                    *guard = Some(sc);
                }
            }
            if let Some(ref sc) = *guard {
                if !self.settings.record_nas_ip.trim().is_empty() {
                    sc.add_seed_ip(&self.settings.record_nas_ip);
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
                if !self.smoke_mode && self.screenshot.is_none() {
                    if let Some(sel_ip) = self
                        .discovered_hosts
                        .iter()
                        .find(|h| format!("{}:{}", h.ip, h.stream_port) == self.selected_host_key)
                        .map(|h| h.ip.as_str())
                        .filter(|ip| *ip != "127.0.0.1")
                    {
                        if self.settings.last_sender_ip != sel_ip {
                            self.settings.last_sender_ip = sel_ip.to_owned();
                            sc.add_seed_ip(sel_ip);
                            save_settings(&self.settings);
                        }
                    }
                }
            }
        }
        if let Ok(guard) = self.nas_scanner.lock() {
            if let Some(ref sc) = *guard {
                self.discovered_nas = sc.nodes();
            }
        }
    }

    fn is_wifi_only_receiver(&self) -> bool {
        is_wifi_only_nics(&self.caps.nics)
    }

    fn apply_tiktok_preset(&mut self, resolution: &str, bitrate_mbps: u32, label: &str) {
        self.settings.resolution = resolution.to_owned();
        self.settings.fps = 60;
        self.settings.bitrate_mbps = bitrate_mbps;
        self.settings.video_codec = "H.264".to_owned();
        self.settings.virtual_capture_card = true;
        self.settings.auto_record_fhd = true;
        self.settings.wifi_zero_lag_spool = self.is_wifi_only_receiver();
        save_settings(&self.settings);
        let gb_per_hr = ((bitrate_mbps as f64) * 3600.0) / 8192.0;
        self.push_log(format!(
            "Đã bật cấu hình {label}: {resolution} @ 60 FPS | {bitrate_mbps} Mbps | H.264 | Tự lưu MP4 (~{gb_per_hr:.0} GB/giờ)."
        ));
    }

    fn selected_host(&self) -> Option<DiscoveredHost> {
        self.discovered_hosts
            .iter()
            .find(|h| format!("{}:{}", h.ip, h.stream_port) == self.selected_host_key)
            .cloned()
            .or_else(|| self.discovered_hosts.first().cloned())
    }

    fn resolved_mic_bridge_target(&self) -> Option<(String, String, bool)> {
        // Returns (render_endpoint_id, display_mic_label, is_secondary_cable)
        let ep = self.mic_render_endpoint()?;
        let lbl = if self.settings.audio_device == "mic_auto" {
            self.caps
                .dedicated_mic_pair_label
                .clone()
                .or_else(|| ep.mic_pair_name.clone())
                .unwrap_or_else(|| ep.name.clone())
        } else {
            ep.mic_pair_name
                .clone()
                .unwrap_or_else(|| ep.name.clone())
        };
        Some((ep.id.clone(), lbl, ep.is_secondary_cable))
    }

    /// Render endpoint that carries Machine 1's audio into Machine 2's microphone list.
    /// `mic_auto` chỉ dùng cáp phụ (CABLE-A/B); cáp chính dành cho TRUONGPHATDPI.
    fn mic_render_endpoint(&self) -> Option<AudioRenderEndpointInfo> {
        match self.settings.audio_device.as_str() {
            "vcam" | "default" | "" => None,
            // Chỉ dùng cáp phụ (CABLE-A/B, Hi-Fi...). Cáp chính `CABLE Input` dành cho app khác
            // (vd TRUONGPHATDPI "Mic đã lọc"); trộn hai nguồn vào một cáp sẽ gây tiếng đè nhau.
            "mic_auto" => self.caps.dedicated_mic_cable.clone(),
            explicit => self
                .caps
                .audio_details
                .iter()
                .find(|e| e.name == explicit)
                .cloned(),
        }
    }

    /// Applies the configured microphone name to the Windows capture endpoint so TikTok
    /// LIVE Studio / OBS list Machine 1's audio under a real microphone name.
    /// Returns whether the endpoint label actually changed.
    fn ensure_mic_name_applied(&mut self, silent: bool) -> bool {
        if self.smoke_mode || self.screenshot.is_some() {
            return false;
        }
        // Only profile 1 owns the shared virtual-cable label. Secondary profiles
        // must never rename endpoints that another live profile is using.
        if profile::is_scoped() {
            return false;
        }
        let wanted = self.settings.mic_display_name.trim().to_owned();
        if wanted.is_empty() {
            return false;
        }
        let Some(ep) = self.mic_render_endpoint() else {
            return false;
        };
        // Windows displays `<desc> (<adapter>)`, so compare against the prefix: a rename to
        // "Mic May 1" shows up as "Mic May 1 (VB-Audio Virtual Cable)".
        if let Some(cur) = ep.mic_pair_name.as_deref() {
            if cur.trim().starts_with(&wanted) {
                return false;
            }
        }
        let shown = ep
            .mic_pair_name
            .as_deref()
            .and_then(|cur| cur.trim().strip_suffix(')'))
            .and_then(|head| head.rsplit_once('('))
            .map(|(_, adapter)| adapter.trim().to_owned())
            .unwrap_or_default();
        match self.apply_mic_label(&ep.name, Some(&wanted)) {
            Ok(true) => {
                let shown_label = if shown.is_empty() {
                    wanted.clone()
                } else {
                    win_native::compose_endpoint_label(&wanted, &shown)
                };
                self.push_log(format!(
                    "Đã đặt tên micro Máy 2 thành \"{shown_label}\" — TikTok LIVE Studio sẽ thấy tên này."
                ));
                self.caps = SystemSnapshot::collect_with_preferred_mic_label(&wanted);
                true
            }
            Ok(false) => false,
            Err(e) => {
                if !silent {
                    self.banner_error = Some(e);
                } else {
                    self.push_log(format!("Chưa đổi được tên micro: {e}"));
                }
                false
            }
        }
    }

    /// Drops the custom label so Windows shows the driver's original name again.
    fn restore_mic_name(&mut self) {
        let Some(ep) = self.mic_render_endpoint() else {
            self.banner_error = Some("Chưa chọn cáp ảo để khôi phục tên micro.".to_owned());
            return;
        };
        match self.apply_mic_label(&ep.name, None) {
            Ok(_) => {
                self.push_log(format!(
                    "Đã khôi phục tên gốc cho micro của \"{}\".",
                    ep.name
                ));
                self.caps = SystemSnapshot::collect();
            }
            Err(e) => self.banner_error = Some(e),
        }
    }

    /// Runs the rename/restore directly when elevated, otherwise re-launches this app with
    /// `runas` so the MMDevices property write happens with Administrator rights.
    fn apply_mic_label(&self, render_name: &str, new_label: Option<&str>) -> Result<bool, String> {
        if self.caps.elevated {
            return match new_label {
                Some(name) => win_native::rename_paired_mic_for_render(render_name, name),
                None => win_native::restore_paired_mic_for_render(render_name),
            };
        }
        let mut args = vec![format!("--mic-render={render_name}")];
        match new_label {
            Some(name) => args.push(format!("--set-mic-name={name}")),
            None => args.push("--restore-mic-name".to_owned()),
        }
        let code = win_native::run_self_elevated(&args)?;
        match code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err("Windows từ chối đổi tên micro (kiểm tra quyền Quản trị).".to_owned()),
        }
    }

    /// Download + launch the official VB-Audio **Hi-Fi Cable** installer so Machine 2 gets a
    /// microphone endpoint TikTok LIVE Studio can actually select. (TikTok's RTC engine
    /// blacklists plain `CABLE Input/Output (VB-Audio Virtual Cable)`.) Downloading happens on
    /// a worker thread; the elevated launch is done on the UI thread, because the UAC prompt
    /// needs the interactive desktop.
    fn install_virtual_mic(&mut self) {
        let tx = self.tx.clone();
        self.push_log(
            "Đang chuẩn bị mic ảo: tải gói Hi-Fi Cable chính thức của VB-Audio (không đóng gói lại)."
                .to_owned(),
        );
        thread::spawn(move || {
            let progress = {
                let tx = tx.clone();
                move |msg: String| {
                    let _ = tx.send(UiEvent::Log(msg));
                }
            };
            match virtual_mic::prepare_installer(&progress) {
                Ok(setup) => {
                    let _ = tx.send(UiEvent::VirtualMicInstallerReady(setup));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::VirtualMicInstallFailed(e));
                }
            }
        });
    }

    /// Launches the prepared vendor installer elevated, then reports what to do next.
    fn launch_virtual_mic_installer(&mut self, setup: &Path) {
        match win_native::run_file_elevated(&setup.display().to_string(), "") {
            Ok(()) => {
                self.push_log(format!(
                    "Đã mở bộ cài Hi-Fi Cable: {}. Bấm Install rồi khởi động lại máy, sau đó quay lại đây bấm Quét lại.",
                    setup.display()
                ));
            }
            Err(e) => {
                self.record_error_telemetry("VirtualMicLaunchFailed", &e);
                self.banner_error = Some(e);
            }
        }
        self.caps.virtual_mic = virtual_mic::detect_state();
    }

    fn sync_mic_bridge(&mut self) {
        if self.smoke_mode || self.screenshot.is_some() {
            return;
        }
        let target_id = self.resolved_mic_bridge_target().map(|(id, _, _)| id);
        if let Some(ref br) = self.mic_bridge {
            br.set_target_id(target_id);
            br.set_gain_pct(self.settings.mic_gain_pct);
            br.set_muted(self.settings.mic_muted);
        } else if target_id.is_some() {
            self.mic_bridge = Some(mic_bridge::MicBridgeHandle::spawn(
                target_id,
                self.settings.mic_gain_pct,
                self.settings.mic_muted,
            ));
        }
    }

    fn spawn_refresh_caps(&mut self) {
        let tx = self.tx.clone();
        let preferred_label = self.settings.mic_display_name.clone();
        thread::spawn(move || {
            let caps = SystemSnapshot::collect_with_preferred_mic_label(&preferred_label);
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
        self.stop_recorder_blocking();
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
        self.stop_nas_server();

        if let Ok(mut guard) = self.scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }
        if let Ok(mut guard) = self.nas_scanner.lock() {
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
        if profile::is_scoped() {
            self.banner_error = Some(
                "Profile 2/3 chỉ dùng để thu hình. Hãy phát từ profile chính (P1).".to_owned(),
            );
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
            if !profile::is_scoped() {
                if let Some(msg) = ensure_tailscale_lan_access() {
                    let _ = tx.send(UiEvent::Log(msg));
                }
            }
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
        if let Ok(guard) = self.scanner.lock() {
            if let Some(ref sc) = *guard {
                sc.add_seed_ip(&ip);
            }
        }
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
        self.user_wants_receiver = true;
        self.receiver_status_detail = "Đang kết nối...".to_owned();
        if let Some(ref h) = host_opt {
            if h.ip != "127.0.0.1" {
                self.settings.last_sender_ip = h.ip.clone();
                if let Ok(guard) = self.scanner.lock() {
                    if let Some(ref sc) = *guard {
                        sc.add_seed_ip(&h.ip);
                    }
                }
            }
        }
        save_settings(&self.settings);

        let tx = self.tx.clone();
        let moon_exe = self.vendor.moonlight_exe.clone();
        let tap_dll = self.vendor.tap_dll.clone();
        let cfg = self.settings.clone();
        let client_name = local_computer_name();
        let available_audio = self.caps.audio_endpoints.clone();
        let scanner = Arc::clone(&self.scanner);

        thread::spawn(move || {
            let moon_exe = match profile::prepare_moonlight_runtime(&moon_exe) {
                Ok(p) => {
                    if profile::is_scoped() {
                        let _ = tx.send(UiEvent::Log(format!(
                            "P{} dùng Moonlight/cấu hình riêng: {}",
                            profile::active_slot(),
                            p.display()
                        )));
                    }
                    p
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::ReceiverFailed(e));
                    return;
                }
            };
            if !profile::is_scoped() {
                if let Some(msg) = ensure_tailscale_lan_access() {
                    let _ = tx.send(UiEvent::Log(msg));
                }
            }
            match win_native::apply_profile_voicemeeter_routing() {
                Ok(msg) => {
                    let _ = tx.send(UiEvent::Log(msg));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::Log(format!(
                        "Không áp dụng được định tuyến Voicemeeter cho P{}: {e}",
                        profile::active_slot()
                    )));
                }
            }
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

            let (width, height) = if cfg.resolution == "1920x1080" {
                (1920u32, 1080u32)
            } else {
                (1600u32, 900u32)
            };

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
                    fps: 60,
                    bitrate_kbps: cfg.bitrate_mbps.clamp(10, 500) * 1000,
                    display_mode: "windowed".to_owned(),
                    video_codec: cfg.video_codec.clone(),
                    audio_device: cfg.audio_device.clone(),
                    available_audio,
                    virtual_capture_card: cfg.virtual_capture_card,
                    force_software_decoder: !cfg.gpu_hardware_decode,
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

    fn probe_manual_nas_ip_async(&mut self) {
        self.ensure_scanner_started();
        if let Ok(guard) = self.nas_scanner.lock() {
            if let Some(ref sc) = *guard {
                sc.scan_now();
            }
        }
        let ip = self.settings.record_nas_ip.trim().to_owned();
        if ip.is_empty() {
            self.push_log("Đang quét Kho Lưu Trữ LANStream NAS trong LAN...".to_owned());
            return;
        }
        self.banner_error = None;
        save_settings(&self.settings);
        if let Ok(guard) = self.scanner.lock() {
            if let Some(ref sc) = *guard {
                sc.add_seed_ip(&ip);
            }
        }
        let tx = self.tx.clone();
        thread::spawn(move || match discovery::probe_manual_nas_ip(&ip, discovery::LAN_NAS_PORT) {
            Ok(nas) => {
                let _ = tx.send(UiEvent::Log(format!(
                    "Tìm thấy Kho NAS tại {}: {} ({} GB trống)",
                    nas.ip, nas.host_name, nas.free_gb
                )));
                let _ = tx.send(UiEvent::ManualNasFound(nas));
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(e));
            }
        });
    }

    fn resolve_record_target(&self) -> Result<recorder::RecordTarget, String> {
        if self.settings.record_use_lan_nas {
            let ep = self.settings.record_nas_ip.trim();
            let resolved = if !ep.is_empty() {
                ep.to_owned()
            } else if let Some(first) = self.discovered_nas.first() {
                if first.nas_port != discovery::LAN_NAS_PORT {
                    format!("{}:{}", first.ip, first.nas_port)
                } else {
                    first.ip.clone()
                }
            } else {
                return Err("Chưa tìm thấy Máy 3 LANStream NAS và chưa nhập IP Kho NAS.".to_owned());
            };
            Ok(recorder::RecordTarget::LanStreamNas { endpoint: resolved })
        } else {
            let folder = self.settings.record_path.trim();
            if folder.is_empty() {
                return Err("Chưa chọn thư mục Máy 2 hoặc đường dẫn SMB NAS.".to_owned());
            }
            Ok(recorder::RecordTarget::LocalOrSmb {
                folder: folder.to_owned(),
                smb_user: self.settings.record_smb_user.clone(),
                smb_pass: self.settings.record_smb_pass.clone(),
            })
        }
    }

    fn vault_local_dir(&self) -> PathBuf {
        let p = self.settings.record_path.trim();
        if p.is_empty() {
            PathBuf::from(default_record_path())
        } else {
            PathBuf::from(p)
        }
    }

    fn ensure_vault_started(&mut self) {
        if self.vault.is_some() {
            return;
        }
        let dir = self.vault_local_dir();
        let handle = vault_transfer::VaultHandle::start(
            dir,
            self.settings.nas_transfer_ip.trim().to_owned(),
            vault_transfer::DEFAULT_NAS_PORT,
            self.settings.nas_transfer_category.trim().to_owned(),
        );
        self.vault = Some(handle);
    }

    fn start_recorder(&mut self) {
        if self.recorder_session.is_some() {
            return;
        }
        if self.recorder_stopping {
            self.push_log(
                "Đang đồng bộ bản ghi trước sang Kho NAS, vui lòng đợi xong rồi bấm Ghi Ngay."
                    .to_owned(),
            );
            return;
        }
        let target = match self.resolve_record_target() {
            Ok(t) => t,
            Err(e) => {
                self.push_log(format!("Không thể bật ghi hình tự động: {e}"));
                self.banner_error = Some(e);
                return;
            }
        };
        let host_label = self
            .selected_host()
            .map(|h| h.host_name)
            .unwrap_or_else(|| "PC1".to_owned());
        let spool_dir = get_app_data_dir().join("Spool");
        // One session id per recorder start: every rotated part shares this prefix.
        let session_id = format!("{}", recorder::local_session_stamp());
        let opts = recorder::RecorderOpts {
            target,
            min_free_gb: 0,
            split_minutes: 0,
            spool_dir,
            host_label,
            wifi_zero_lag_spool: self.settings.wifi_zero_lag_spool,
            session_id: session_id.clone(),
            split_bytes: self.settings.record_split_bytes,
            source_gap_warn_secs: 5,
        };
        let tx = self.tx.clone();
        match recorder::RecorderSession::start(
            opts,
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            }),
        ) {
            Ok(rec) => {
                self.last_record_summary = None;
                self.recorder_session = Some(rec);
                self.push_log(format!("Phiên ghi hình mới: {session_id}"));
            }
            Err(e) => {
                self.banner_error = Some(e.clone());
                self.push_log(format!("Lỗi khởi tạo bộ ghi hình: {e}"));
            }
        }
    }

    /// Watches the live receiver status: if the stream drops mid-session, the recorder is
    /// finalized cleanly, and when the receiver reports connected again a fresh recorder session
    /// is armed so the next frames are captured without manual intervention.
    fn tick_recorder_watchdog(&mut self) {
        let Some(ref rec) = self.recorder_session else {
            return;
        };
        let st = rec.status();
        if st.last_error.is_some() && !self.warned_recorder_error {
            self.warned_recorder_error = true;
            if let Some(ref e) = st.last_error {
                self.push_log(format!("CẢNH BÁO ghi hình: {e}"));
            }
        }
        // The receiver reported it lost the stream; finalize the current segment immediately
        // rather than waiting for the recorder's own SHM timeout, then keep waiting for the
        // receiver's auto-reconnect to report `connected` again.
        if self.receiver_session.is_some()
            && !self.receiver_connected
            && st.recording
            && !st.finalizing
        {
            self.push_log(
                "Mất luồng thu hình: đang chốt an toàn đoạn đã ghi, sẽ tự ghi tiếp khi Máy 1 trở lại."
                    .to_owned(),
            );
            self.stop_recorder();
        }
    }

    fn stop_recorder(&mut self) {
        if let Some(rec) = self.recorder_session.take() {
            if let Some(prev_h) = self.recorder_stop_handle.take() {
                let _ = prev_h.join();
            }
            self.recorder_stopping = true;
            let tx = self.tx.clone();
            self.recorder_stop_handle = Some(thread::spawn(move || {
                let summary = rec.stop_with_summary();
                let _ = tx.send(UiEvent::RecorderStopped(summary));
            }));
        }
    }

    fn stop_recorder_blocking(&mut self) {
        if let Some(rec) = self.recorder_session.take() {
            let summary = rec.stop_with_summary();
            self.recorder_stopping = false;
            if let Some(msg) = summary {
                self.push_log(msg.clone());
                self.last_record_summary = Some(msg);
            }
        }
        if let Some(h) = self.recorder_stop_handle.take() {
            let _ = h.join();
            self.recorder_stopping = false;
        }
    }

    fn start_nas_server(&mut self) {
        if self.nas_server.is_some() {
            return;
        }
        let vault_dir_str = self.settings.nas_vault_dir.trim();
        let vault_dir = if vault_dir_str.is_empty() {
            PathBuf::from(default_nas_vault_dir())
        } else {
            PathBuf::from(vault_dir_str)
        };
        let tx = self.tx.clone();
        match recorder::NasVaultServer::start(
            vault_dir,
            format!("nas-{}", self.settings.host_id),
            local_computer_name(),
            discovery::LAN_NAS_PORT,
            discovery::LAN_NAS_DISCOVERY_PORT,
            self.settings.nas_min_free_gb,
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            }),
        ) {
            Ok(srv) => {
                self.nas_server = Some(srv);
            }
            Err(e) => {
                self.banner_error = Some(e.clone());
                self.record_error_telemetry("NasVaultStartError", &e);
            }
        }
    }

    fn stop_nas_server(&mut self) {
        if let Some(srv) = self.nas_server.take() {
            srv.stop();
            self.push_log("Đã dừng Kho Lưu Trữ NAS.".to_owned());
        }
    }

    fn extract_host_only(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with(r"\\") {
            return trimmed
                .trim_start_matches('\\')
                .split('\\')
                .find(|s| !s.is_empty())
                .map(|s| s.to_owned());
        }
        let host = trimmed.split(':').next().unwrap_or("").trim();
        if host.is_empty() {
            None
        } else {
            Some(host.to_owned())
        }
    }

    fn resolve_nas_endpoint_ip(&self) -> Option<String> {
        if let Some(ip) = Self::extract_host_only(&self.settings.record_nas_ip) {
            return Some(ip);
        }
        if !self.settings.record_use_lan_nas && self.settings.record_path.trim().starts_with(r"\\")
        {
            if let Some(ip) = Self::extract_host_only(&self.settings.record_path) {
                return Some(ip);
            }
        }
        if let Some(first) = self.discovered_nas.first() {
            return Some(first.ip.clone());
        }
        if self.nas_server.is_some() {
            return Some("127.0.0.1".to_owned());
        }
        None
    }

    fn resolve_explorer_folder(&self) -> Option<String> {
        if !self.settings.record_use_lan_nas {
            let trimmed = self.settings.record_path.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if Path::new(r"Z:\LANStream").exists() {
            return Some(r"Z:\LANStream".to_owned());
        }
        self.resolve_nas_endpoint_ip()
            .map(|ip| format!(r"\\{ip}\NAS\LANStream"))
    }

    fn open_nas_replay_browser(&mut self) {
        let Some(ip) = self.resolve_nas_endpoint_ip() else {
            self.push_log("Chưa có địa chỉ Kho NAS để mở trình xem Replay Web.".to_owned());
            return;
        };
        let url = format!("http://{ip}:48199");
        telemetry::open_url_in_browser(&url);
        self.push_log(format!("Đang mở trình xem Replay FHD trên NAS: {url}"));
    }

    fn open_folder_in_explorer(&mut self, dir_str: &str) {
        let trimmed = dir_str.trim();
        if trimmed.is_empty() {
            return;
        }
        if !trimmed.starts_with(r"\\") && !Path::new(trimmed).exists() {
            let _ = std::fs::create_dir_all(trimmed);
        }
        let dir_path = Path::new(trimmed);
        win_native::refresh_known_nas_explorer_dirs(Some(dir_path));
        let newest_mp4 = win_native::newest_lanstream_mp4_in_dir(dir_path);
        if newest_mp4.is_none()
            && self
                .recorder_session
                .as_ref()
                .map(|r| r.status().using_wifi_zero_lag_spool)
                .unwrap_or(false)
        {
            self.push_log(
                "Đang ghi trên đệm SSD Máy 2 chống trễ Wi-Fi; tệp MP4 sẽ tự động sang Z:\\LANStream ngay khi bấm Dừng Lưu hoặc Ngắt Thu."
                    .to_owned(),
            );
        }
        let spawn_res = if let Some(ref mp4) = newest_mp4 {
            std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", mp4.display()))
                .spawn()
        } else {
            std::process::Command::new("explorer.exe")
                .arg(trimmed)
                .spawn()
        };
        if let Err(e) = spawn_res {
            self.push_log(format!("Không mở được thư mục {trimmed}: {e}"));
        }
    }

    fn stop_receiver(&mut self) {
        self.user_wants_receiver = false;
        self.stop_recorder();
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
                    self.sync_mic_bridge();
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
                    if host.ip != "127.0.0.1" && self.settings.last_sender_ip != host.ip {
                        self.settings.last_sender_ip = host.ip.clone();
                        save_settings(&self.settings);
                    }
                    if let Ok(guard) = self.scanner.lock() {
                        if let Some(ref sc) = *guard {
                            sc.add_seed_ip(&host.ip);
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
                UiEvent::ManualNasFound(nas) => {
                    self.settings.record_nas_ip = if nas.nas_port != discovery::LAN_NAS_PORT {
                        format!("{}:{}", nas.ip, nas.nas_port)
                    } else {
                        nas.ip.clone()
                    };
                    save_settings(&self.settings);
                    if let Ok(guard) = self.nas_scanner.lock() {
                        if let Some(ref sc) = *guard {
                            sc.add_seed_ip(&nas.ip);
                            sc.upsert_manual(nas.clone());
                        }
                    }
                    if !self
                        .discovered_nas
                        .iter()
                        .any(|n| n.host_id == nas.host_id)
                    {
                        self.discovered_nas.push(nas);
                    }
                }
                UiEvent::ReceiverStarted(sess) => {
                    self.receiver_busy = false;
                    self.receiver_connected = true;
                    self.receiver_session = Some(sess);
                    if self.settings.auto_record_fhd {
                        self.start_recorder();
                    }
                }
                UiEvent::ReceiverFailed(e) => {
                    self.stop_recorder();
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                    self.record_error_telemetry("ReceiverFailed", &e);
                    self.banner_error = Some(e);
                }
                UiEvent::ReceiverStatus(connected, detail) => {
                    self.receiver_connected = connected;
                    self.receiver_status_detail = detail;
                    // A reconnect attempt after a dropped stream: bring the recorder back so the
                    // next healthy stream is captured into a new part automatically.
                    if connected
                        && self.settings.auto_record_fhd
                        && self.receiver_session.is_some()
                        && self.recorder_session.is_none()
                    {
                        if self.recorder_stopping {
                            self.pending_recorder_restart = true;
                        } else {
                            self.start_recorder();
                        }
                    }
                }
                UiEvent::ReceiverStopped => {
                    self.stop_recorder();
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                    // Receiver stopped by the user: do not auto-restart it.
                    self.user_wants_receiver = false;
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
                UiEvent::RecorderStopped(summary) => {
                    self.recorder_stopping = false;
                    if let Some(h) = self.recorder_stop_handle.take() {
                        let _ = h.join();
                    }
                    if let Some(msg) = summary {
                        self.push_log(msg.clone());
                        self.last_record_summary = Some(msg);
                    }
                    // If the receiver came back while the previous segment was still closing,
                    // arm a fresh recorder session now.
                    if self.pending_recorder_restart {
                        self.pending_recorder_restart = false;
                        if self.settings.auto_record_fhd
                            && self.receiver_session.is_some()
                            && self.receiver_connected
                            && self.recorder_session.is_none()
                        {
                            self.start_recorder();
                        }
                    }
                }
                UiEvent::VirtualMicInstallerReady(setup) => {
                    self.launch_virtual_mic_installer(&setup);
                }
                UiEvent::VirtualMicInstallFailed(e) => {
                    self.record_error_telemetry("VirtualMicInstallFailed", &e);
                    self.banner_error = Some(e);
                    self.caps.virtual_mic = virtual_mic::detect_state();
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
                let file_name = match shot.step {
                    0 => "sender.png",
                    1 => "receiver.png",
                    _ => "nas.png",
                };
                let _ = save_color_image_png(&img, &shot.dir.join(file_name));
                shot.waiting_shot = false;
                shot.frames_waited = 0;
                if shot.step == 0 {
                    shot.step = 1;
                    self.settings.mode = TabMode::Receiver;
                } else if shot.step == 1 {
                    shot.step = 2;
                    self.settings.mode = TabMode::NasVault;
                } else {
                    self.screenshot = Some(shot);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
            } else if !shot.waiting_shot {
                self.settings.mode = match shot.step {
                    0 => TabMode::Sender,
                    1 => TabMode::Receiver,
                    _ => TabMode::NasVault,
                };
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
                                    || self.nas_server.is_some()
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

                                let is_recording_now = self
                                    .recorder_session
                                    .as_ref()
                                    .map(|r| r.status().recording)
                                    .unwrap_or(false);
                                let state_label = if self.receiver_connected && is_recording_now {
                                    "ĐANG THU + LƯU"
                                } else if self.sender_session.is_some() {
                                    "ĐANG PHÁT"
                                } else if self.receiver_connected {
                                    "ĐANG THU"
                                } else if self.nas_server.is_some() {
                                    "KHO NAS BẬT"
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

                // Flush 30px 3-Tab Strip
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.add_space(12.0);
                    let tabs = [
                        (TabMode::Sender, "Máy 1: Phát Tín Hiệu", 196.0),
                        (TabMode::Receiver, "Máy 2: Capture Card Không Dây", 222.0),
                        (TabMode::NasVault, "Máy 3: Kho Lưu Trữ NAS", 202.0),
                    ];
                    for (tab, label, w) in tabs {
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
                            .min_size(Vec2::new(w, 30.0)),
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
                            if matches!(tab, TabMode::Receiver | TabMode::NasVault) {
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

    /// "Kho tạm trên máy": lists every finished recording in the local staging folder and offers
    /// per-file / bulk verified transfer to the NAS. Works even when the recorder is stopped.
    fn draw_vault_panel(&mut self, ui: &mut egui::Ui) {
        if self.vault.is_none() {
            self.ensure_vault_started();
        }
        let mut changed_target = false;
        let mut refresh_vault = false;
        let mut enqueue_one: Option<String> = None;
        let mut enqueue_all = false;
        let (st, local_dir) = match self.vault.as_ref() {
            Some(vault) => (vault.status(), vault.local_dir().to_path_buf()),
            None => return,
        };
        {
            pane_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_max_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Kho tạm trên máy — chuyển bản ghi sang NAS")
                            .color(FG)
                            .strong()
                            .size(12.5),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if compact_button(ui, "Làm mới", false, true).clicked() {
                            refresh_vault = true;
                        }
                        let pending = st.items.iter().filter(|i| {
                            matches!(i.state, vault_transfer::TransferState::LocalOnly | vault_transfer::TransferState::Failed(_))
                        }).count();
                        if compact_button(ui, "Chuyển tất cả vào NAS", pending > 0 && !st.active, pending > 0)
                            .on_hover_text("Chuyển mọi tệp chưa/ lỗi chuyển sang NAS; bản trên máy được giữ lại")
                            .clicked()
                        {
                            enqueue_all = true;
                        }
                    });
                });
                ui.add_space(5.0);

                // Target configuration for transfers.
                ui.horizontal(|ui| {
                    ui.label(RichText::new("NAS đích:").color(FG_DIM).size(11.0));
                    if ui
                        .add(
                            TextEdit::singleline(&mut self.settings.nas_transfer_ip)
                                .hint_text("192.168.1.200")
                                .desired_width(140.0),
                        )
                        .changed()
                    {
                        changed_target = true;
                    }
                    if ui
                        .add(
                            TextEdit::singleline(&mut self.settings.nas_transfer_category)
                                .hint_text("Unedited / Edited")
                                .desired_width(120.0),
                        )
                        .changed()
                    {
                        changed_target = true;
                    }
                    ui.label(RichText::new("Thư mục trên NAS (Unedited / Edited)").color(FG_MUTE).size(10.5));
                });
                if changed_target {
                    save_settings(&self.settings);
                }
                if st.active {
                    let pct = if st.total_bytes > 0 {
                        (st.sent_bytes.saturating_mul(100) / st.total_bytes) as u32
                    } else {
                        0
                    };
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Đang chuyển {} tới {}:{} [{}] {}/{} — {}%",
                            st.active_file.as_deref().unwrap_or(""),
                            st.target_ip,
                            st.target_port,
                            st.category,
                            format_bytes_human(st.sent_bytes),
                            format_bytes_human(st.total_bytes),
                            pct
                        ))
                        .color(ACCENT)
                        .monospace()
                        .size(11.0),
                    );
                } else if let Some(ref err) = st.last_error {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Lần chuyển trước lỗi: {err}")).color(RED_TEXT).size(11.0),
                    );
                }
                ui.add_space(6.0);

                if st.items.is_empty() {
                    well_frame().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new(format!(
                                "Chưa có tệp MP4 nào trong {}.",
                                local_dir.display()
                            ))
                            .color(FG_DIM)
                            .size(11.5),
                        );
                    });
                    return;
                }

                table_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.set_max_width(ui.available_width());
                    ScrollArea::vertical()
                        .id_salt("vault_table_scroll")
                        .max_height(190.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            Grid::new("vault_grid")
                                .num_columns(5)
                                .spacing([10.0, 5.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for hdr in ["Tệp trên máy", "Dung lượng", "Trạng thái", "Ghi chú", ""] {
                                        ui.label(
                                            RichText::new(hdr)
                                                .color(FG_MUTE)
                                                .strong()
                                                .size(11.0),
                                        );
                                    }
                                    ui.end_row();
                                    for item in &st.items {
                                        ui.label(
                                            RichText::new(truncate_text(&item.file_name, 42))
                                                .color(FG)
                                                .monospace()
                                                .size(11.0),
                                        );
                                        ui.label(
                                            RichText::new(format_bytes_human(item.size_bytes))
                                                .color(FG_DIM)
                                                .monospace()
                                                .size(11.0),
                                        );
                                        let (lbl, col) = match &item.state {
                                            vault_transfer::TransferState::LocalOnly => ("Ở máy", FG_DIM),
                                            vault_transfer::TransferState::Queued => ("Trong hàng đợi", AMBER),
                                            vault_transfer::TransferState::Transferring { sent, total } => {
                                                let _ = (sent, total);
                                                ("Đang chuyển...", ACCENT)
                                            }
                                            vault_transfer::TransferState::Verified { .. } => ("Đã xác minh trên NAS", OK),
                                            vault_transfer::TransferState::Failed(_) => ("Lỗi", RED_TEXT),
                                        };
                                        ui.label(RichText::new(lbl).color(col).size(11.0));
                                        ui.label(
                                            RichText::new(truncate_text(&item.message, 46))
                                                .color(FG_MUTE)
                                                .size(10.5),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let can_send = matches!(
                                                item.state,
                                                vault_transfer::TransferState::LocalOnly
                                                    | vault_transfer::TransferState::Failed(_)
                                            ) && !st.active;
                                            if compact_button(ui, "Chuyển vào NAS", false, can_send).clicked() {
                                                enqueue_one = Some(item.file_name.clone());
                                            }
                                        });
                                        ui.end_row();
                                    }
                                });
                        });
                });
                ui.add_space(3.0);
                ui.label(
                    RichText::new("Tệp trên máy luôn được giữ lại sau khi chuyển; chỉ đánh dấu đã chuyển khi NAS xác nhận đủ byte + SHA-256.")
                        .color(FG_MUTE)
                        .size(10.5),
                );
            });
        }
        if changed_target {
            if let Some(ref vault) = self.vault {
                vault.configure(
                    self.settings.nas_transfer_ip.trim().to_owned(),
                    vault_transfer::DEFAULT_NAS_PORT,
                    self.settings.nas_transfer_category.trim().to_owned(),
                );
            }
        }
        if refresh_vault {
            if let Some(ref vault) = self.vault {
                vault.refresh();
            }
        }
        if enqueue_all {
            if let Some(ref vault) = self.vault {
                let n = vault.enqueue_all_pending();
                self.push_log(format!("Đã xếp hàng chuyển {n} tệp vào NAS."));
            }
        }
        if let Some(name) = enqueue_one {
            if let Some(ref vault) = self.vault {
                vault.enqueue(&name);
                self.push_log(format!("Đã xếp hàng chuyển vào NAS: {name}"));
            }
        }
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
                ui.set_max_width(ui.available_width());
                let locked = self.receiver_session.is_some() || self.receiver_busy;
                let mut preset_action: Option<(&'static str, u32, &'static str)> = None;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Thiết lập Thu").color(FG).strong().size(12.5));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if compact_button(ui, "Full HD 1080p", false, !locked)
                            .on_hover_text("1920x1080 @ 60 FPS | 60 Mbps | H.264 | Tự lưu MP4 (~26 GB/giờ)")
                            .clicked()
                        {
                            preset_action = Some(("1920x1080", 60, "Full HD 1080p 60 FPS"));
                        }
                        if compact_button(ui, "Mặc định 900p", false, !locked)
                            .on_hover_text("1600x900 @ 60 FPS | 60 Mbps | H.264 | Tự lưu MP4 (~26 GB/giờ)")
                            .clicked()
                        {
                            preset_action = Some(("1600x900", 60, "Mặc định 900p 60 FPS"));
                        }
                    });
                });
                if let Some((res, mbps, lbl)) = preset_action {
                    self.apply_tiktok_preset(res, mbps, lbl);
                }
                ui.add_space(6.0);

                ui.add_enabled_ui(!locked, |ui| {
                    ui.columns(2, |c| {
                        c[0].label(RichText::new("Độ phân giải (Khóa 60 FPS)").color(FG_DIM).size(11.5));
                        let cur_res = if self.settings.resolution == "1920x1080" {
                            "1920x1080"
                        } else {
                            "1600x900"
                        };
                        let rf_lbl = format!("{cur_res} @ 60 FPS");
                        ComboBox::from_id_salt("rec_res_fps")
                            .width(c[0].available_width())
                            .selected_text(rf_lbl)
                            .show_ui(&mut c[0], |ui| {
                                for (res, lbl) in [
                                    ("1600x900", "1600x900 @ 60 FPS (Mặc định)"),
                                    ("1920x1080", "1920x1080 @ 60 FPS (Full HD)"),
                                ] {
                                    if ui
                                        .selectable_label(cur_res == res, lbl)
                                        .clicked()
                                    {
                                        self.settings.resolution = res.to_owned();
                                        self.settings.fps = 60;
                                        save_settings(&self.settings);
                                    }
                                }
                            });

                        c[1].label(RichText::new("Băng thông (10-500 Mbps)").color(FG_DIM).size(11.5));
                        const BITRATE_PRESETS: [(u32, &str); 10] = [
                            (30, "30 Mbps (Tiết kiệm ổ)"),
                            (50, "50 Mbps (Nhẹ mượt)"),
                            (60, "60 Mbps (Mặc định Chuẩn)"),
                            (70, "70 Mbps (Wi-Fi / LAN Tốt)"),
                            (100, "100 Mbps (Wi-Fi / LAN Cao)"),
                            (150, "150 Mbps (LAN Cao)"),
                            (200, "200 Mbps (LAN Siêu nét)"),
                            (300, "300 Mbps (LAN Extreme)"),
                            (400, "400 Mbps (LAN Super)"),
                            (500, "500 Mbps (LAN Max)"),
                        ];
                        let br_label = BITRATE_PRESETS
                            .iter()
                            .find(|&&(v, _)| v == self.settings.bitrate_mbps)
                            .map(|&(_, s)| s.to_owned())
                            .unwrap_or_else(|| format!("{} Mbps (Tùy chỉnh)", self.settings.bitrate_mbps));
                        c[1].horizontal(|ui| {
                            let combo_w = (ui.available_width() - 62.0).max(110.0);
                            ComboBox::from_id_salt("rec_bitrate")
                                .width(combo_w)
                                .selected_text(truncate_text(&br_label, 19))
                                .show_ui(ui, |ui| {
                                    for &(val, lbl) in &BITRATE_PRESETS {
                                        if ui
                                            .selectable_value(&mut self.settings.bitrate_mbps, val, lbl)
                                            .changed()
                                        {
                                            save_settings(&self.settings);
                                        }
                                    }
                                });
                            if ui
                                .add_sized(
                                    [56.0, 22.0],
                                    DragValue::new(&mut self.settings.bitrate_mbps)
                                        .range(10..=500)
                                        .speed(5)
                                        .suffix(" M"),
                                )
                                .changed()
                            {
                                save_settings(&self.settings);
                            }
                        });
                    });

                    if self.is_wifi_only_receiver() && self.settings.bitrate_mbps > 150 {
                        ui.add_space(5.0);
                        Frame::none()
                            .fill(WELL)
                            .stroke(Stroke::new(1.0_f32, AMBER))
                            .rounding(Rounding::same(RADIUS_CTRL))
                            .inner_margin(Margin::symmetric(8.0, 4.0))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.set_max_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(
                                                "Wi-Fi bán song công: >150M dễ nghẽn Router. Khuyên 60-100M.",
                                            )
                                            .color(AMBER)
                                            .size(10.5),
                                        )
                                        .wrap(),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if compact_button(ui, "Đặt 60M", false, !locked).clicked() {
                                            self.settings.bitrate_mbps = 60;
                                            save_settings(&self.settings);
                                        }
                                    });
                                });
                            });
                    }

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
                        let aud_lbl = if self.settings.audio_device == "mic_auto" {
                            "VB-MicMay1 (Cáp ảo rảnh)".to_owned()
                        } else if self.settings.audio_device == "vcam" {
                            "Capture Card Ảo (Tắt loa Máy 2)".to_owned()
                        } else if self.settings.audio_device == "default" {
                            "Loa mặc định Windows".to_owned()
                        } else {
                            self.settings.audio_device.clone()
                        };
                        let mut audio_changed = false;
                        ComboBox::from_id_salt("rec_audio")
                            .width(c[1].available_width())
                            .selected_text(truncate_text(&aud_lbl, 26))
                            .show_ui(&mut c[1], |ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.audio_device,
                                        "mic_auto".to_owned(),
                                        "VB-MicMay1 (Cáp ảo rảnh)",
                                    )
                                    .changed()
                                {
                                    audio_changed = true;
                                }
                                if ui
                                    .selectable_value(
                                        &mut self.settings.audio_device,
                                        "vcam".to_owned(),
                                        "Capture Card Ảo (Tắt loa Máy 2)",
                                    )
                                    .changed()
                                {
                                    audio_changed = true;
                                }
                                for ep in &self.caps.audio_details {
                                    let tag = if ep.is_secondary_cable && !ep.in_use_by_other {
                                        format!("{} [Cáp ảo rảnh]", ep.name)
                                    } else if ep.is_virtual_cable && ep.in_use_by_other {
                                        format!("{} [Đang bận]", ep.name)
                                    } else if ep.is_virtual_cable {
                                        format!("{} [Cáp ảo]", ep.name)
                                    } else {
                                        ep.name.clone()
                                    };
                                    if ui
                                        .selectable_value(
                                            &mut self.settings.audio_device,
                                            ep.name.clone(),
                                            tag,
                                        )
                                        .changed()
                                    {
                                        audio_changed = true;
                                    }
                                }
                                if ui
                                    .selectable_value(
                                        &mut self.settings.audio_device,
                                        "default".to_owned(),
                                        "Loa mặc định Windows",
                                    )
                                    .changed()
                                {
                                    audio_changed = true;
                                }
                            });
                        if audio_changed {
                            save_settings(&self.settings);
                            self.sync_mic_bridge();
                        }
                    });

                    ui.add_space(6.0);
                    ui.columns(2, |c| {
                        c[0].label(RichText::new("Chuẩn nén Video").color(FG_DIM).size(11.5));
                        let codec_lbl = match self.settings.video_codec.as_str() {
                            "HEVC" => "HEVC / H.265 (Nét cao)",
                            "auto" => "Tự động (Theo GPU Máy 1)",
                            _ => "H.264 (CAVLC Siêu mượt)",
                        };
                        ComboBox::from_id_salt("rec_codec")
                            .width(c[0].available_width())
                            .selected_text(truncate_text(codec_lbl, 26))
                            .show_ui(&mut c[0], |ui| {
                                for (val, lbl) in [
                                    ("H.264", "H.264 (CAVLC Siêu mượt)"),
                                    ("HEVC", "HEVC / H.265 (Nét cao)"),
                                    ("auto", "Tự động (Theo GPU Máy 1)"),
                                ] {
                                    if ui
                                        .selectable_value(
                                            &mut self.settings.video_codec,
                                            val.to_owned(),
                                            lbl,
                                        )
                                        .changed()
                                    {
                                        save_settings(&self.settings);
                                    }
                                }
                            });

                        c[1].label(RichText::new("Giải mã Máy 2").color(FG_DIM).size(11.5));
                        let dec_lbl = if self.settings.gpu_hardware_decode {
                            "GPU Phần cứng (D3D11VA)"
                        } else {
                            "CPU Đa luồng (An toàn iGPU)"
                        };
                        ComboBox::from_id_salt("rec_decoder")
                            .width(c[1].available_width())
                            .selected_text(truncate_text(dec_lbl, 26))
                            .show_ui(&mut c[1], |ui| {
                                for (val, lbl) in [
                                    (false, "CPU Đa luồng (An toàn iGPU)"),
                                    (true, "GPU Phần cứng (D3D11VA)"),
                                ] {
                                    if ui
                                        .selectable_value(
                                            &mut self.settings.gpu_hardware_decode,
                                            val,
                                            lbl,
                                        )
                                        .changed()
                                    {
                                        save_settings(&self.settings);
                                    }
                                }
                            });
                    });
                    if self.settings.gpu_hardware_decode && is_intel_igpu_only(&self.caps.hw) {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Cảnh báo: Intel Iris Xe dùng D3D11VA chung với TikTok dễ gây lỗi 0x887A0005. Nên chọn CPU Đa luồng.",
                            )
                            .color(AMBER)
                            .size(10.5),
                        );
                    }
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
                ui.set_max_width(ui.available_width());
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
                            "{}x{} @ 60 FPS (Thuần NV12)",
                            self.vcam_telemetry.width, self.vcam_telemetry.height
                        ),
                        OK,
                    )
                } else {
                    ("Chờ tín hiệu (1600x900 @ 60 NV12)".to_owned(), FG_MUTE)
                };

                let mic_target = self.resolved_mic_bridge_target();
                let (aud_row_txt, aud_row_led) = match self.settings.audio_device.as_str() {
                    "vcam" => ("LANStream Capture Card (Tự khớp)".to_owned(), None),
                    "default" => ("Loa mặc định Windows".to_owned(), None),
                    _ => match &mic_target {
                        Some((_, lbl, _)) => (truncate_text(lbl, 34), Some(OK)),
                        None => ("Chưa có cáp ảo thứ 2 rảnh".to_owned(), Some(AMBER)),
                    },
                };

                let capture_card_label = match profile::active_slot() {
                    2 => "LANStream Capture P2",
                    3 => "LANStream Capture P3",
                    _ => "LANStream Capture Card",
                };
                let rows = vec![
                    ("Driver Capture Card", drv_txt, Some(drv_led)),
                    ("Thiết bị Hình", capture_card_label.to_owned(), None),
                    ("Thiết bị Tiếng", aud_row_txt, aud_row_led),
                    ("Tín hiệu Capture", sig_txt, Some(sig_led)),
                ];
                draw_kv_table(ui, "Mục", "Giá trị", &rows, None);

                if self.settings.audio_device != "vcam" && self.settings.audio_device != "default" {
                    ui.add_space(6.0);
                    well_frame().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let peak_pm = self
                            .mic_bridge
                            .as_ref()
                            .map(|b| b.peak_permille())
                            .unwrap_or(0);
                        let active_out = self
                            .mic_bridge
                            .as_ref()
                            .is_some_and(|b| b.is_output_active());
                        let peak_db = mic_bridge::peak_permille_to_db(peak_pm);
                        let led_col = if self.settings.mic_muted {
                            AMBER
                        } else if active_out {
                            OK
                        } else if mic_target.is_some() {
                            FG_MUTE
                        } else {
                            AMBER
                        };
                        ui.horizontal(|ui| {
                            draw_led(ui, led_col);
                            ui.label(
                                RichText::new(truncate_text(
                                    mic_target
                                        .as_ref()
                                        .map(|(_, lbl, _)| lbl.as_str())
                                        .unwrap_or("Micro Máy 1"),
                                    30,
                                ))
                                .color(FG)
                                .strong()
                                .size(11.5),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let mute_lbl = if self.settings.mic_muted {
                                    "Mở tiếng"
                                } else {
                                    "Tắt tiếng"
                                };
                                if compact_button(ui, mute_lbl, self.settings.mic_muted, true)
                                    .clicked()
                                {
                                    self.settings.mic_muted = !self.settings.mic_muted;
                                    save_settings(&self.settings);
                                    self.sync_mic_bridge();
                                }
                                let db_txt = if peak_pm == 0 || self.settings.mic_muted {
                                    "-- dB".to_owned()
                                } else {
                                    format!("{peak_db:.0} dB")
                                };
                                ui.label(
                                    RichText::new(db_txt)
                                        .color(FG_DIM)
                                        .monospace()
                                        .size(10.5),
                                );
                            });
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Âm lượng").color(FG_DIM).size(11.0));
                            let mut gain_val = self.settings.mic_gain_pct;
                            let slider = egui::Slider::new(&mut gain_val, 0..=300)
                                .suffix("%")
                                .show_value(true);
                            if ui.add_sized([ui.available_width().min(190.0), 18.0], slider).changed()
                            {
                                self.settings.mic_gain_pct = gain_val;
                                save_settings(&self.settings);
                                self.sync_mic_bridge();
                            }
                        });

                        ui.add_space(3.0);
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 6.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect_filled(bar_rect, Rounding::same(1.0), DECK);
                        ui.painter().rect_stroke(
                            bar_rect,
                            Rounding::same(1.0),
                            Stroke::new(1.0_f32, HAIR),
                        );
                        if peak_pm > 0 && !self.settings.mic_muted {
                            let frac = ((peak_pm as f32) / 1000.0).clamp(0.0, 1.0);
                            let fill_w = (bar_rect.width() - 2.0).max(0.0) * frac;
                            let fill_col = if peak_pm > 920 {
                                RED
                            } else if peak_pm > 750 {
                                AMBER
                            } else {
                                ACCENT
                            };
                            let fill_rect = egui::Rect::from_min_size(
                                bar_rect.min + Vec2::new(1.0, 1.0),
                                Vec2::new(fill_w, (bar_rect.height() - 2.0).max(0.0)),
                            );
                            ui.painter()
                                .rect_filled(fill_rect, Rounding::same(0.0), fill_col);
                        }

                        if let Some((_, ref lbl, _)) = mic_target {
                            ui.add_space(5.0);
                            ui.label(
                                RichText::new(format!("Tên TikTok thấy: {lbl}"))
                                    .color(FG_DIM)
                                    .size(10.5),
                            );
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Tên micro").color(FG_DIM).size(11.0));
                                let resp = ui.add(
                                    TextEdit::singleline(&mut self.settings.mic_display_name)
                                        .hint_text(default_mic_display_name())
                                        .desired_width((ui.available_width() - 150.0).max(140.0)),
                                );
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(Key::Enter))
                                {
                                    save_settings(&self.settings);
                                    self.ensure_mic_name_applied(false);
                                }
                                if compact_button(ui, "Áp dụng", true, true).clicked() {
                                    save_settings(&self.settings);
                                    self.ensure_mic_name_applied(false);
                                }
                            });
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                if compact_button(ui, "Khôi phục tên gốc", false, true).clicked() {
                                    self.restore_mic_name();
                                }
                                if compact_button(ui, "Quét lại", false, true).clicked() {
                                    self.spawn_refresh_caps();
                                }
                            });
                            if !self.caps.elevated {
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new(
                                        "Đổi tên micro cần quyền Quản trị: Windows sẽ hỏi UAC một lần.",
                                    )
                                    .color(FG_MUTE)
                                    .size(10.5),
                                );
                            }
                        } else {
                            ui.add_space(4.0);
                            let (msg, col) = match self.caps.virtual_mic {
                                virtual_mic::VirtualMicState::Missing => (
                                    "Máy 2 chưa có Voicemeeter. Bấm Cài mic ảo để app tự tải và cài Voicemeeter chính thức của VB-Audio (cần quyền Admin và một lần khởi động lại).",
                                    AMBER,
                                ),
                                virtual_mic::VirtualMicState::DriverInstalledRebootPending => (
                                    "Đã cài Voicemeeter nhưng Windows chưa tạo thiết bị. Hãy khởi động lại máy rồi bấm Quét lại.",
                                    AMBER,
                                ),
                                virtual_mic::VirtualMicState::Ready => (
                                    "Đã sẵn sàng: Voicemeeter AUX Input -> Out B2 (không dùng VB-CABLE).",
                                    AMBER,
                                ),
                            };
                            ui.label(RichText::new(msg).color(col).size(10.5));
                            ui.add_space(3.0);
                            ui.horizontal(|ui| {
                                if self.caps.virtual_mic
                                    != virtual_mic::VirtualMicState::Ready
                                    && primary_button(ui, "Cài mic ảo", true).clicked()
                                {
                                    self.install_virtual_mic();
                                }
                                if compact_button(ui, "Quét lại", false, true).clicked() {
                                    self.spawn_refresh_caps();
                                }
                            });
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(
                                    "Dùng VB-Audio Voicemeeter (AUX -> Out B2, miễn phí/donationware). TRUONGPHATDPI dùng kênh Input -> Out B1 nên không bao giờ lẫn tiếng.",
                                )
                                .color(FG_MUTE)
                                .size(9.5),
                            );
                        }
                    });
                }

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

        let vault_local = self.vault_local_dir();
        let vault_display = vault_local.to_string_lossy().into_owned();
        let dir_changed = self.settings.record_path.trim() != vault_display;
        let _ = dir_changed;
        pane_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_max_width(ui.available_width());
            let rec_active = self.recorder_session.is_some();
            let rec_status = self
                .recorder_session
                .as_ref()
                .map(|r| r.status())
                .unwrap_or_default();

            ui.horizontal(|ui| {
                if ui
                    .checkbox(
                        &mut self.settings.auto_record_fhd,
                        RichText::new(
                            "Tự động lưu MP4 gốc khi thu (0% nén lại, tự chốt khi Máy 1 ngắt)",
                        )
                        .color(FG)
                        .strong()
                        .size(11.5),
                    )
                    .changed()
                {
                    save_settings(&self.settings);
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if rec_active {
                        if stop_button(ui, "Dừng Lưu", !self.recorder_stopping).clicked() {
                            self.stop_recorder();
                        }
                    } else if self.recorder_stopping {
                        let _ = compact_button(ui, "Đang đẩy NAS...", false, false);
                    } else if self.receiver_session.is_some()
                        && compact_button(ui, "Ghi Ngay", true, true).clicked()
                    {
                        self.start_recorder();
                    }

                    if let Some(ref vault) = self.vault {
                        let vst = vault.status();
                        let pending = vst.items.iter().filter(|i| {
                            matches!(
                                i.state,
                                vault_transfer::TransferState::LocalOnly
                                    | vault_transfer::TransferState::Failed(_)
                            )
                        }).count();
                        if vst.active {
                            let pct = if vst.total_bytes > 0 {
                                (vst.sent_bytes.saturating_mul(100) / vst.total_bytes) as u32
                            } else {
                                0
                            };
                            let _ = compact_button(ui, &format!("Đang chuyển NAS {pct}%"), false, false);
                        } else if pending > 0
                            && compact_button(ui, &format!("Chuyển {pending} vào NAS"), true, true)
                                .on_hover_text("Chuyển toàn bộ bản ghi đã xong trong Kho tạm sang NAS rồi xác minh SHA-256")
                                .clicked()
                        {
                            let n = vault.enqueue_all_pending();
                            self.push_log(format!("Đã xếp hàng chuyển {n} tệp vào NAS."));
                        }
                    }

                    if let Some(ref rec) = self.recorder_session {
                        if rec_status.pending_spool_files > 0
                            && compact_button(ui, "Đồng bộ NAS", false, true)
                                .on_hover_text("Đẩy ngay các đoạn đã hoàn thành trong Spool sang NAS")
                                .clicked()
                        {
                            rec.trigger_spool_sync();
                        }
                    }

                    if let Some(folder) = self.resolve_explorer_folder() {
                        if compact_button(ui, "Mở Thư Mục", false, true).clicked() {
                            self.open_folder_in_explorer(&folder);
                        }
                    }

                    if self.resolve_nas_endpoint_ip().is_some() {
                        if compact_button(ui, "Xem Replay", false, true)
                            .on_hover_text("Mở giao diện xem lại & tải video FHD trực tiếp trên NAS (:48199)")
                            .clicked()
                        {
                            self.open_nas_replay_browser();
                        }
                    }
                });
            });

            ui.add_space(6.0);
            ui.add_enabled_ui(!rec_active && !self.recorder_stopping, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Đích lưu:").color(FG_DIM).size(11.5));
                    if ui
                        .selectable_label(
                            !self.settings.record_use_lan_nas,
                            "Thư mục Máy 2 / SMB (\\\\IP\\Share)",
                        )
                        .clicked()
                    {
                        self.settings.record_use_lan_nas = false;
                        save_settings(&self.settings);
                    }
                    if ui
                        .selectable_label(
                            self.settings.record_use_lan_nas,
                            "Máy 3: LANStream NAS (48197)",
                        )
                        .clicked()
                    {
                        self.settings.record_use_lan_nas = true;
                        self.ensure_scanner_started();
                        save_settings(&self.settings);
                    }
                });

                ui.add_space(5.0);
                if !self.settings.record_use_lan_nas {
                    ui.horizontal(|ui| {
                        let path_resp = ui.add(
                            TextEdit::singleline(&mut self.settings.record_path)
                                .hint_text(r"D:\BanGhi hoặc \\192.168.1.99\LANStream")
                                .desired_width((ui.available_width() - 250.0).max(200.0)),
                        );
                        if path_resp.changed() {
                            save_settings(&self.settings);
                        }
                        if compact_button(ui, "Chọn...", false, true).clicked() {
                            let initial = PathBuf::from(&self.settings.record_path);
                            if let Some(chosen) =
                                pick_folder_dialog("Chọn thư mục hoặc NAS SMB lưu video FHD", Some(&initial))
                            {
                                self.settings.record_path = chosen.to_string_lossy().into_owned();
                                save_settings(&self.settings);
                            }
                        }
                        if let Some((free_b, total_b)) =
                            query_disk_space(Path::new(&self.settings.record_path))
                        {
                            let free_gb = free_b as f64 / (1024.0 * 1024.0 * 1024.0);
                            let total_gb = total_b as f64 / (1024.0 * 1024.0 * 1024.0);
                            ui.label(
                                RichText::new(format!("Trống: {free_gb:.1} / {total_gb:.1} GB"))
                                    .color(FG_DIM)
                                    .monospace()
                                    .size(11.0),
                            );
                        }
                    });

                    if self.settings.record_path.trim().starts_with(r"\\") {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Tài khoản SMB:").color(FG_DIM).size(11.0));
                            if ui
                                .add(
                                    TextEdit::singleline(&mut self.settings.record_smb_user)
                                        .hint_text("Tùy chọn")
                                        .desired_width(120.0),
                                )
                                .changed()
                            {
                                save_settings(&self.settings);
                            }
                            ui.label(RichText::new("Mật khẩu:").color(FG_DIM).size(11.0));
                            if ui
                                .add(
                                    TextEdit::singleline(&mut self.settings.record_smb_pass)
                                        .password(true)
                                        .hint_text("Tùy chọn")
                                        .desired_width(120.0),
                                )
                                .changed()
                            {
                                save_settings(&self.settings);
                            }
                            ui.label(
                                RichText::new("Bỏ trống nếu NAS mở quyền Everyone")
                                    .color(FG_MUTE)
                                    .size(10.5),
                            );
                        });
                    }
                } else {
                    ui.horizontal(|ui| {
                        let matched_nas = self.discovered_nas.iter().find(|n| {
                            self.settings
                                .record_nas_ip
                                .trim()
                                .split(':')
                                .next()
                                .map(|h| !h.is_empty() && h.eq_ignore_ascii_case(&n.ip))
                                .unwrap_or(false)
                        });
                        let combo_lbl = if let Some(n) = matched_nas.or_else(|| self.discovered_nas.first()) {
                            format!("{} ({}) | {} GB trống", n.host_name, n.ip, n.free_gb)
                        } else {
                            "Chưa tự thấy Kho NAS trong LAN".to_owned()
                        };
                        ComboBox::from_id_salt("rec_nas_list")
                            .width(260.0)
                            .selected_text(truncate_text(&combo_lbl, 34))
                            .show_ui(ui, |ui| {
                                for n in &self.discovered_nas {
                                    let val = if n.nas_port != discovery::LAN_NAS_PORT {
                                        format!("{}:{}", n.ip, n.nas_port)
                                    } else {
                                        n.ip.clone()
                                    };
                                    let txt = format!(
                                        "{} ({}) | {} GB trống",
                                        n.host_name, n.ip, n.free_gb
                                    );
                                    if ui
                                        .selectable_value(
                                            &mut self.settings.record_nas_ip,
                                            val,
                                            txt,
                                        )
                                        .changed()
                                    {
                                        if let Ok(guard) = self.nas_scanner.lock() {
                                            if let Some(ref sc) = *guard {
                                                sc.add_seed_ip(&self.settings.record_nas_ip);
                                            }
                                        }
                                        save_settings(&self.settings);
                                    }
                                }
                            });

                        ui.label(RichText::new("IP Kho NAS:").color(FG_DIM).size(11.0));
                        let nas_ip_resp = ui.add(
                            TextEdit::singleline(&mut self.settings.record_nas_ip)
                                .hint_text("192.168.1.x")
                                .desired_width(136.0),
                        );
                        if nas_ip_resp.changed() {
                            if let Ok(guard) = self.nas_scanner.lock() {
                                if let Some(ref sc) = *guard {
                                    sc.add_seed_ip(&self.settings.record_nas_ip);
                                }
                            }
                            save_settings(&self.settings);
                        }
                        if nas_ip_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            self.probe_manual_nas_ip_async();
                        }
                        if compact_button(ui, "Dò NAS", false, true).clicked() {
                            self.probe_manual_nas_ip_async();
                        }
                    });
                }

                let is_net_dest = self.settings.record_use_lan_nas
                    || self.settings.record_path.trim().starts_with(r"\\");
                if is_net_dest {
                    ui.add_space(5.0);
                    if ui
                        .checkbox(
                            &mut self.settings.wifi_zero_lag_spool,
                            RichText::new(
                                "Chống trễ Wi-Fi: Đệm SSD Máy 2 (0% tải mạng khi Live, tự đẩy sang NAS khi ngắt)",
                            )
                            .color(FG_DIM)
                            .size(11.0),
                        )
                        .changed()
                    {
                        save_settings(&self.settings);
                    }
                }
            });

            ui.add_space(5.0);
            well_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_max_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (rec_led, status_str) = if self.recorder_stopping {
                        (
                            AMBER,
                            "ĐANG CHỐT MP4 & ĐỒNG BỘ TỪ ĐỆM SSD SANG KHO NAS...".to_owned(),
                        )
                    } else if !rec_active {
                        if let Some(ref summary) = self.last_record_summary {
                            (OK, summary.clone())
                        } else {
                            (
                                FG_MUTE,
                                "Sẵn sàng tự động ghi MP4 chuẩn gốc (0% nén lại) khi thu từ Máy 1."
                                    .to_owned(),
                            )
                        }
                    } else if rec_status.recording && rec_status.using_wifi_zero_lag_spool {
                        (
                            OK,
                            format!(
                                "ĐANG GHI ĐỆM SSD (TỰ ĐẨY SANG NAS KHI DỪNG) | {}x{} {} | {} | {} | {}",
                                rec_status.width,
                                rec_status.height,
                                rec_status.codec_label,
                                rec_status.active_file,
                                format_bytes_human(rec_status.bytes_written),
                                format_duration_hms(rec_status.elapsed_secs),
                            ),
                        )
                    } else if rec_status.using_spool_failover {
                        (
                            AMBER,
                            format!(
                                "SPOOL DỰ PHÒNG | {} | {} | {}",
                                rec_status.active_file,
                                format_bytes_human(rec_status.bytes_written),
                                format_duration_hms(rec_status.elapsed_secs),
                            ),
                        )
                    } else if rec_status.recording {
                        (
                            OK,
                            format!(
                                "ĐANG GHI {}x{} {} | {} | {} | {} | {} đoạn",
                                rec_status.width,
                                rec_status.height,
                                rec_status.codec_label,
                                rec_status.active_file,
                                format_bytes_human(rec_status.bytes_written),
                                format_duration_hms(rec_status.elapsed_secs),
                                rec_status.segments_saved + 1,
                            ),
                        )
                    } else {
                        (
                            AMBER,
                            format!(
                                "Đang chờ luồng FHD từ Máy 1 để tự động ghi: {}",
                                rec_status.target_display
                            ),
                        )
                    };
                    draw_led(ui, rec_led);
                    ui.label(
                        RichText::new(truncate_text(&status_str, 108))
                            .color(if rec_active || self.recorder_stopping || self.last_record_summary.is_some() { FG } else { FG_DIM })
                            .monospace()
                            .size(11.0),
                    );
                });
                if rec_active && rec_status.finalizing {
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("Đang chốt tệp MP4 (flush + fsync + cập nhật thời lượng)...")
                            .color(AMBER)
                            .size(11.0),
                    );
                }
                if let Some(ref err) = rec_status.last_error {
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!("Cảnh báo ghi hình: {err}"))
                            .color(RED_TEXT)
                            .size(11.0),
                    );
                }
                if let Some((free_b, total_b)) = query_disk_space(&vault_local) {
                    let free_gb = free_b as f64 / (1024.0 * 1024.0 * 1024.0);
                    let low = total_b > 0 && free_gb < 15.0;
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!(
                            "Ổ đệm local {}: còn trống {:.1} GB",
                            if low { "(SẮP ĐẦY!)" } else { "" },
                            free_gb
                        ))
                        .color(if low { AMBER } else { FG_MUTE })
                        .size(10.5),
                    );
                }
            });
        });

        let _ = dir_changed;
        ui.add_space(8.0);
        self.draw_vault_panel(ui);
    }

    fn draw_nas_tab(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered_hosts();
        let vault_active = self.nas_server.is_some();
        let stats = self.nas_server.as_ref().map(|s| s.stats());
        let primary_ip = self
            .caps
            .nics
            .first()
            .map(|n| n.address.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_owned());

        ui.columns(2, |cols| {
            let vault_dir_path = stats
                .as_ref()
                .map(|s| s.vault_dir.clone())
                .unwrap_or_else(|| {
                    PathBuf::from(if self.settings.nas_vault_dir.trim().is_empty() {
                        default_nas_vault_dir()
                    } else {
                        self.settings.nas_vault_dir.clone()
                    })
                });
            let (free_b, total_b) = stats
                .as_ref()
                .map(|s| (s.free_bytes, s.total_bytes))
                .or_else(|| query_disk_space(&vault_dir_path))
                .unwrap_or((0, 0));

            let port_num = stats
                .as_ref()
                .map(|s| s.tcp_port)
                .unwrap_or(discovery::LAN_NAS_PORT);
            let space_str = if total_b > 0 {
                format!(
                    "{:.1} GB / {:.1} GB",
                    free_b as f64 / (1024.0 * 1024.0 * 1024.0),
                    total_b as f64 / (1024.0 * 1024.0 * 1024.0),
                )
            } else {
                "--".to_owned()
            };
            let prune_str = if self.settings.nas_min_free_gb == 0 {
                "Tắt (Lưu không giới hạn)".to_owned()
            } else {
                format!("Giữ trống tối thiểu {} GB", self.settings.nas_min_free_gb)
            };
            let stream_str = if let Some(ref st) = stats {
                format!(
                    "{} luồng | {} tệp ({})",
                    st.active_streams,
                    st.files_saved,
                    format_bytes_human(st.bytes_received)
                )
            } else {
                "Chưa bật".to_owned()
            };
            let (st_text, st_led) = if vault_active {
                (format!("KHO NAS ĐANG BẬT :{port_num}"), OK)
            } else {
                ("ĐANG TẮT".to_owned(), FG_MUTE)
            };

            let rows = vec![
                ("Tên Kho NAS", local_computer_name(), None),
                ("Địa chỉ nhận LAN", format!("{primary_ip}:{port_num}"), None),
                (
                    "Thư mục Kho lưu",
                    truncate_text(&vault_dir_path.to_string_lossy(), 36),
                    None,
                ),
                ("Dung lượng ổ đĩa", space_str, None),
                ("Tự dọn bản cũ", prune_str, None),
                ("Luồng & Đã nhận", stream_str, None),
                ("Trạng thái", st_text, Some(st_led)),
            ];
            draw_kv_table(&mut cols[0], "Thông số Kho NAS", "Giá trị", &rows, Some(34));

            pane_frame().show(&mut cols[1], |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("Điều khiển Kho Lưu Trữ NAS (Máy 3)")
                        .color(FG)
                        .strong()
                        .size(12.5),
                );
                ui.add_space(6.0);

                ui.add_enabled_ui(!vault_active, |ui| {
                    ui.label(RichText::new("Thư mục lưu file MP4").color(FG_DIM).size(11.5));
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            TextEdit::singleline(&mut self.settings.nas_vault_dir)
                                .hint_text(r"D:\LANStream-NAS")
                                .desired_width((ui.available_width() - 78.0).max(150.0)),
                        );
                        if resp.changed() {
                            save_settings(&self.settings);
                        }
                        if compact_button(ui, "Chọn...", false, true).clicked() {
                            let initial = PathBuf::from(&self.settings.nas_vault_dir);
                            if let Some(chosen) =
                                pick_folder_dialog("Chọn thư mục chứa video của Kho NAS", Some(&initial))
                            {
                                self.settings.nas_vault_dir = chosen.to_string_lossy().into_owned();
                                save_settings(&self.settings);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Tự động xoay vòng khi ổ đầy")
                            .color(FG_DIM)
                            .size(11.5),
                    );
                    ui.add_space(3.0);
                    let prune_lbl = match self.settings.nas_min_free_gb {
                        0 => "Tắt tự dọn (Lưu tuyệt đối)",
                        3 => "Giữ trống tối thiểu 3 GB",
                        10 => "Giữ trống tối thiểu 10 GB",
                        25 => "Giữ trống tối thiểu 25 GB",
                        _ => "Giữ trống tối thiểu 3 GB",
                    };
                    ComboBox::from_id_salt("nas_prune_gb")
                        .width(ui.available_width())
                        .selected_text(prune_lbl)
                        .show_ui(ui, |ui| {
                            for (val, lbl) in [
                                (3u64, "Giữ trống tối thiểu 3 GB"),
                                (10, "Giữ trống tối thiểu 10 GB"),
                                (25, "Giữ trống tối thiểu 25 GB"),
                                (0, "Tắt tự dọn (Lưu tuyệt đối)"),
                            ] {
                                if ui
                                    .selectable_value(&mut self.settings.nas_min_free_gb, val, lbl)
                                    .changed()
                                {
                                    save_settings(&self.settings);
                                }
                            }
                        });
                });

                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut self.settings.nas_auto_start,
                        RichText::new("Tự động bật Kho NAS khi mở ứng dụng")
                            .color(FG_DIM)
                            .size(11.5),
                    )
                    .changed()
                {
                    save_settings(&self.settings);
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if vault_active {
                        if stop_button(ui, "Dừng Kho NAS", true).clicked() {
                            self.stop_nas_server();
                        }
                    } else if primary_button(ui, "Bật Kho Lưu Trữ NAS", true).clicked() {
                        self.start_nas_server();
                    }
                    if secondary_button(ui, "Mở Thư Mục", true).clicked() {
                        let d = vault_dir_path.to_string_lossy().into_owned();
                        self.open_folder_in_explorer(&d);
                    }
                    if !self.caps.firewall_ready
                        && secondary_button(ui, "Mở Tường Lửa LAN", true).clicked()
                    {
                        self.spawn_install_firewall(false);
                    }
                });

                if let Some(ref st) = stats {
                    if !st.recent_files.is_empty() {
                        ui.add_space(8.0);
                        well_frame().show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.label(
                                RichText::new("Tệp vừa lưu gần đây:")
                                    .color(FG_DIM)
                                    .strong()
                                    .size(11.0),
                            );
                            for rf in st.recent_files.iter().take(4) {
                                ui.label(
                                    RichText::new(truncate_text(rf, 48))
                                        .color(FG)
                                        .monospace()
                                        .size(10.5),
                                );
                            }
                        });
                    }
                }
            });
        });
        ui.add_space(8.0);
        self.draw_vault_panel(ui);
    }
}

impl eframe::App for LanStreamApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
        self.tick_recorder_watchdog();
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
                    TabMode::NasVault => self.draw_nas_tab(ui),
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

        let active_streaming = (self.sender_session.is_some()
            || self.receiver_session.is_some()
            || self.recorder_session.is_some())
            && !self.sender_busy
            && !self.receiver_busy
            && !self.recorder_stopping
            && matches!(
                self.update_state,
                UpdateUiState::Idle | UpdateUiState::UpToDate | UpdateUiState::Available(_)
            );
        if active_streaming {
            ctx.request_repaint_after(Duration::from_millis(1000));
        } else if self.settings.mode == TabMode::Receiver
            || self.settings.mode == TabMode::NasVault
            || self.sender_busy
            || self.receiver_busy
            || self.recorder_stopping
            || self.vault.as_ref().is_some_and(|v| v.is_busy())
            || self.nas_server.is_some()
            || !matches!(
                self.update_state,
                UpdateUiState::Idle | UpdateUiState::UpToDate | UpdateUiState::Available(_)
            )
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(ref vault) = self.vault {
            vault.stop();
        }
        self.stop_recorder_blocking();
        if let Some(sess) = self.receiver_session.take() {
            sess.stop();
        }
        if let Some(sess) = self.sender_session.take() {
            sess.stop();
        }
        self.stop_nas_server();
        if let Ok(mut guard) = self.scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }
        if let Ok(mut guard) = self.nas_scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }
        if !self.smoke_mode && self.screenshot.is_none() {
            save_settings(&self.settings);
        }
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if (bytes as f64) >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

fn format_duration_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Elevation helper used by the UI: re-runs this executable as Administrator with a
/// one-shot `--set-mic-name=` / `--restore-mic-name` action so the microphone label can be
/// committed to the HKLM MMDevices property store (the same path Windows Settings uses).
fn run_elevated_mic_action(cli: &CliArgs) -> i32 {
    let Some(render) = cli.mic_render_endpoint.as_deref() else {
        return 2;
    };
    let result = if let Some(name) = cli.set_mic_name.as_deref() {
        win_native::rename_paired_mic_for_render(render, name)
    } else {
        win_native::restore_paired_mic_for_render(render)
    };
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(_) => 3,
    }
}

#[cfg(target_os = "windows")]
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(
        hwnd: *mut std::ffi::c_void,
        text: *const u16,
        caption: *const u16,
        utype: u32,
    ) -> i32;
}

fn to_wide_for_message(s: &str) -> Vec<u16> {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    w.push(0);
    w
}

fn main() {
    if let Err(err) = profile::configure_from_args(std::env::args().skip(1)) {
        lanstream_shm::append_diag_event(
            "lanstream_app",
            "ERROR",
            "ProfileLaunchRejected",
            &err,
            "{}",
        );
        let msg = to_wide_for_message(&err);
        let caption = to_wide_for_message("LANStream - Profile");
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                msg.as_ptr(),
                caption.as_ptr(),
                0x10,
            );
        }
        std::process::exit(2);
    }
    let slot = profile::active_slot();
    let title = profile::window_title(slot);
    let cli = parse_cli();
    if cli.set_mic_name.is_some() || cli.restore_mic_name {
        let code = run_elevated_mic_action(&cli);
        std::process::exit(code);
    }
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
        match SingleInstanceGuard::try_acquire(slot, &title) {
            Some(g) => Some(g),
            None => return,
        }
    };

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_inner_size([920.0, 690.0])
            .with_min_inner_size([840.0, 620.0])
            .with_title(&title),
        ..Default::default()
    };

    let _ = eframe::run_native(
        &title,
        options,
        Box::new(move |cc| Ok(Box::new(LanStreamApp::new(cc, cli)))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_settings_enforce_strict_60fps_and_migrate_legacy_defaults_to_60mbps_900p() {
        // `normalize_loaded_settings` falls back to `default_audio_device()`, which reads
        // the process-wide active profile slot. Hold the same lock as profile.rs tests
        // that temporarily switch the slot so this test always asserts the legacy (P1)
        // default `<mic_auto>`.
        let _slot_guard = crate::profile::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let legacy_json = r#"{"mode":"receiver","resolution":"1280x720","fps":30,"bitrate_mbps":500,"migrated_900p60_default":true}"#;
        let mut legacy_cfg: AppSettings = serde_json::from_str(legacy_json).expect("legacy json parses");
        assert!(!legacy_cfg.migrated_60mbps_default);
        assert!(normalize_loaded_settings(&mut legacy_cfg));
        assert_eq!(legacy_cfg.resolution, "1600x900");
        assert_eq!(legacy_cfg.fps, 60);
        assert_eq!(legacy_cfg.bitrate_mbps, 60);
        assert!(legacy_cfg.migrated_60mbps_default);

        let v161_default = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":70,"migrated_900p60_default":true,"migrated_70mbps_default":true}"#;
        let mut cfg_v161: AppSettings = serde_json::from_str(v161_default).unwrap();
        assert!(!cfg_v161.migrated_60mbps_default);
        assert!(normalize_loaded_settings(&mut cfg_v161));
        assert_eq!(cfg_v161.bitrate_mbps, 60);
        assert!(cfg_v161.migrated_60mbps_default);

        let unmigrated_1080 = r#"{"mode":"receiver","resolution":"1920x1080","fps":120,"bitrate_mbps":150}"#;
        let mut cfg_1080: AppSettings = serde_json::from_str(unmigrated_1080).unwrap();
        assert!(normalize_loaded_settings(&mut cfg_1080));
        assert_eq!(cfg_1080.resolution, "1600x900");
        assert_eq!(cfg_1080.fps, 60);
        assert_eq!(cfg_1080.bitrate_mbps, 60);

        let opted_custom = r#"{"mode":"receiver","resolution":"1920x1080","fps":30,"bitrate_mbps":45,"audio_device":"vcam","mic_gain_pct":180,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_keep: AppSettings = serde_json::from_str(opted_custom).unwrap();
        assert!(normalize_loaded_settings(&mut cfg_keep));
        assert_eq!(cfg_keep.resolution, "1920x1080");
        assert_eq!(cfg_keep.fps, 60);
        assert_eq!(cfg_keep.bitrate_mbps, 45);
        assert_eq!(cfg_keep.audio_device, "vcam");
        assert_eq!(cfg_keep.mic_gain_pct, 180);

        let unmigrated_mic = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true}"#;
        let mut cfg_mic: AppSettings = serde_json::from_str(unmigrated_mic).unwrap();
        assert!(!cfg_mic.migrated_mic_mode);
        assert!(normalize_loaded_settings(&mut cfg_mic));
        assert_eq!(cfg_mic.audio_device, "mic_auto");
        assert_eq!(cfg_mic.mic_gain_pct, 100);
        assert!(cfg_mic.migrated_mic_mode);

        let already_ok = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"audio_device":"mic_auto","mic_gain_pct":100,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_clean: AppSettings = serde_json::from_str(already_ok).unwrap();
        assert!(!normalize_loaded_settings(&mut cfg_clean));

        let igpu_hw = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"gpu_hardware_decode":true,"audio_device":"mic_auto","mic_gain_pct":100,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_igpu: AppSettings = serde_json::from_str(igpu_hw).unwrap();
        assert!(!cfg_igpu.migrated_sw_decode_igpu);
        assert!(normalize_loaded_settings_for_gpu(&mut cfg_igpu, true));
        assert!(!cfg_igpu.gpu_hardware_decode);
        assert!(cfg_igpu.migrated_sw_decode_igpu);
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_igpu, true));

        let mut cfg_dgpu: AppSettings = serde_json::from_str(igpu_hw).unwrap();
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_dgpu, false));
        assert!(cfg_dgpu.gpu_hardware_decode);
    }
}
