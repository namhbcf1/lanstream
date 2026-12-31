#![cfg_attr(not(all(feature = "sender", feature = "receiver")), allow(dead_code, unused_imports))]

#[cfg(feature = "receiver")]
mod farm_background;
#[cfg(feature = "receiver")]
mod aac_mft;
#[cfg(feature = "sender")]
mod audio_capture;
mod audio_link;
mod direct;
#[cfg(feature = "receiver")]
mod direct_decoder;
mod discovery;
#[cfg(feature = "sender")]
mod direct_encoder;
mod engine;
#[cfg(feature = "receiver")]
mod fmp4;
mod profile;
mod quality;
#[cfg(feature = "receiver")]
mod recorder;
#[cfg(feature = "sender")]
mod remote_input;
#[cfg(feature = "sender")]
mod sender_audio;
#[cfg(feature = "sender")]
mod tray;
mod telemetry;
mod transport;
mod ui_gpui;
mod updater;
mod voice_dsp;
mod webcam;
#[cfg(feature = "sender")]
mod webcam_audio;
mod win_native;

use discovery::{
    now_epoch_ms, probe_manual_ip, DiscoveredHost, ReceiverScanner, SenderHub, SenderMetadata,
    LAN_DISCOVERY_PORT, LAN_PAIR_PORT,
};
use engine::{
    get_app_data_dir, resolve_vendor_paths, ReceiverLaunchOpts, ReceiverSession, SenderSession,
    VendorPaths,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use win_native::{
    check_firewall_ready, check_vcam_registered, detect_gpus_and_displays,
    ensure_tailscale_lan_access, focus_lanstream_window, get_windows_build_number,
    install_firewall_rules, is_process_elevated, list_lan_interfaces, pick_folder_dialog,
    query_disk_space, register_vcam_dll, GpuDisplayReport, LanInterface, SingleInstanceGuard,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TabMode {
    Sender,
    Receiver,
}

impl<'de> serde::Deserialize<'de> for TabMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
        Ok(match raw.trim().to_ascii_lowercase().as_str() {
            "sender" => TabMode::Sender,
            // "receiver" and the removed "nasvault" value both open the receiver screen.
            _ => TabMode::Receiver,
        })
    }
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
    // Default to HEVC (H.265): sharper at the same bitrate. Intel-iGPU-only machines
    // still fall back to CPU decode (see normalize_loaded_settings_for_gpu).
    "HEVC".to_owned()
}

fn default_mic_display_name() -> String {
    "Micro May 1 (LANStream)".to_owned()
}

fn default_audio_device() -> String {
    profile::default_audio_device(profile::active_slot()).to_owned()
}

fn default_audio_send_mode() -> String {
    "system".to_owned()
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

fn default_record_split_bytes() -> u64 {
    4 * 1024 * 1024 * 1024
}

fn resolution_dims(resolution: &str) -> (u32, u32) {
    let normalized = resolution.trim().to_ascii_lowercase();
    if let Some((ws, hs)) = normalized.split_once('x').or_else(|| normalized.split_once('×')) {
        if let (Ok(w), Ok(h)) = (ws.trim().parse::<u32>(), hs.trim().parse::<u32>()) {
            if w >= 320 && h >= 240 {
                let cw = (w.clamp(640, 3840)) & !1;
                let ch = (h.clamp(360, 2160)) & !1;
                return (cw, ch);
            }
        }
    }
    (1600, 900)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppSettings {
    mode: TabMode,
    #[serde(default)]
    host_id: String,
    #[serde(default)]
    output_name: String,
    /// DXGI adapter description chosen for capture+encode; empty = automatic
    /// (the adapter that owns the display being captured).
    #[serde(default)]
    encoder_gpu: String,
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
    /// One-shot migration: existing P1/P2/P3 configs move to HEVC + GPU hardware decode.
    #[serde(default)]
    migrated_hevc_gpu_default: bool,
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
    webcam_overlay: bool,
    /// Friendly name of the receiver-side webcam; empty = first available camera.
    #[serde(default)]
    webcam_device: String,
    /// Sender audio source: "system" (all desktop audio) or "app" (one application).
    #[serde(default = "default_audio_send_mode")]
    audio_send_mode: String,
    #[serde(default)]
    audio_app_exe: String,
    #[serde(default)]
    audio_app_label: String,
    /// Mix the selected webcam's microphone (auto noise-suppressed, voice-only) into the stream.
    #[serde(default = "default_true")]
    webcam_mic_enabled: bool,
    #[serde(default = "default_true")]
    virtual_capture_card: bool,
    #[serde(default)]
    transport_mode: transport::TransportMode,
    #[serde(default = "default_true")]
    auto_record_fhd: bool,
    #[serde(default = "default_record_path")]
    record_path: String,
    #[serde(default)]
    record_smb_user: String,
    #[serde(default)]
    record_smb_pass: String,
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
}

impl SystemSnapshot {
    fn collect() -> Self {
        Self {
            win_build: get_windows_build_number(),
            elevated: is_process_elevated(),
            firewall_ready: check_firewall_ready(),
            vcam_ready: check_vcam_registered(),
            hw: detect_gpus_and_displays(),
            nics: list_lan_interfaces(),
        }
    }
}

/// Sender: re-check GitHub Releases every 6 hours while the app runs (2.5.0 never re-checked).
const UPDATE_RECHECK_MS: u64 = 6 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateUiState {
    Idle,
    Checking { manual: bool },
    UpToDate,
    Available(updater::ReleaseInfo),
    Downloading { version: String, percent: u8 },
    Applying,
}

#[allow(dead_code)]
enum UiEvent {
    Log(String),
    Error(String),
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
    #[cfg(feature = "sender")]
    RemoteConfig(serde_json::Value),
    ManualHostFound(DiscoveredHost),
    #[cfg(feature = "receiver")]
    ManualDirectHostReady(DiscoveredHost),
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
    HostIssueUpdated(Option<String>),
    RecorderStopped(Option<String>),
    ReportFinished(Result<usize, String>),
}

pub(crate) struct CliArgs {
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

// Count newly published frames instead of displaying the configured frame clock.
#[derive(Default)]
struct ReceivedFrameRate {
    baseline: Option<(u64, u64)>,
    measured: Option<f64>,
}

impl ReceivedFrameRate {
    fn sample(&mut self, active: bool, seq: u64, now_ms: u64) {
        if !active {
            *self = Self::default();
            return;
        }
        let (start, first) = *self.baseline.get_or_insert((now_ms, seq));
        let elapsed = now_ms.saturating_sub(start);
        if seq < first || elapsed > 5000 {
            self.baseline = Some((now_ms, seq));
            self.measured = None;
        } else if elapsed >= 2000 {
            self.measured = Some((seq - first) as f64 * 1000.0 / elapsed as f64);
            self.baseline = Some((now_ms, seq));
        }
    }
}

#[test]
fn received_rate_counts_frames_and_resets_on_reconnect() {
    let mut rate = ReceivedFrameRate::default();
    rate.sample(true, 42, 100);
    assert_eq!(rate.measured, None);
    rate.sample(true, 162, 2100);
    assert_eq!(rate.measured, Some(60.0));
    rate.sample(true, 262, 4600);
    assert_eq!(rate.measured, Some(40.0));
    rate.sample(true, 1, 4800);
    assert_eq!(rate.measured, None);
    rate.sample(true, 1, 6800);
    assert_eq!(rate.measured, Some(0.0));
    rate.sample(false, 1, 6900);
    assert_eq!(rate.measured, None);
}

// This installation uses Wi-Fi 6. Apply the same quality target on wired and
// wireless paths, with a conservative fallback for unclassified legacy peers.
fn link_mbps(local: Option<win_native::NicKind>, remote_wifi: Option<bool>) -> u32 {
    use win_native::NicKind::*;
    match (local, remote_wifi) {
        (Some(Wifi), _) | (_, Some(true)) | (Some(Ethernet | DirectCable), Some(false)) => 60,
        _ => 36,
    }
}

#[test]
fn link_selection_accounts_for_both_computers() {
    use win_native::NicKind::*;
    for local in [Some(Wifi), Some(Ethernet), Some(DirectCable), None] {
        assert_eq!(link_mbps(local, Some(true)), 60);
    }
    assert_eq!(link_mbps(Some(Wifi), Some(false)), 60);
    assert_eq!(link_mbps(Some(Wifi), None), 60);
    assert_eq!(link_mbps(Some(Ethernet), Some(false)), 60);
    assert_eq!(link_mbps(Some(DirectCable), None), 36);
    assert_eq!(link_mbps(None, None), 36);
}

fn is_intel_igpu_only(hw: &GpuDisplayReport) -> bool {
    hw.has_intel && !hw.has_nvidia && !hw.has_amd
}

fn normalize_loaded_settings_for_gpu(cfg: &mut AppSettings, intel_igpu_only: bool) -> bool {
    let hevc_gpu_migration = !cfg.migrated_hevc_gpu_default;
    let mut changed = normalize_loaded_settings(cfg);
    if hevc_gpu_migration {
        // Existing configs move to the new default preset: HEVC + GPU hardware decode.
        // Intel-iGPU-only machines keep the safe CPU decode fallback instead.
        cfg.gpu_hardware_decode = !intel_igpu_only;
        cfg.migrated_sw_decode_igpu = true;
        changed = true;
    } else if intel_igpu_only && !cfg.migrated_sw_decode_igpu {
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
    // Audio always travels through the LANStream virtual capture card's shared PCM ring
    // (LANStream Capture Card / TP Audio Router). The legacy Voicemeeter/VB-Cable mic-bridge
    // modes are gone: any older saved value is migrated to `vcam` so it can never be routed
    // to an external virtual cable again.
    if cfg.audio_device != "vcam" {
        cfg.audio_device = "vcam".to_owned();
        changed = true;
    }
    if !cfg.migrated_mic_mode {
        cfg.mic_gain_pct = 100;
        cfg.mic_muted = false;
        cfg.migrated_mic_mode = true;
        changed = true;
    }
    cfg.mic_gain_pct = 100;
    cfg.mic_muted = false;
    if cfg.mic_display_name.trim().is_empty() {
        cfg.mic_display_name = default_mic_display_name();
        changed = true;
    }
    if cfg.resolution != "1600x900" && cfg.resolution != "1920x1080" {
        cfg.resolution = default_resolution();
        changed = true;
    }
    if cfg.fps != 60 && cfg.fps != 30 {
        cfg.fps = 60;
        changed = true;
    }
    cfg.bitrate_mbps = cfg.bitrate_mbps.clamp(10, 500);
    if cfg.audio_send_mode != "system" && cfg.audio_send_mode != "app" {
        cfg.audio_send_mode = default_audio_send_mode();
        changed = true;
    }
    if cfg.video_codec.trim().is_empty() {
        cfg.video_codec = default_video_codec();
    }
    if !cfg.migrated_hevc_gpu_default {
        // One-shot default change for existing installs: H.265 (HEVC).
        // GPU hardware decode is applied in normalize_loaded_settings_for_gpu (knows the GPU).
        cfg.video_codec = default_video_codec();
        cfg.migrated_hevc_gpu_default = true;
        changed = true;
    }
    changed
}

fn load_or_default_settings(caps: &SystemSnapshot, mode_override: Option<TabMode>) -> (AppSettings, bool) {
    let path = get_app_data_dir().join("settings.json");
    let intel_only = is_intel_igpu_only(&caps.hw);
    let default_host_id = format!("ls-{}-{:x}", std::process::id(), now_epoch_ms());

    let mut cfg = AppSettings {
        mode: if caps.hw.has_nvidia {
            TabMode::Sender
        } else {
            TabMode::Receiver
        },
        host_id: default_host_id.clone(),
        output_name: String::new(),
        encoder_gpu: String::new(),
        resolution: default_resolution(),
        fps: default_fps(),
        bitrate_mbps: default_bitrate_mbps(),
        video_codec: default_video_codec(),
        gpu_hardware_decode: !intel_only,
        migrated_hevc_gpu_default: true,
        migrated_sw_decode_igpu: true,
        audio_device: default_audio_device(),
        mic_gain_pct: default_mic_gain_pct(),
        mic_muted: false,
        mic_display_name: default_mic_display_name(),
        migrated_mic_mode: true,
        manual_ip: String::new(),
        last_sender_ip: String::new(),
        auto_start_sender: false,
        webcam_overlay: true,
        webcam_device: String::new(),
        audio_send_mode: default_audio_send_mode(),
        audio_app_exe: String::new(),
        audio_app_label: String::new(),
        webcam_mic_enabled: true,
        virtual_capture_card: true,
        transport_mode: transport::TransportMode::default(),
        auto_record_fhd: true,
        record_path: default_record_path(),
        record_smb_user: String::new(),
        record_smb_pass: String::new(),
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
            cfg.encoder_gpu = cfg.encoder_gpu.trim().to_owned();
            cfg.webcam_device = cfg.webcam_device.trim().to_owned();
            cfg.audio_app_exe = cfg.audio_app_exe.trim().to_owned();
            cfg.audio_app_label = cfg.audio_app_label.trim().to_owned();
            if !cfg.encoder_gpu.is_empty()
                && !caps.hw.gpus.iter().any(|g| g.name == cfg.encoder_gpu)
            {
                // The previously chosen GPU is gone (hardware change): fall back to Tự động.
                cfg.encoder_gpu.clear();
                migrated = true;
            }
        }
    }

    if let Some(m) = mode_override {
        cfg.mode = m;
    }
    // Sender (Máy 1) is mandatory webcam + webcam-audio: old/off values are forced on.
    if matches!(mode_override, Some(TabMode::Sender)) {
        if !cfg.webcam_overlay {
            cfg.webcam_overlay = true;
            migrated = true;
        }
        if !cfg.webcam_mic_enabled {
            cfg.webcam_mic_enabled = true;
            migrated = true;
        }
        if !cfg.auto_start_sender {
            cfg.auto_start_sender = true;
            migrated = true;
        }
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
        if parent.join("Uninstall.exe").exists()
            || parent.join("lanstream.ico").exists()
            || parent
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

pub(crate) struct LanStreamApp {
    vendor: VendorPaths,
    caps: SystemSnapshot,
    settings: AppSettings,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    sender_session: Option<SenderSession>,
    sender_busy: bool,
    sender_port: u16,
    #[cfg(feature = "sender")]
    sender_wanted: bool,
    #[cfg(feature = "sender")]
    last_sender_retry_ms: u64,
    #[cfg(feature = "sender")]
    last_webcam_retry_ms: u64,
    #[cfg(feature = "sender")]
    last_audio_retry_ms: u64,
    #[cfg(feature = "sender")]
    last_mic_retry_ms: u64,
    webcam_server: Option<webcam::WebcamStreamServer>,
    webcam_feed: Option<webcam::WebcamFeed>,
    /// Sender: certificate-free direct video server (LANStream-owned, no Sunshine/Moonlight).
    #[cfg(feature = "sender")]
    direct_server: Option<direct::DirectServer>,
    /// Sender: LAN discovery/HTTP hub advertising the direct port (no pairing callback needed).
    direct_hub: Option<SenderHub>,
    /// Receiver: certificate-free direct video client (TCP 48300 -> MF HW decode -> Video_v2 + Packet_v2).
    #[cfg(feature = "receiver")]
    direct_client: Option<direct::DirectClient>,
    /// Receiver: Native Media Foundation decoder feeding Video_v2 & Packet_v2 SHM.
    #[cfg(feature = "receiver")]
    direct_decoder: Option<Arc<direct_decoder::DirectDecoder>>,
    /// Sender: Native DXGI Desktop Duplication + Media Foundation hardware encoder.
    #[cfg(feature = "sender")]
    direct_encoder: Option<direct_encoder::DirectEncoder>,
    #[cfg(feature = "sender")]
    direct_force_keyframe: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "sender")]
    direct_display_rect: Arc<Mutex<Option<(i32, i32, i32, i32)>>>,
    remote_input_pad: bool,
    webcams: Vec<String>,
    last_webcam_scan_ms: u64,
    #[cfg(feature = "sender")]
    audio_session: Option<sender_audio::SenderAudioSession>,
    audio_client: Option<audio_link::AudioStreamClient>,
    #[cfg(feature = "sender")]
    audio_apps: Vec<audio_capture::AudioAppSession>,
    last_audio_scan_ms: u64,
    paired_count: u32,
    last_paired_client: String,
    scanner: Arc<Mutex<Option<ReceiverScanner>>>,
    discovered_hosts: Vec<DiscoveredHost>,
    selected_host_key: String,
    receiver_session: Option<ReceiverSession>,
    /// True while the certificate-free direct channel (TCP/UDP 48300) is carrying the stream.
    direct_active: bool,
    #[cfg(feature = "receiver")]
    direct_host_id: String,
    #[cfg(feature = "receiver")]
    direct_port: u16,
    receiver_busy: bool,
    receiver_connected: bool,
    receiver_status_detail: String,
    remote_host_ip: String,
    #[cfg(feature = "receiver")]
    recorder_session: Option<recorder::RecorderSession>,
    /// True while the user wants a receiver session running (set on start, cleared on explicit stop).
    user_wants_receiver: bool,
    resume_host: Option<String>,
    warned_recorder_error: bool,
    pending_recorder_restart: bool,
    #[cfg(feature = "receiver")]
    recorder_stopping: bool,
    #[cfg(feature = "receiver")]
    recorder_stop_handle: Option<thread::JoinHandle<()>>,
    last_record_summary: Option<String>,
    shm_reader: Option<lanstream_shm::ShmVideoReader>,
    health_tick: u64,
    received_rate: ReceivedFrameRate,
    vcam_telemetry: lanstream_shm::VideoTelemetry,
    logs: Vec<String>,
    banner_error: Option<String>,
    update_state: UpdateUiState,
    telemetry: Option<telemetry::TelemetryClient>,
    host_issue: Option<String>,
    /// True while a "Báo lỗi" report is being posted on a background thread.
    report_inflight: bool,
    /// Inline feedback for the "Báo lỗi" button shown in the notice bar.
    report_notice: Option<ReportNotice>,
    last_status_push_ms: u64,
    /// Sender: time of the last periodic GitHub update check.
    last_update_check_ms: u64,
    smoke_mode: bool,
    status_file: Option<PathBuf>,
    smoke_frames: u8,
    /// Set when background work asks the front-end to close the window (self-update).
    pub(crate) exit_requested: bool,
    shutdown_done: bool,
}

fn build_snapshot_from(
    caps: &SystemSnapshot,
    mode: TabMode,
    vcam_tel: &lanstream_shm::VideoTelemetry,
    host_issue: Option<String>,
    last_error: Option<String>,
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
        last_error,
    }
}

impl LanStreamApp {
    pub(crate) fn new(cli: CliArgs) -> Self {
        let vendor = resolve_vendor_paths();
        let caps = SystemSnapshot::collect();
        let (mut settings, mut settings_migrated) = load_or_default_settings(&caps, cli.mode_override);
        if settings.resolution != "1920x1080" || settings.fps != 60 {
            settings.resolution = "1920x1080".into();
            settings.fps = 60;
            settings_migrated = true;
        }
        if settings_migrated && !cli.smoke_test {
            save_settings(&settings);
        }
        // Materialize fresh P2/P3 profile folders immediately so each profile's
        // independent settings file exists even before its first UI change.
        if profile::is_scoped() && !cli.smoke_test {
            let settings_path = get_app_data_dir().join("settings.json");
            if !settings_path.is_file() {
                save_settings(&settings);
            }
        }
        let (tx, rx) = mpsc::channel();
        let scanner = Arc::new(Mutex::new(None));

        let mut app = Self {            vendor,
            caps,
            settings,
            tx,
            rx,
            sender_session: None,
            sender_busy: false,
            sender_port: 47989,
            #[cfg(feature = "sender")]
            sender_wanted: false,
            #[cfg(feature = "sender")]
            last_sender_retry_ms: 0,
            #[cfg(feature = "sender")]
            last_webcam_retry_ms: 0,
            #[cfg(feature = "sender")]
            last_audio_retry_ms: 0,
            #[cfg(feature = "sender")]
            last_mic_retry_ms: 0,
            webcam_server: None,
            webcam_feed: None,
            #[cfg(feature = "sender")]
            direct_server: None,
            direct_hub: None,
            #[cfg(feature = "receiver")]
            direct_client: None,
            #[cfg(feature = "receiver")]
            direct_decoder: None,
            #[cfg(feature = "sender")]
            direct_encoder: None,
            #[cfg(feature = "sender")]
            direct_force_keyframe: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            #[cfg(feature = "sender")]
            direct_display_rect: Arc::new(Mutex::new(None)),
            remote_input_pad: false,
            webcams: webcam::list_webcams(),
            last_webcam_scan_ms: now_epoch_ms(),
            #[cfg(feature = "sender")]
            audio_session: None,
            audio_client: None,
            #[cfg(feature = "sender")]
            audio_apps: Vec::new(),
            last_audio_scan_ms: 0,
            paired_count: 0,
            last_paired_client: String::new(),
            scanner,
            discovered_hosts: Vec::new(),
            selected_host_key: String::new(),
            receiver_session: None,
            direct_active: false,
            #[cfg(feature = "receiver")]
            direct_host_id: String::new(),
            #[cfg(feature = "receiver")]
            direct_port: 0,
            receiver_busy: false,
            receiver_connected: false,
            receiver_status_detail: "Sẵn sàng".to_owned(),
            remote_host_ip: String::new(),
            #[cfg(feature = "receiver")]
            recorder_session: None,
            user_wants_receiver: false,
            resume_host: if !cli.smoke_test && std::env::args().any(|a|a=="--resume-source") {
                std::fs::read_to_string(get_app_data_dir().join("last-connected-host.txt")).ok()
                    .filter(|s| !s.trim().is_empty())
            } else {None},
            warned_recorder_error: false,
            pending_recorder_restart: false,
            #[cfg(feature = "receiver")]
            recorder_stopping: false,
            #[cfg(feature = "receiver")]
            recorder_stop_handle: None,
            last_record_summary: None,
            shm_reader: lanstream_shm::ShmVideoReader::open_default().ok(),
            health_tick: 0,
            received_rate: ReceivedFrameRate::default(),
            vcam_telemetry: lanstream_shm::VideoTelemetry::default(),
            logs: Vec::new(),
            banner_error: None,
            update_state: UpdateUiState::Idle,
            telemetry: None,
            host_issue: None,
            report_inflight: false,
            report_notice: None,
            last_status_push_ms: 0,
            last_update_check_ms: now_epoch_ms(),
            smoke_mode: cli.smoke_test,
            status_file: cli.status_file,
            smoke_frames: 0,
            exit_requested: false,
            shutdown_done: false,
        };

        #[cfg(feature = "sender")]
        if !app.smoke_mode {
            crate::tray::start();
        }
        if !app.smoke_mode {
            let init_snap = build_snapshot_from(
                &app.caps,
                app.settings.mode,
                &app.vcam_telemetry,
                None,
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
            #[cfg(feature = "receiver")]
            if !app.caps.vcam_ready && app.caps.elevated {
                app.spawn_register_vcam(true);
            }
            if !profile::is_scoped() {
                let tx_ts = app.tx.clone();
                let sc_ts = Arc::clone(&app.scanner);
                thread::spawn(move || {
                    if let Some(msg) = ensure_tailscale_lan_access() {
                        let _ = tx_ts.send(UiEvent::Log(msg));
                        if let Ok(guard) = sc_ts.lock() {
                            if let Some(ref sc) = *guard {
                                sc.scan_now();
                            }
                        }
                    }
                });
            }
            #[cfg(feature = "receiver")]
            if app.settings.mode == TabMode::Receiver {
                app.ensure_scanner_started();
            }
            #[cfg(feature = "sender")]
            {
                // Keep the previous opt-out for farm/receiver launches, but never require an env
                // value for the normal Máy 1 app: without this, installed 2.4.2/2.5.0 never saw a
                // newer release. The receiver build does not compile this block at all.
                if !profile::is_scoped()
                    && std::env::var("TP_ALLOW_GITHUB_CHECK").as_deref() != Ok("0")
                {
                    app.spawn_update_check(false);
                }
                if app.settings.mode == TabMode::Sender {
                    app.settings.auto_start_sender = true;
                    app.sender_wanted = true;
                    app.start_sender();
                }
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
            self.current_app_error(),
        )
    }

    /// Error currently shown/known by the app, attached to "Báo lỗi" reports.
    /// Prefers the visible error banner, then the recorder error, then a host issue.
    fn current_app_error(&self) -> Option<String> {
        fn non_empty(s: &str) -> Option<String> {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_owned())
            }
        }
        if let Some(err) = self.banner_error.as_deref().and_then(non_empty) {
            return Some(err);
        }
        #[cfg(feature = "receiver")]
        if let Some(err) = self
            .recorder_session
            .as_ref()
            .and_then(|r| r.status().last_error)
            .as_deref()
            .and_then(non_empty)
        {
            return Some(err);
        }
        self.host_issue.as_deref().and_then(non_empty)
    }

    /// "Báo lỗi" button: immediately post a report on a background thread so the
    /// UI never blocks. When the telemetry worker is running, it flushes its
    /// queued events together with the explicit ReportButton event and the fresh
    /// status right away; otherwise (telemetry not started) post directly.
    fn start_report(&mut self) {
        if self.report_inflight {
            return;
        }
        self.report_inflight = true;
        self.report_notice = Some(ReportNotice {
            tone: Tone::Accent,
            text: telemetry::REPORT_SENDING_MESSAGE.to_owned(),
            expires_at_ms: 0,
        });
        self.push_log(telemetry::REPORT_SENDING_MESSAGE.to_owned());

        let status = self.build_telemetry_status();
        let last_error = status.last_error.clone();
        let mut details = serde_json::Map::new();
        details.insert("trigger".to_owned(), serde_json::json!("report_button"));
        details.insert(
            "banner_visible".to_owned(),
            serde_json::json!(self.banner_error.is_some()),
        );
        if let Some(err) = &self.banner_error {
            details.insert("banner_error".to_owned(), serde_json::json!(err));
        }
        if let Some(err) = &self.host_issue {
            details.insert("host_issue".to_owned(), serde_json::json!(err));
        }
        #[cfg(feature = "receiver")]
        if let Some(err) = self
            .recorder_session
            .as_ref()
            .and_then(|r| r.status().last_error)
        {
            details.insert("recorder_last_error".to_owned(), serde_json::json!(err));
        }
        let recent_start = self.logs.len().saturating_sub(15);
        details.insert(
            "recent_logs".to_owned(),
            serde_json::json!(self.logs[recent_start..]),
        );
        details.insert(
            "update_state".to_owned(),
            serde_json::json!(format!("{:?}", self.update_state)),
        );
        let event = telemetry::build_user_report_event(
            &status.role,
            last_error.as_deref(),
            serde_json::Value::Object(details),
        );

        let (reply_tx, reply_rx) = mpsc::channel::<Result<usize, String>>();
        let queued = match self.telemetry.as_ref() {
            Some(tc) => tc.report_now(status.clone(), event.clone(), reply_tx),
            None => false,
        };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = if queued {
                match reply_rx.recv_timeout(Duration::from_secs(90)) {
                    Ok(result) => result,
                    Err(_) => Err("Không nhận được phản hồi từ luồng gửi telemetry.".to_owned()),
                }
            } else {
                // Telemetry worker not running (smoke mode / disabled): post directly.
                telemetry::send_snapshot_sync(status, vec![event])
            };
            let _ = tx.send(UiEvent::ReportFinished(result));
        });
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

    #[cfg(feature = "receiver")]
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
    }

    #[cfg(feature = "receiver")]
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
                if !self.smoke_mode {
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
    }

    #[cfg(feature = "receiver")]
    fn selected_host(&self) -> Option<DiscoveredHost> {
        self.discovered_hosts
            .iter()
            .find(|h| format!("{}:{}", h.ip, h.stream_port) == self.selected_host_key)
            .cloned()
            .or_else(|| self.discovered_hosts.first().cloned())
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

    #[cfg(feature = "receiver")]
    fn spawn_register_vcam(&mut self, silent: bool) {
        let tx = self.tx.clone();
        let vcam_dll = self.vendor.vcam_dll.clone();
        let elevated = self.caps.elevated;
        thread::spawn(move || {
            let result = register_vcam_dll(&vcam_dll, elevated);
            let _ = tx.send(UiEvent::VcamRegistered { result, silent });
        });
    }

    #[cfg(feature = "sender")]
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

    #[cfg(feature = "sender")]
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

    #[cfg(feature = "sender")]
    fn apply_downloaded_update(&mut self, installer_path: PathBuf) {
        self.update_state = UpdateUiState::Applying;
        #[cfg(feature = "receiver")]
        {
            self.stop_recorder_blocking();
            self.stop_webcam_feed();
            self.stop_receiver_audio();
            if let Some(sess) = self.receiver_session.take() {
                sess.stop();
            }
            self.receiver_busy = false;
            self.receiver_connected = false;
            self.receiver_status_detail = "Sẵn sàng".to_owned();
        }
        self.stop_direct_stream();
        self.stop_webcam_server();
        self.stop_sender_audio();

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
                self.exit_requested = true;
            }
            Err(e) => {
                self.banner_error = Some(e);
                self.update_state = UpdateUiState::Idle;
            }
        }
    }

    /// Display that Sunshine will capture when the sender starts (device name like `\\.\DISPLAY5`).
    #[cfg(feature = "sender")]
    fn sender_target_display(&self) -> String {
        let selected = if self.caps.hw.displays.len() > 1 {
            self.settings.output_name.trim()
        } else {
            ""
        };
        if !selected.is_empty() {
            return selected.to_owned();
        }
        self.caps
            .hw
            .displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| self.caps.hw.displays.first())
            .map(|d| d.device_name.clone())
            .unwrap_or_default()
    }

    #[cfg(feature = "sender")]
    fn selected_webcam_name(&self) -> Option<String> {
        let sel = self.settings.webcam_device.trim();
        if !sel.is_empty() {
            if let Some(found) = self
                .webcams
                .iter()
                .find(|c| c.eq_ignore_ascii_case(sel))
            {
                return Some(found.clone());
            }
        }
        self.webcams.first().cloned()
    }

    /// Resolves the sender audio source (all system audio or one application's process tree).
    /// Falls back to `System` if `app` mode has no executable selected so sending is never blocked.
    #[cfg(feature = "sender")]
    fn resolve_audio_source(&self) -> sender_audio::AudioSource {
        if self.settings.audio_send_mode == "app" {
            let exe = self.settings.audio_app_exe.trim();
            if !exe.is_empty() {
                return sender_audio::AudioSource::App {
                    exe: exe.to_owned(),
                };
            }
        }
        sender_audio::AudioSource::System
    }

    #[cfg(feature = "sender")]
    fn apply_audio_selection(&mut self) {
        save_settings(&self.settings);
        if self.sender_session.is_some() {
            let source = self.resolve_audio_source();
            if let Some(session) = &self.audio_session {
                session.select_source(source);
            } else {
                let _ = self.start_sender_audio(source);
            }
        }
    }

    #[cfg(feature = "sender")]
    fn stop_sender_audio(&mut self) {
        if let Some(mut sess) = self.audio_session.take() {
            sess.stop();
        }
    }

    #[cfg(feature = "sender")]
    fn start_sender_audio(&mut self, source: sender_audio::AudioSource) -> Result<(), String> {
        self.stop_sender_audio();
        let tx = self.tx.clone();
        let on_log: Arc<dyn Fn(String) + Send + Sync> =
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            });
        let webcam_name = self.selected_webcam_name();
        // Webcam mic is mandatory on the sender; receivers may only mute its inclusion.
        match sender_audio::SenderAudioSession::start(source, webcam_name, true, on_log) {
            Ok(sess) => {
                self.push_log(format!("Nguồn âm thanh Máy 1: {}", sess.metadata()));
                self.audio_session = Some(sess);
                Ok(())
            }
            Err(e) => {
                self.push_log(format!("Không bật được âm thanh Máy 1: {e}"));
                Err(e)
            }
        }
    }

    #[cfg(feature = "receiver")]
    fn stop_receiver_audio(&mut self) {
        if let Some(client) = self.audio_client.take() {
            client.stop();
        }
    }

    #[cfg(feature = "receiver")]
    fn start_receiver_audio(&mut self, host_ip: String) {
        self.stop_receiver_audio();
        let ip = host_ip.trim().to_owned();
        if ip.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let on_log: Arc<dyn Fn(String) + Send + Sync> =
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            });
        let client = audio_link::AudioStreamClient::start_with_mic(
            ip,
            audio_link::AUDIO_TCP_PORT,
            self.settings.webcam_mic_enabled,
            on_log,
        );
        self.audio_client = Some(client);
    }

    /// Sender side (Máy 1): starts the headless webcam server (video only, no window on
    /// P1's desktop). Receivers connect to it over TCP 48197 and bake the camera into
    /// their received video frames.
    #[cfg(feature = "sender")]
    fn start_webcam_server(&mut self) -> Result<bool, String> {
        if self.webcam_server.is_some() {
            return Ok(true);
        }
        // Re-scan when the cached list is stale so a webcam plugged in after launch is picked up.
        let now_ms = now_epoch_ms();
        if now_ms.saturating_sub(self.last_webcam_scan_ms) >= 2000 {
            self.last_webcam_scan_ms = now_ms;
            self.webcams = webcam::list_webcams();
        }
        if self.webcams.is_empty() {
            return Ok(false);
        }
        let chosen = if self.settings.webcam_device.trim().is_empty() {
            None
        } else {
            Some(self.settings.webcam_device.trim().to_owned())
        };
        let tx = self.tx.clone();
        let on_log: Arc<dyn Fn(String) + Send + Sync> =
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            });
        match webcam::start_server(chosen, webcam::WEBCAM_TCP_PORT, on_log) {
            Ok(Some(server)) => {
                self.webcam_server = Some(server);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(e) => Err(format!("Không bật được webcam Máy 1: {e}")),
        }
    }

    #[cfg(feature = "sender")]
    fn stop_webcam_server(&mut self) {
        if let Some(mut server) = self.webcam_server.take() {
            server.stop();
        }
    }

    /// Receiver side (Máy 2): connects to the sender's webcam server and bakes the
    /// received camera into the decoded video frames (Capture Card ảo / OBS / TikTok).
    /// Never opens a local camera on the receiver machine.
    #[cfg(feature = "receiver")]
    fn start_remote_webcam_feed(&mut self, host_ip: String, video_w: u32, video_h: u32) {
        if self.webcam_feed.is_some() || host_ip.trim().is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let on_log: Arc<dyn Fn(String) + Send + Sync> =
            Arc::new(move |m| {
                let _ = tx.send(UiEvent::Log(m));
            });
        match webcam::start_remote_feed(
            host_ip.trim().to_owned(),
            webcam::WEBCAM_TCP_PORT,
            video_w,
            video_h,
            true,
            on_log,
        ) {
            Ok(feed) => {
                self.webcam_feed = Some(feed);
            }
            Err(e) => {
                self.push_log(format!("Không bật được nhận webcam từ Máy 1: {e}"));
            }
        }
    }

    #[cfg(feature = "receiver")]
    fn stop_webcam_feed(&mut self) {
        if let Some(mut feed) = self.webcam_feed.take() {
            feed.stop();
        }
    }

    /// Opens (or focuses) another LANStream profile window. Each profile is its own process
    /// with its own data folder / SHM namespace; P2 and P3 are receive-only.
    #[cfg(feature = "receiver")]
    fn open_profile(&mut self, slot: u8) {
        if slot == 0 || slot > profile::MAX_PROFILE_SLOTS {
            return;
        }
        if slot == profile::active_slot().max(1) {
            return;
        }
        if focus_lanstream_window(slot) {
            self.push_log(format!("Đã đưa cửa sổ P{slot} đang chạy lên trước."));
            return;
        }
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                self.banner_error = Some(format!("Không xác định được LANStream.exe để mở P{slot}: {e}"));
                return;
            }
        };
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg(format!("--profile={slot}"));
        if slot >= 2 {
            cmd.arg("--mode=receiver");
        }
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
        }
        match cmd.spawn() {
            Ok(_) => self.push_log(format!(
                "Đã mở LANStream P{slot}{}.",
                if slot >= 2 { " (chỉ thu)" } else { "" }
            )),
            Err(e) => {
                self.banner_error = Some(format!("Không mở được LANStream P{slot}: {e}"));
            }
        }
    }

    #[cfg(feature = "sender")]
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

        self.sender_wanted = true;
        let display = self.sender_target_display();
        let ultra = self.caps.hw.displays.iter().any(|d| d.device_name == display
            && d.width >= 2560 && d.height >= 1440 && d.refresh_hz >= 59);
        quality::QHD.store(ultra, std::sync::atomic::Ordering::Release);
        let audio_source = self.resolve_audio_source();

        self.settings.webcam_overlay = true;
        self.settings.webcam_mic_enabled = true;
        self.banner_error = None;

        // Webcam + webcam mic are best-effort: a missing/busy camera or missing mic
        // never blocks screen/audio sending and never shows an error banner.
        self.stop_webcam_server();
        match self.start_webcam_server() {
            Ok(_) => {}
            Err(e) => self.push_log(format!("Bỏ qua webcam Máy 1: {e}")),
        }
        let _ = self.start_sender_audio(audio_source);

        // Certificate-free direct channel: LANStream-owned TCP+UDP video server + native MF encode.
        // No Sunshine, no Moonlight, no FFmpeg, no X.509 pairing.
        if let Err(e) = self.start_direct_stream() {
            self.stop_sender_audio();
            self.stop_webcam_server();
            self.last_sender_retry_ms = now_epoch_ms();
            self.record_error_telemetry("SenderFailed", &e);
            self.banner_error = Some(e);
            return;
        }
        self.sender_busy = false;
        self.sender_port = transport::DIRECT_STREAM_PORT;
        self.sender_session = Some(SenderSession::direct_marker());
        save_settings(&self.settings);
    }

    #[cfg(feature = "sender")]
    fn stop_sender(&mut self) {
        self.sender_wanted = false;
        self.stop_sender_audio();
        self.stop_webcam_server();
        #[cfg(feature = "sender")]
        self.stop_direct_stream();
        if let Some(sess) = self.sender_session.take() {
            let tx = self.tx.clone();
            self.sender_busy = true;
            thread::spawn(move || {
                sess.stop();
                let _ = tx.send(UiEvent::SenderStopped);
            });
        }
    }

    /// Starts the LANStream-owned certificate-free direct video channel: native DXGI
    /// Desktop Duplication + Media Foundation hardware encoder -> TCP+UDP 48300.
    /// Zero Sunshine, zero Moonlight, zero FFmpeg.
    #[cfg(feature = "sender")]
    fn start_direct_stream(&mut self) -> Result<(), String> {
        self.stop_direct_stream();
        let force_keyframe = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.direct_force_keyframe = Arc::clone(&force_keyframe);
        let kf_for_server = Arc::clone(&force_keyframe);
        let tx = self.tx.clone();
        let tx_cfg = self.tx.clone();
        let rect_for_input = Arc::clone(&self.direct_display_rect);
        let log_srv: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
            let _ = tx.send(UiEvent::Log(m));
        });
        let server = direct::DirectServer::start_with_full_callbacks(
            transport::DIRECT_STREAM_PORT,
            Arc::new(move || {
                kf_for_server.store(true, std::sync::atomic::Ordering::Release);
            }),
            Arc::new(move |val| {
                let _ = tx_cfg.send(UiEvent::RemoteConfig(val));
            }),
            Arc::new(move |ev| {
                let drect = rect_for_input.lock().ok().and_then(|g| *g);
                remote_input::inject_remote_input(&ev, drect);
            }),
            log_srv,
        )?;
        self.direct_server = Some(server);

        let encoder_label = match self.spawn_direct_encoder() {
            Ok(label) => label,
            Err(e) => {
                self.stop_direct_stream();
                return Err(e);
            }
        };

        // Advertise the direct port over LAN discovery/HTTP so receivers find it without pairing.
        let meta = SenderMetadata {
            wifi: list_lan_interfaces().iter().any(|n| n.kind == win_native::NicKind::Wifi),
            host_id: self.settings.host_id.clone(),
            host_name: local_computer_name(),
            gpu_name: self.caps.hw.primary_gpu.clone(),
            refresh_hz: self.caps.hw.max_refresh_hz,
            stream_port: transport::DIRECT_STREAM_PORT,
            capture_method: "dxgi-dda".to_owned(),
            encoder_method: encoder_label,
            view_only: true,
            direct_port: transport::DIRECT_STREAM_PORT,
        };
        match SenderHub::start(
            meta,
            LAN_PAIR_PORT,
            LAN_DISCOVERY_PORT,
            Arc::new(|_pin, _name, _ip| Ok(())),
            Arc::new(|_| {}),
        ) {
            Ok(hub) => {
                self.direct_hub = Some(hub);
                self.push_sender_state();
                Ok(())
            }
            Err(e) => {
                self.stop_direct_stream();
                Err(e)
            }
        }
    }

    #[cfg(feature = "sender")]
    fn build_sender_state_json(&self) -> serde_json::Value {
        let (w, h, fps, measured_fps, bitrate_mbps, codec, encoder, zero_copy, encode_ms) =
            if let Some(ref enc) = self.direct_encoder {
                let ms = (enc.encode_us() as f64) / 1000.0;
                (
                    enc.width(),
                    enc.height(),
                    enc.fps(),
                    (enc.measured_fps() * 10.0).round() / 10.0,
                    (enc.current_bitrate_kbps() + 500) / 1000,
                    enc.codec_label().to_owned(),
                    enc.encoder_name(),
                    enc.is_gpu_zero_copy(),
                    (ms * 10.0).round() / 10.0,
                )
            } else {
                let (rw, rh) = resolution_dims(&self.settings.resolution);
                (
                    rw,
                    rh,
                    self.settings.fps,
                    0.0,
                    self.settings.bitrate_mbps,
                    self.settings.video_codec.clone(),
                    String::new(),
                    false,
                    0.0,
                )
            };
        let displays: Vec<serde_json::Value> = self
            .caps
            .hw
            .displays
            .iter()
            .map(|d| serde_json::json!({ "id": d.device_name, "label": d.label }))
            .collect();
        let gpus: Vec<String> = self.caps.hw.gpus.iter().map(|g| g.name.clone()).collect();
        let audio_apps: Vec<serde_json::Value> = self
            .audio_apps
            .iter()
            .take(12)
            .map(|a| serde_json::json!({ "exe": a.exe, "label": if a.label.trim().is_empty() { a.exe.as_str() } else { a.label.as_str() } }))
            .collect();
        serde_json::json!({
            "hostName": local_computer_name(),
            "width": w,
            "height": h,
            "fps": fps,
            "measuredFps": measured_fps,
            "bitrateMbps": bitrate_mbps,
            "codec": codec,
            "encoder": encoder,
            "zeroCopy": zero_copy,
            "encodeMs": encode_ms,
            "display": self.settings.output_name,
            "encoderGpu": self.settings.encoder_gpu,
            "webcam": self.settings.webcam_overlay,
            "webcamDevice": self.settings.webcam_device,
            "audioMode": self.settings.audio_send_mode,
            "audioApp": self.settings.audio_app_exe,
            "displays": displays,
            "gpus": gpus,
            "webcams": self.webcams,
            "audioApps": audio_apps,
        })
    }

    #[cfg(feature = "sender")]
    fn push_sender_state(&self) {
        if let Some(ref srv) = self.direct_server {
            srv.set_sender_state(&self.build_sender_state_json());
        }
    }

    #[cfg(feature = "sender")]
    fn spawn_direct_encoder(&mut self) -> Result<String, String> {
        let Some(ref server) = self.direct_server else {
            return Err("Kênh video trực tiếp chưa được khởi tạo.".to_owned());
        };
        let publisher = server.publisher();
        let congestion = server.congestion_counter();
        let force_keyframe = Arc::clone(&self.direct_force_keyframe);
        let tx_enc = self.tx.clone();
        let log_enc: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
            let _ = tx_enc.send(UiEvent::Log(m));
        });
        let codec: &'static str = if self.settings.video_codec.eq_ignore_ascii_case("hevc") {
            "hevc"
        } else {
            "h264"
        };
        let (cfg_w, cfg_h) = resolution_dims(&self.settings.resolution);
        let (enc_w, enc_h) = if self.settings.resolution.trim() == "1600x900" {
            (1920, 1080)
        } else {
            (cfg_w, cfg_h)
        };
        let enc_fps = self.settings.fps.clamp(30, 120);
        let enc_bitrate_kbps = self.settings.bitrate_mbps.clamp(5, 80) * 1000;
        let opts = direct_encoder::DirectEncoderOpts {
            display_name: self.sender_target_display(),
            encoder_gpu: self.settings.encoder_gpu.clone(),
            width: enc_w,
            height: enc_h,
            fps: enc_fps,
            bitrate_kbps: enc_bitrate_kbps,
            codec,
            prefer_hardware: true,
        };
        let enc = direct_encoder::DirectEncoder::start_with_controls(
            &opts,
            publisher,
            force_keyframe,
            Some(congestion),
            log_enc,
        )?;
        let encoder_label = enc.encoder_name();
        if let Ok(mut dr) = self.direct_display_rect.lock() {
            *dr = Some(enc.display_rect());
        }
        self.direct_encoder = Some(enc);
        Ok(encoder_label)
    }

    #[cfg(feature = "sender")]
    fn restart_direct_encoder_in_place(&mut self) {
        if self.direct_server.is_none() {
            return;
        }
        if let Some(mut old) = self.direct_encoder.take() {
            old.stop();
        }
        self.direct_force_keyframe
            .store(true, std::sync::atomic::Ordering::Release);
        match self.spawn_direct_encoder() {
            Ok(label) => {
                self.push_log(format!("Đã khởi động lại bộ mã hoá từ xa: {label}"));
                self.push_sender_state();
            }
            Err(e) => {
                self.push_log(format!("Lỗi khởi động lại bộ mã hoá từ xa: {e}"));
                self.banner_error = Some(e);
            }
        }
    }

    #[cfg(feature = "sender")]
    fn apply_remote_config(&mut self, cfg: serde_json::Value) {
        let Some(obj) = cfg.as_object() else {
            return;
        };
        if obj.get("stop_sender").and_then(|v| v.as_bool()) == Some(true) {
            self.push_log("Máy 2 yêu cầu dừng phát từ xa.".to_owned());
            self.stop_sender();
            return;
        }

        let mut need_enc_restart = obj.get("restart_sender").and_then(|v| v.as_bool()) == Some(true);
        let mut applied: Vec<String> = Vec::new();
        let mut live_bitrate_kbps: Option<u32> = None;

        if let Some(kbps) = obj.get("bitrate_kbps").and_then(|v| v.as_u64()) {
            let clamped = kbps.clamp(5_000, 80_000) as u32;
            self.settings.bitrate_mbps = (clamped + 500) / 1000;
            live_bitrate_kbps = Some(clamped);
            applied.push(format!("bitrate={} Mbps", self.settings.bitrate_mbps));
        }
        if let Some(fps) = obj.get("fps").and_then(|v| v.as_u64()) {
            let clamped = fps.clamp(30, 120) as u32;
            if self.settings.fps != clamped {
                self.settings.fps = clamped;
                need_enc_restart = true;
            }
            applied.push(format!("fps={clamped}"));
        }
        if let Some(res) = obj.get("resolution").and_then(|v| v.as_str()) {
            let trimmed = res.trim();
            if !trimmed.is_empty() && self.settings.resolution != trimmed {
                self.settings.resolution = trimmed.to_owned();
                need_enc_restart = true;
                applied.push(format!("res={trimmed}"));
            }
        }
        if let Some(codec) = obj.get("codec").and_then(|v| v.as_str()) {
            let norm = if codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265") || codec.eq_ignore_ascii_case("h.265") {
                "HEVC"
            } else {
                "H.264"
            };
            if self.settings.video_codec != norm {
                self.settings.video_codec = norm.to_owned();
                need_enc_restart = true;
            }
            applied.push(format!("codec={norm}"));
        }
        if let Some(disp) = obj.get("display").and_then(|v| v.as_str()) {
            let trimmed = disp.trim();
            if self.settings.output_name != trimmed {
                self.settings.output_name = trimmed.to_owned();
                need_enc_restart = true;
                applied.push(format!("display={}", if trimmed.is_empty() { "auto" } else { trimmed }));
            }
        }
        if let Some(gpu) = obj.get("encoder_gpu").and_then(|v| v.as_str()) {
            let trimmed = gpu.trim();
            if self.settings.encoder_gpu != trimmed {
                self.settings.encoder_gpu = trimmed.to_owned();
                need_enc_restart = true;
                applied.push(format!("gpu={}", if trimmed.is_empty() { "auto" } else { trimmed }));
            }
        }
        if let Some(w_on) = obj.get("webcam").and_then(|v| v.as_bool()) {
            self.settings.webcam_overlay = w_on;
            if w_on {
                let _ = self.start_webcam_server();
            } else {
                self.stop_webcam_server();
            }
            applied.push(format!("webcam={}", if w_on { "on" } else { "off" }));
        }
        if let Some(cam) = obj.get("webcam_device").and_then(|v| v.as_str()) {
            let trimmed = cam.trim().to_owned();
            if self.settings.webcam_device != trimmed {
                self.settings.webcam_device = trimmed;
                if self.webcam_server.is_some() {
                    self.stop_webcam_server();
                    let _ = self.start_webcam_server();
                }
                applied.push("webcam_device".to_owned());
            }
        }
        let mut audio_changed = false;
        if let Some(mode) = obj.get("audio_mode").and_then(|v| v.as_str()) {
            if matches!(mode, "system" | "app") && self.settings.audio_send_mode != mode {
                self.settings.audio_send_mode = mode.to_owned();
                audio_changed = true;
                applied.push(format!("audio_mode={mode}"));
            }
        }
        if let Some(app_exe) = obj.get("audio_app").and_then(|v| v.as_str()) {
            let trimmed = app_exe.trim().to_owned();
            if self.settings.audio_app_exe != trimmed {
                self.settings.audio_app_exe = trimmed;
                audio_changed = true;
                applied.push("audio_app".to_owned());
            }
        }
        if audio_changed || obj.get("restart_sender").and_then(|v| v.as_bool()) == Some(true) {
            self.apply_audio_selection();
        }
        save_settings(&self.settings);

        if need_enc_restart && self.direct_server.is_some() {
            self.restart_direct_encoder_in_place();
        } else if let Some(kbps) = live_bitrate_kbps {
            if let Some(ref enc) = self.direct_encoder {
                enc.set_bitrate_kbps(kbps);
            }
            self.push_sender_state();
        } else {
            self.push_sender_state();
        }
        if !applied.is_empty() {
            self.push_log(format!("Điều khiển từ xa từ Máy 2: {}", applied.join(", ")));
        }
    }

    #[cfg(feature = "sender")]
    fn stop_direct_stream(&mut self) {
        if let Some(mut enc) = self.direct_encoder.take() {
            enc.stop();
        }
        if let Some(hub) = self.direct_hub.take() {
            hub.stop();
        }
        if let Some(srv) = self.direct_server.take() {
            srv.stop();
        }
    }

    /// Starts the certificate-free direct video channel on Máy 2: TCP client to
    /// `host:48300` -> Native Media Foundation decode -> Video_v2 & Packet_v2 SHM.
    /// Zero Moonlight, zero FFmpeg, zero certificate pairing.
    #[cfg(feature = "receiver")]
    fn start_direct_receiver(&mut self, host: String, direct_port: u16) -> Result<(), String> {
        self.stop_direct_receiver();
        let tx = self.tx.clone();
        let on_log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
            let _ = tx.send(UiEvent::Log(m));
        });
        let (w, h) = resolution_dims(&self.settings.resolution);
        let fps = self.settings.fps;
        let codec = if self.settings.video_codec.eq_ignore_ascii_case("hevc") {
            "hevc"
        } else {
            "h264"
        };
        let kf_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kf_for_dec = Arc::clone(&kf_flag);
        let decoder = Arc::new(direct_decoder::DirectDecoder::start(
            codec,
            w,
            h,
            fps,
            self.settings.gpu_hardware_decode,
            Arc::new(move || {
                kf_for_dec.store(true, std::sync::atomic::Ordering::Release);
            }),
            Arc::clone(&on_log),
        )?);
        let dec_for_au = Arc::clone(&decoder);
        let client = direct::DirectClient::start_with_keyframe_flag(
            host,
            direct_port,
            kf_flag,
            Arc::new(move |au: direct::VideoAu| {
                dec_for_au.feed(&au);
            }),
        );
        self.direct_decoder = Some(decoder);
        self.direct_client = Some(client);
        Ok(())
    }

    #[cfg(feature = "receiver")]
    fn stop_direct_receiver(&mut self) {
        self.direct_active = false;
        self.direct_host_id.clear();
        self.direct_port = 0;
        self.receiver_connected = false;
        if let Some(cli) = self.direct_client.take() {
            cli.stop();
        }
        if let Some(dec) = self.direct_decoder.take() {
            dec.stop();
        }
    }

    #[cfg(feature = "receiver")]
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

    #[cfg(feature = "receiver")]
    fn start_receiver(&mut self) {
        if self.receiver_busy || self.receiver_session.is_some() || self.direct_active {
            return;
        }
        self.resume_host=None;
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
        let remote_webcam_ip = host_opt
            .as_ref()
            .map(|h| h.ip.clone())
            .unwrap_or_else(|| {
                let raw = self.settings.manual_ip.trim();
                raw.split(':').next().unwrap_or(raw).to_owned()
            });
        let (width, height) = resolution_dims(&self.settings.resolution);
        self.remote_host_ip = remote_webcam_ip.clone();
        self.stop_webcam_feed();
        self.stop_receiver_audio();
        // The webcam belongs to Máy 1 (sender); Máy 2 only receives the side-channel
        // feed when its own webcam toggle is ON. Máy 2 never opens a local camera.
        if self.settings.webcam_overlay {
            self.start_remote_webcam_feed(remote_webcam_ip.clone(), width, height);
        }
        self.start_receiver_audio(remote_webcam_ip.clone());

        // Certificate-free direct channel replaces Moonlight when the sender advertises
        // a direct port (LANStream >= 2.6 / direct channel). The webcam + PCM audio links
        // above are the same ones the direct sender serves (48197 / 48210).
        let direct_port = host_opt
            .as_ref()
            .map(|h| h.direct_port)
            .unwrap_or(0);
        if direct_port != 0 && !remote_webcam_ip.trim().is_empty() {
            match self.start_direct_receiver(remote_webcam_ip.clone(), direct_port) {
                Ok(()) => {
                    self.direct_active = true;
                    self.direct_port = direct_port;
                    self.direct_host_id = host_opt
                        .as_ref()
                        .map(|h| h.host_id.clone())
                        .unwrap_or_default();
                    self.receiver_busy = false;
                    self.receiver_connected = true;
                    self.receiver_status_detail = format!("Đang thu trực tiếp (UDP+FEC) · {remote_webcam_ip}:{direct_port}");
                    if let Some(ref h) = host_opt {
                        if !h.host_id.is_empty() {
                            let _ = std::fs::write(
                                get_app_data_dir().join("last-connected-host.txt"),
                                &h.host_id,
                            );
                        }
                    }
                    self.push_log(format!(
                        "Đang thu video trực tiếp từ Máy 1 ({}:{}) — UDP+FEC / tự dự phòng TCP, không cần chứng chỉ, không dùng Moonlight/FFmpeg.",
                        remote_webcam_ip, direct_port
                    ));
                    return;
                }
                Err(e) => {
                    self.banner_error = Some(format!(
                        "Máy 1 dùng kênh video trực tiếp nhưng không giải mã được: {e}"
                    ));
                    self.push_log(format!("Không khởi động được kênh video trực tiếp: {e}"));
                    self.receiver_busy = false;
                    self.receiver_status_detail = "Lỗi bộ giải mã Media Foundation".to_owned();
                    self.record_error_telemetry("DirectReceiverFailed", &e);
                    return;
                }
            }
        }

        let tx = self.tx.clone();
        let moon_exe = self.vendor.moonlight_exe.clone();
        let tap_dll = self.vendor.tap_dll.clone();
        let cfg = self.settings.clone();
        let client_name = local_computer_name();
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
            // Audio uses the dedicated TCP stream and the profile-specific PCM ring.
            // (read by TP Audio Router / OBS / TikTok). No external mixer is driven here.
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
            if target_host.direct_port != 0 {
                let _ = tx.send(UiEvent::ManualDirectHostReady(target_host));
                return;
            }

            let nics = win_native::list_lan_interfaces();
            let local_kind = discovery::classify_ip_nic_kind(&target_host.ip, &nics);
            let mbps = link_mbps(local_kind, target_host.wifi);
            let _ = tx.send(UiEvent::Log(format!("1080p60 Ultra · trần {mbps} Mbps · FEC tự động 12–30% với máy gửi mới")));
            let status_tx = tx.clone();
            let log_tx = tx.clone();

            let remembered=target_host.host_id.clone();
            let res = ReceiverSession::start(
                moon_exe,
                ReceiverLaunchOpts {
                    host: target_host,
                    client_name,
                    tap_dll,
                    width,
                    height,
                    fps: cfg.fps,
                    bitrate_kbps: mbps * 1000,
                    display_mode: "windowed".to_owned(),
                    video_codec: cfg.video_codec.clone(),
                    audio_device: "vcam".to_owned(),
                    available_audio: Vec::new(),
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
                    if !remembered.is_empty() {
                        let _ = std::fs::write(get_app_data_dir().join("last-connected-host.txt"),remembered);
                    }
                    let _ = tx.send(UiEvent::ReceiverStarted(sess));
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::ReceiverFailed(e));
                }
            }
        });
    }

    #[cfg(feature = "receiver")]
    fn resolve_record_target(&self) -> Result<recorder::RecordTarget, String> {
        // Recordings always go to the user-chosen local folder (or a manually entered SMB path).
        let folder = self.settings.record_path.trim();
        if folder.is_empty() {
            return Err("Chưa chọn thư mục lưu video.".to_owned());
        }
        Ok(recorder::RecordTarget::LocalOrSmb {
            folder: folder.to_owned(),
            smb_user: self.settings.record_smb_user.clone(),
            smb_pass: self.settings.record_smb_pass.clone(),
        })
    }

    /// Folder shown in the UI, opened by "Mở thư mục" and used for the free-space hint.
    #[cfg(feature = "receiver")]
    fn record_dir(&self) -> PathBuf {
        let p = self.settings.record_path.trim();
        if p.is_empty() {
            PathBuf::from(default_record_path())
        } else {
            PathBuf::from(p)
        }
    }

    #[cfg(feature = "receiver")]
    fn start_recorder(&mut self) {
        if self.recorder_session.is_some() {
            return;
        }
        if self.recorder_stopping {
            self.push_log(
                "Đang chốt bản ghi trước, vui lòng đợi xong rồi bấm Ghi ngay.".to_owned(),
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
        // Recording names follow `LANSTREAM_<dd_mm_yyyy>_<MAY>.mp4`: use the source machine
        // advertised by Máy 1 (the selected host), falling back to the local PC name.
        let host_label = self
            .selected_host()
            .map(|h| h.host_name)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(local_computer_name);
        let session_id = recorder::recording_session_prefix(&host_label);
        let opts = recorder::RecorderOpts {
            target,
            min_free_gb: 0,
            split_minutes: 0,
            host_label: host_label.clone(),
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

    #[cfg(feature = "receiver")]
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
        if (self.receiver_session.is_some() || self.direct_active)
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

    #[cfg(feature = "receiver")]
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

    #[cfg(feature = "receiver")]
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

    #[cfg(feature = "receiver")]
    fn open_folder_in_explorer(&mut self, dir_str: &str) {
        let trimmed = dir_str.trim();
        if trimmed.is_empty() {
            return;
        }
        if !trimmed.starts_with(r"\\") && !Path::new(trimmed).exists() {
            let _ = std::fs::create_dir_all(trimmed);
        }
        let dir_path = Path::new(trimmed);
        let newest_mp4 = win_native::newest_lanstream_mp4_in_dir(dir_path);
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
    #[cfg(feature = "receiver")]
    fn stop_receiver(&mut self) {
        self.user_wants_receiver = false;
        self.stop_direct_receiver();
        self.stop_receiver_audio();
        self.stop_webcam_feed();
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

    fn drain_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::Log(m) => self.push_log(m),
                UiEvent::Error(e) => {
                    self.record_error_telemetry("UiError", &e);
                    self.banner_error = Some(e);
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
                #[cfg(feature = "receiver")]
                UiEvent::VcamRegistered { result: Ok(ok), silent } => {
                    self.caps.vcam_ready = ok;
                    if ok {
                        self.push_log("Đã kích hoạt thiết bị LANStream Capture Card thành công.".to_owned());
                    } else if !silent {
                        self.push_log("Chưa xác nhận được driver LANStream Capture Card.".to_owned());
                    }
                }
                #[cfg(feature = "receiver")]
                UiEvent::VcamRegistered { result: Err(e), silent } => {
                    if !silent {
                        self.record_error_telemetry("VcamRegError", &e);
                        self.banner_error = Some(e);
                    }
                }
                #[cfg(feature = "sender")]
                UiEvent::SenderStarted(port, sess) => {
                    self.sender_busy = false;
                    self.sender_port = port;
                    self.sender_session = Some(sess);
                }
                #[cfg(feature = "sender")]
                UiEvent::SenderFailed(e) => {
                    self.stop_webcam_server();
                    self.stop_sender_audio();
                    self.sender_busy = false;
                    self.record_error_telemetry("SenderFailed", &e);
                    self.banner_error = Some(e);
                }
                #[cfg(feature = "sender")]
                UiEvent::SenderStopped => {
                    self.stop_webcam_server();
                    self.stop_sender_audio();
                    self.sender_busy = false;
                    self.paired_count = 0;
                    self.last_paired_client.clear();
                    self.push_log("Đã dừng phát tín hiệu LAN.".to_owned());
                }
                #[cfg(feature = "sender")]
                UiEvent::SenderPaired(who) => {
                    self.paired_count += 1;
                    self.last_paired_client = who;
                }
                #[cfg(feature = "sender")]
                UiEvent::RemoteConfig(cfg) => {
                    self.apply_remote_config(cfg);
                }
                #[cfg(feature = "receiver")]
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
                #[cfg(feature = "receiver")]
                UiEvent::ManualDirectHostReady(host) => {
                    if let Some(slot) = self.discovered_hosts.iter_mut().find(|h| {
                        h.host_id == host.host_id
                            || (h.ip == host.ip && h.stream_port == host.stream_port)
                    }) {
                        *slot = host.clone();
                    } else {
                        self.discovered_hosts.push(host.clone());
                    }
                    self.selected_host_key = format!("{}:{}", host.ip, host.stream_port);
                    if host.ip != self.remote_host_ip {
                        self.remote_host_ip = host.ip.clone();
                        self.stop_receiver_audio();
                        self.start_receiver_audio(host.ip.clone());
                        self.stop_webcam_feed();
                        if self.settings.webcam_overlay {
                            let (w, ht) = resolution_dims(&self.settings.resolution);
                            self.start_remote_webcam_feed(host.ip.clone(), w, ht);
                        }
                    }
                    match self.start_direct_receiver(host.ip.clone(), host.direct_port) {
                        Ok(()) => {
                            self.direct_active = true;
                            self.direct_port = host.direct_port;
                            self.direct_host_id = host.host_id.clone();
                            self.receiver_busy = false;
                            self.receiver_connected = true;
                            self.receiver_status_detail = format!(
                                "Đang thu trực tiếp (UDP+FEC) · {}:{}",
                                host.ip, host.direct_port
                            );
                            if !host.host_id.is_empty() {
                                let _ = std::fs::write(
                                    get_app_data_dir().join("last-connected-host.txt"),
                                    &host.host_id,
                                );
                            }
                            self.push_log(format!(
                                "Kết nối IP thủ công vào kênh trực tiếp {}:{} — không dùng Moonlight/FFmpeg.",
                                host.ip, host.direct_port
                            ));
                        }
                        Err(e) => {
                            self.receiver_busy = false;
                            self.receiver_connected = false;
                            self.receiver_status_detail = "Lỗi bộ giải mã Media Foundation".to_owned();
                            self.banner_error = Some(format!(
                                "Máy 1 dùng kênh video trực tiếp nhưng không giải mã được: {e}"
                            ));
                            self.record_error_telemetry("DirectReceiverFailed", &e);
                        }
                    }
                }
                #[cfg(feature = "receiver")]
                UiEvent::ReceiverStarted(sess) => {
                    self.receiver_busy = false;
                    self.receiver_connected = true;
                    self.receiver_session = Some(sess);
                    if self.settings.auto_record_fhd {
                        self.start_recorder();
                    }
                }
                #[cfg(feature = "receiver")]
                UiEvent::ReceiverFailed(e) => {
                    self.stop_receiver_audio();
                    self.stop_webcam_feed();
                    self.stop_recorder();
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                    self.record_error_telemetry("ReceiverFailed", &e);
                    self.banner_error = Some(e);
                }
                #[cfg(feature = "receiver")]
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
                #[cfg(feature = "receiver")]
                UiEvent::ReceiverStopped => {
                    self.stop_receiver_audio();
                    self.stop_webcam_feed();
                    self.stop_recorder();
                    self.receiver_busy = false;
                    self.receiver_connected = false;
                    self.receiver_status_detail = "Sẵn sàng".to_owned();
                    // Receiver stopped by the user: do not auto-restart it.
                    self.user_wants_receiver = false;
                }
                #[cfg(feature = "sender")]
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
                            #[cfg(feature = "sender")]
                            crate::tray::set_update_available(None);
                            if manual {
                                self.push_log(
                                    "Không có kết nối Internet để kiểm tra bản mới (Chế độ Local LAN vẫn hoạt động bình thường)."
                                        .to_owned(),
                                );
                            }
                        }
                        updater::UpdateCheckOutcome::UpToDate(v) => {
                            self.update_state = UpdateUiState::UpToDate;
                            #[cfg(feature = "sender")]
                            crate::tray::set_update_available(None);
                            if manual {
                                let ver = v.trim_start_matches(['v', 'V']);
                                self.push_log(format!("Đã ở phiên bản mới nhất v{ver}."));
                            }
                        }
                        updater::UpdateCheckOutcome::Available(info) => {
                            let ver = info.version.trim_start_matches(['v', 'V']).to_owned();
                            self.update_state = UpdateUiState::Available(info);
                            #[cfg(feature = "sender")]
                            crate::tray::set_update_available(Some(ver.clone()));
                            self.push_log(format!(
                                "Có bản cập nhật mới v{ver} trên GitHub Releases."
                            ));
                        }
                    }
                }
                #[cfg(feature = "sender")]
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
                #[cfg(feature = "sender")]
                UiEvent::UpdateReadyToApply(installer_path) => {
                    self.apply_downloaded_update(installer_path);
                }
                #[cfg(feature = "sender")]
                UiEvent::UpdateFailed(e) => {
                    self.update_state = UpdateUiState::Idle;
                    #[cfg(feature = "sender")]
                    crate::tray::set_update_available(None);
                    self.record_error_telemetry("UpdateFailed", &e);
                    self.banner_error = Some(e.clone());
                    self.push_log(format!("Cập nhật thất bại: {e}"));
                }
                UiEvent::HostIssueUpdated(issue) => {
                    if issue.is_some() && issue != self.host_issue {
                        if let Some(ref msg) = issue {
                            self.push_log(format!("Cảnh báo host ngoài: {msg}"));
                        }
                    }
                    self.host_issue = issue;
                }
                UiEvent::ReportFinished(result) => {
                    self.report_inflight = false;
                    let (tone, text) = match result {
                        Ok(_) => (Tone::Ok, telemetry::REPORT_SUCCESS_MESSAGE.to_owned()),
                        Err(e) => (Tone::Danger, telemetry::report_failure_message(&e)),
                    };
                    // Success auto-hides; a failure stays until dismissed or superseded.
                    let expires_at_ms = if tone == Tone::Ok {
                        now_epoch_ms() + REPORT_SUCCESS_NOTICE_MS
                    } else {
                        0
                    };
                    self.report_notice = Some(ReportNotice {
                        tone,
                        text: text.clone(),
                        expires_at_ms,
                    });
                    self.push_log(text);
                }
                #[cfg(feature = "receiver")]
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
                            && (self.receiver_session.is_some() || self.direct_active)
                            && self.receiver_connected
                            && self.recorder_session.is_none()
                        {
                            self.start_recorder();
                        }
                    }
                }
                #[cfg(not(all(feature = "sender", feature = "receiver")))]
                _ => {}
            }
        }
    }

    /// Smoke automation: after a few rendered frames write the status file and ask to exit.
    /// Returns `true` when the front-end should close.
    fn handle_automation(&mut self) -> bool {
        if self.smoke_mode {
            self.smoke_frames += 1;
            if self.smoke_frames >= 3 {
                if let Some(ref path) = self.status_file {
                    let _ = std::fs::write(path, "LANSTREAM_SMOKE_OK\n");
                }
                println!("LANSTREAM_SMOKE_OK");
                return true;
            }
        }
        false
    }

}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Neutral,
    Ok,
    Warn,
    Danger,
    Accent,
}

/// How long the "Báo lỗi" success notice stays visible before auto-hiding.
const REPORT_SUCCESS_NOTICE_MS: u64 = 8_000;

/// Inline feedback for the "Báo lỗi" button, rendered in the notice bar.
#[derive(Clone, Debug)]
pub(crate) struct ReportNotice {
    pub tone: Tone,
    pub text: String,
    /// 0 = keep until replaced/dismissed; otherwise epoch ms when it auto-hides.
    pub expires_at_ms: u64,
}

#[derive(Clone)]
pub(crate) struct HostRow {
    pub key: String,
    pub host_name: String,
    pub gpu_name: String,
    pub refresh_hz: u32,
}

#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct DisplayRow {
    pub device_name: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct GpuRow {
    pub name: String,
    pub backend_label: String,
    pub has_output: bool,
}

#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct AudioAppRow {
    pub pid: u32,
    pub exe: String,
    pub label: String,
}

#[derive(Clone, Default)]
pub(crate) struct RecView {
    pub recording: bool,
    pub finalizing: bool,
    pub active_file: String,
    pub bytes_written: u64,
    pub elapsed_secs: u64,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub(crate) enum UpdateView {
    Idle,
    Checking(bool),
    UpToDate,
    Available(String),
    Downloading(String, u8),
    Applying,
}

/// Everything the GPUI front-end draws, captured once per frame from the controller.
#[allow(dead_code)]
pub(crate) struct ViewModel {
    pub mode: TabMode,
    pub slot: u8,
    pub version: String,
    pub gpu: String,
    pub refresh_hz: u32,
    pub firewall_ready: bool,
    pub vcam_ready: bool,
    pub primary_ip: Option<String>,
    pub nic_label: String,
    pub top_status: &'static str,
    pub top_tone: Tone,
    pub banner_error: Option<String>,
    pub host_issue: Option<String>,
    pub report_inflight: bool,
    pub report_notice: Option<(Tone, String)>,
    pub logs: Vec<String>,
    pub update: UpdateView,

    // settings

    pub video_codec: String,
    pub gpu_hardware_decode: bool,
    pub virtual_capture_card: bool,
    pub auto_record_fhd: bool,
    pub manual_ip: String,
    pub output_name: String,
    pub encoder_gpu: String,
    pub gpus: Vec<GpuRow>,
    pub encoder_warning: Option<String>,
    pub auto_start_sender: bool,
    pub webcam_overlay: bool,
    pub webcam_device: String,
    pub webcams: Vec<String>,
    pub webcam_available: bool,
    pub webcam_name: Option<String>,
    pub webcam_active: bool,
    pub remote_webcam_active: bool,
    pub remote_webcam_name: Option<String>,
    pub webcam_mic_enabled: bool,
    pub audio_send_mode: String,
    pub audio_app_exe: String,
    pub audio_app_label: String,
    pub audio_apps: Vec<AudioAppRow>,
    pub audio_send_active: bool,
    pub audio_send_summary: String,
    pub remote_audio_active: bool,
    pub remote_audio_status: Option<String>,
    pub record_path: String,

    // capabilities
    pub displays: Vec<DisplayRow>,
    pub intel_igpu_only: bool,


    // sender
    pub sender_active: bool,
    pub sender_busy: bool,
    pub sender_port: u16,
    pub paired_count: u32,
    pub last_paired_client: String,
    pub display_summary: String,
    pub pipeline_summary: String,
    #[allow(dead_code)]
    pub sender_live_detail: String,

    // receiver
    pub hosts: Vec<HostRow>,
    pub selected_host_key: String,
    pub receiver_active: bool,
    pub receiver_busy: bool,
    pub receiver_connected: bool,
    pub receiver_status_detail: String,
    #[allow(dead_code)]
    pub direct_mode_active: bool,
    #[allow(dead_code)]
    pub direct_udp_active: bool,
    #[allow(dead_code)]
    pub remote_sender_state: Option<serde_json::Value>,
    #[allow(dead_code)]
    pub remote_input_pad: bool,
    pub vcam_active: bool,
    pub vcam_text: String,

    // recording
    pub rec_active: bool,
    pub rec_stopping: bool,
    pub rec: RecView,
    pub last_record_summary: Option<String>,
    pub record_free_gb: Option<f64>,
    pub record_low_disk: bool,
}

#[derive(Clone)]
#[allow(dead_code)]
pub(crate) enum UiAction {
    SetMode(TabMode),
    DownloadUpdate,
    DismissError,
    ReportIssue,
    DismissReportNotice,
    LogIpCopied(String),

    StartSender,
    StopSender,
    ToggleAutoStartSender(bool),
    SetOutputDisplay(String),
    SetEncoderGpu(String),
    ToggleWebcamOverlay(bool),
    SetWebcamDevice(String),
    SetAudioSendMode(String),
    SelectAudioApp { exe: String, label: String },
    RefreshAudioApps,
    ToggleWebcamMic(bool),
    OpenProfile(u8),
    InstallFirewall,

    ScanNetwork,
    SelectHost(String),
    ProbeManualIp(String),
    StartReceiver,
    StopReceiver,

    SetCodec(String),
    SetHardwareDecode(bool),
    SetVirtualCaptureCard(bool),

    ToggleAutoRecord(bool),
    StartRecorder,
    StopRecorder,
    SetRecordPath(String),
    PickRecordFolder,
    OpenRecordFolder,

    RegisterVcam,
    #[allow(dead_code)]
    DirectRequestKeyframe,
    #[allow(dead_code)]
    DirectSetTransport(bool),
    #[allow(dead_code)]
    DirectRemoteConfig(serde_json::Value),
    #[allow(dead_code)]
    DirectRemoteInput(direct::RemoteInputEvent),
    #[allow(dead_code)]
    DirectRemoteInputs(Vec<direct::RemoteInputEvent>),
    #[allow(dead_code)]
    ToggleRemoteInputPad(bool),
}

impl LanStreamApp {
    /// One UI heartbeat: absorb background events, poll telemetry, run automation.
    /// Returns `true` when the front-end should close.
    pub(crate) fn tick(&mut self) -> bool {
        self.drain_events();
        #[cfg(feature = "receiver")]
        {
            if self.direct_active {
                // 1. Auto-retarget all 3 channels (Video + Audio + Webcam) if sender IP/port changes.
                if !self.direct_host_id.is_empty() {
                    if let Some(h) = self
                        .discovered_hosts
                        .iter()
                        .find(|h| h.host_id == self.direct_host_id && h.direct_port != 0)
                        .cloned()
                    {
                        if h.ip != self.remote_host_ip || h.direct_port != self.direct_port {
                            let new_ip = h.ip.clone();
                            let new_port = h.direct_port;
                            let saved_id = self.direct_host_id.clone();
                            self.push_log(format!(
                                "Máy 1 đổi địa chỉ -> {new_ip}:{new_port}; tự đồng bộ lại cả 3 kênh (Video/Audio/Webcam)."
                            ));
                            self.remote_host_ip = new_ip.clone();
                            self.selected_host_key = format!("{}:{}", h.ip, h.stream_port);
                            let (w, ht) = resolution_dims(&self.settings.resolution);
                            if self.start_direct_receiver(new_ip.clone(), new_port).is_ok() {
                                self.direct_active = true;
                                self.direct_host_id = saved_id;
                                self.direct_port = new_port;
                            }
                            self.stop_receiver_audio();
                            self.start_receiver_audio(new_ip.clone());
                            self.stop_webcam_feed();
                            if self.settings.webcam_overlay {
                                self.start_remote_webcam_feed(new_ip, w, ht);
                            }
                        }
                    }
                }
                // 2. Self-heal missing side channels (Audio 48210 & Webcam 48197).
                if !self.remote_host_ip.is_empty() {
                    let ip = self.remote_host_ip.clone();
                    if self.audio_client.is_none() {
                        self.start_receiver_audio(ip.clone());
                    }
                    if self.settings.webcam_overlay && self.webcam_feed.is_none() {
                        let (w, ht) = resolution_dims(&self.settings.resolution);
                        self.start_remote_webcam_feed(ip, w, ht);
                    }
                }
                // 3. Reflect live connection, transport mode (UDP+FEC vs TCP), RTT, and FEC recoveries.
                let (conn, udp_on, rtt_ms, fec_rec) = self
                    .direct_client
                    .as_ref()
                    .map(|c| (c.is_connected(), c.is_udp_active(), c.rtt_ms(), c.fec_recovered()))
                    .unwrap_or((false, false, 0, 0));
                self.receiver_connected = conn;
                let ip = &self.remote_host_ip;
                let port = self.direct_port;
                self.receiver_status_detail = if conn {
                    let mode = if udp_on { "UDP+FEC" } else { "TCP" };
                    if fec_rec > 0 {
                        format!("Đang thu trực tiếp ({mode} · {rtt_ms} ms · FEC {fec_rec}) · {ip}:{port}")
                    } else {
                        format!("Đang thu trực tiếp ({mode} · {rtt_ms} ms) · {ip}:{port}")
                    }
                } else {
                    format!("Đang chờ Máy 1 kết nối lại · {ip}:{port}")
                };
                if self.settings.auto_record_fhd
                    && conn
                    && self.vcam_telemetry.active
                    && self.recorder_session.is_none()
                    && !self.recorder_stopping
                {
                    self.start_recorder();
                }
            }
            self.tick_recorder_watchdog();
            if self.settings.mode == TabMode::Receiver {
                if let Some(ref reader) = self.shm_reader {
                    self.vcam_telemetry = reader.peek_telemetry();
                    self.received_rate.sample(
                        self.vcam_telemetry.active,
                        self.vcam_telemetry.seq,
                        lanstream_shm::now_tick_ms(),
                    );
                }
            }
        }
        let now_ms = now_epoch_ms();
        #[cfg(feature = "receiver")]
        if !self.smoke_mode && (self.settings.mode == TabMode::Receiver || std::env::var_os("TP_FARM_MAILBOX").is_some()) && now_ms.saturating_sub(self.health_tick)>=500 {
            self.health_tick=now_ms;
        if let Some(dir) = std::env::var_os("TP_FARM_MAILBOX") {
            farm_background::prepare("LANStream [P");
            let path = std::path::PathBuf::from(dir).join(format!("{}.json", std::process::id()));
            if let Ok(raw) = std::fs::read(&path) {
                if let Ok(cmd) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    let op = cmd["op"].as_str().unwrap_or_default();
                    let v=&cmd["value"];
                    let text=v.as_str().unwrap_or_default();
                    let idle=!self.receiver_busy && self.receiver_session.is_none() && !self.direct_active;
                    let action=match op{
                        "scan"=>Some(UiAction::ScanNetwork),
                        "probe" if text.parse::<std::net::Ipv4Addr>().is_ok()=>Some(UiAction::ProbeManualIp(text.into())),
                        "codec" if idle && matches!(text,"auto"|"H.264"|"HEVC")=>Some(UiAction::SetCodec(text.into())),
                        "decode" if idle=>Some(UiAction::SetHardwareDecode(v==true)),
                        "capture" if idle=>Some(UiAction::SetVirtualCaptureCard(v==true)),
                        "auto_record"=>Some(UiAction::ToggleAutoRecord(v==true)),
                        "record_path" if std::path::Path::new(text).is_dir()=>Some(UiAction::SetRecordPath(text.into())),
                        _=>None,
                    };
                    let ok = if let Some(action)=action{self.apply_action(action);true}else{match op {
                        "source" if !self.receiver_busy => {
                            let id=cmd["value"].as_str().unwrap_or_default();
                            if !id.is_empty() && self.discovered_hosts.iter().any(|h|h.host_id==id) {
                                self.stop_receiver();
                                self.resume_host=Some(id.to_owned());
                                true
                            } else { false }
                        },
                        "disconnect" => { self.resume_host=None; self.stop_receiver(); true },
                        "record" if self.receiver_connected => { self.start_recorder(); true },
                        "finish_record" => { self.stop_recorder(); true },
                        "idr" => {
                            if let Some(ref c) = self.direct_client {
                                c.request_keyframe();
                                true
                            } else {
                                false
                            }
                        }
                        "transport" if matches!(text, "udp" | "tcp") => {
                            if let Some(ref c) = self.direct_client {
                                c.set_transport_mode(text == "udp");
                                true
                            } else {
                                false
                            }
                        }
                        "remote_config" if v.is_object() => {
                            if let Some(ref c) = self.direct_client {
                                c.send_remote_config(v.clone());
                                true
                            } else {
                                false
                            }
                        }
                        "remote_input" if v.is_object() => {
                            if let Some(ref c) = self.direct_client {
                                let evs = direct::RemoteInputEvent::from_json(v);
                                if !evs.is_empty() {
                                    c.send_inputs(&evs);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        }
                        _ => false,
                    }};
                    let reply = serde_json::json!({"id":cmd["id"],"ok":ok});
                    let tmp = path.with_extension("tmp");
                    if std::fs::write(&tmp,reply.to_string()).is_ok() {
                        let _ = std::fs::rename(tmp,path.with_extension("ack"));
                    }
                }
                let _ = std::fs::remove_file(path);
            }
        }

            if let Some(dir)=std::env::var_os("TP_FARM_MAILBOX"){
                let out=std::path::PathBuf::from(dir).join(format!("{}.lan",std::process::id()));
                let tmp=out.with_extension("lan.tmp");
                let cfg=&self.settings;
                let state=serde_json::json!({
                    "codec":cfg.video_codec,"decode":cfg.gpu_hardware_decode,"capture":cfg.virtual_capture_card,
                    "auto_record":cfg.auto_record_fhd,"record_path":cfg.record_path,"error":self.banner_error,
                    "sender":false,"sending":false,"webcam":cfg.webcam_overlay,
                    "webcam_mic":cfg.webcam_mic_enabled,"camera":cfg.webcam_device,"cameras":self.webcams,
                    "display":cfg.output_name,"encoder":cfg.encoder_gpu,"sound_mode":cfg.audio_send_mode,
                    "displays":self.caps.hw.displays.iter().map(|d|d.device_name.clone()).collect::<Vec<_>>(),
                    "gpus":self.caps.hw.gpus.iter().map(|g|g.name.clone()).collect::<Vec<_>>(),
                    "apps":Vec::<String>::new(),
                    "audio_app":cfg.audio_app_exe,"busy":self.receiver_busy
                });
                if std::fs::write(&tmp,state.to_string()).is_ok(){let _=std::fs::rename(tmp,out);}
            }
            let t=&self.vcam_telemetry;
            let (transport_mode, rtt_ms, fec_rec, nacks_sent, sender_state) =
                if let Some(ref c) = self.direct_client {
                    (
                        if c.is_udp_active() { "udp-fec" } else { "tcp" },
                        c.rtt_ms(),
                        c.fec_recovered(),
                        c.nacks_sent(),
                        c.sender_state(),
                    )
                } else {
                    ("legacy", 0, 0, 0, None)
                };
            let (active_codec, active_decoder, decode_ms) =
                if let Some(ref d) = self.direct_decoder {
                    let raw_name = d.decoder_name();
                    let dec_kind = if raw_name.starts_with("d3d11va:") {
                        "d3d11va"
                    } else if raw_name.starts_with("hw:") {
                        "hw"
                    } else {
                        "sw"
                    };
                    let dms = ((d.decode_us() as f64) / 100.0).round() / 10.0;
                    (d.codec_label(), dec_kind, dms)
                } else {
                    ("", "legacy", 0.0)
                };
            quality::publish("lan",serde_json::json!({"pid":std::process::id(),"version":env!("CARGO_PKG_VERSION"),"role":"lan",
                "recording":self.recorder_session.as_ref().is_some_and(|r|r.status().recording),
                "hosts":self.discovered_hosts.iter().take(32).map(|h|serde_json::json!({"id":h.host_id,"name":h.host_name})).collect::<Vec<_>>(),
                "video":t.active,"width":t.width,"height":t.height,
                "fps":self.received_rate.measured,"audio":self.audio_client.as_ref().is_some_and(|c|c.is_connected()),
                "sourceWidth":t.source_width,"motion":t.motion,"reserveFrames":t.reserve,
                "gpuScale":t.gpu_scale,"connected":self.receiver_connected,
                "transport":transport_mode,"rttMs":rtt_ms,"fecRecovered":fec_rec,
                "nacks":nacks_sent,"decodeMs":decode_ms,
                "codec":active_codec,"decoder":active_decoder,
                "senderState":sender_state}));
        }
        if let Some(notice) = &self.report_notice {
            if notice.expires_at_ms != 0 && now_ms >= notice.expires_at_ms {
                self.report_notice = None;
            }
        }
        if now_ms.saturating_sub(self.last_status_push_ms) >= 5000 {
            self.last_status_push_ms = now_ms;
            if self.telemetry.is_some() {
                let st = self.build_telemetry_status();
                if let Some(ref tc) = self.telemetry {
                    tc.update_status(st);
                }
            }
        }
        #[cfg(feature = "sender")]
        {
            if !self.smoke_mode
                && self.settings.mode == TabMode::Sender
                && self.sender_wanted
                && self.sender_session.is_none()
                && !self.sender_busy
                && now_ms.saturating_sub(self.last_sender_retry_ms) >= 5000
            {
                self.last_sender_retry_ms = now_ms;
                self.start_sender();
            }
            if self.settings.mode == TabMode::Sender
                && now_ms.saturating_sub(self.last_webcam_scan_ms) >= 2000
            {
                self.last_webcam_scan_ms = now_ms;
                self.webcams = webcam::list_webcams();
            }
            if (self.settings.mode == TabMode::Sender || self.audio_session.is_some())
                && now_ms.saturating_sub(self.last_audio_scan_ms) >= 2000
            {
                self.last_audio_scan_ms = now_ms;
                self.audio_apps = audio_capture::list_audio_apps();
                if let Some(session) = &self.audio_session {
                    session.update_metadata();
                } else if self.sender_session.is_some()
                    && !self.sender_busy
                    && now_ms.saturating_sub(self.last_audio_retry_ms) >= 6000
                {
                    self.last_audio_retry_ms = now_ms;
                    let source = self.resolve_audio_source();
                    let _ = self.start_sender_audio(source);
                }
                if self.direct_server.is_some() {
                    self.push_sender_state();
                }
            }
            if self.sender_session.is_some() && !self.sender_busy {
                if self.settings.webcam_overlay
                    && self.webcam_server.is_none()
                    && !self.webcams.is_empty()
                    && now_ms.saturating_sub(self.last_webcam_retry_ms) >= 10_000
                {
                    self.last_webcam_retry_ms = now_ms;
                    if matches!(self.start_webcam_server(), Ok(true)) {
                        let webcam = self.selected_webcam_name();
                        if let Some(sess) = self.audio_session.as_mut() {
                            sess.set_webcam_source(webcam, true);
                        }
                    }
                }
                if now_ms.saturating_sub(self.last_mic_retry_ms) >= 10_000 {
                    self.last_mic_retry_ms = now_ms;
                    if let Some(session) = self.audio_session.as_mut() {
                        session.try_attach_mic_silently();
                    }
                }
            }
            if !self.smoke_mode && !profile::is_scoped() {
                let manual_now = crate::tray::take_update_now_request();
                if manual_now
                    || now_ms.saturating_sub(self.last_update_check_ms) >= UPDATE_RECHECK_MS
                {
                    self.last_update_check_ms = now_ms;
                    if std::env::var("TP_ALLOW_GITHUB_CHECK").as_deref() != Ok("0") {
                        self.spawn_update_check(manual_now);
                    }
                }
            }
        }
        let done = self.handle_automation() || self.exit_requested;
        #[cfg(feature = "sender")]
        {
            return done || crate::tray::quit_requested();
        }
        #[cfg(not(feature = "sender"))]
        {
            done
        }
    }

    pub(crate) fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        #[cfg(feature = "receiver")]
        {
            self.stop_recorder_blocking();
            self.stop_direct_receiver();
            self.stop_webcam_feed();
            self.stop_receiver_audio();
            if let Some(sess) = self.receiver_session.take() {
                sess.stop();
            }
        }
        #[cfg(feature = "sender")]
        {
            self.stop_direct_stream();
            self.stop_webcam_server();
            self.stop_sender_audio();
            if let Some(sess) = self.sender_session.take() {
                sess.stop();
            }
        }
        if let Ok(mut guard) = self.scanner.lock() {
            if let Some(sc) = guard.take() {
                sc.stop();
            }
        }
        if !self.smoke_mode {
            save_settings(&self.settings);
        }
    }

    pub(crate) fn view_model(&mut self) -> ViewModel {
        #[cfg(feature = "receiver")]
        {
            self.sync_discovered_hosts();
            if self.settings.mode==TabMode::Receiver && !self.receiver_busy && self.receiver_session.is_none() && !self.direct_active {
                if let Some(id)=self.resume_host.as_ref() {
                    if let Some(h)=self.discovered_hosts.iter().find(|h|h.host_id==*id){
                        self.selected_host_key=format!("{}:{}",h.ip,h.stream_port);
                        self.start_receiver();
                    }
                }
            }
        }
        // Slot 0 is the legacy no-argument launch and behaves as profile P1.
        let slot = profile::active_slot().max(1);
        #[cfg(feature = "receiver")]
        let is_recording_now = self
            .recorder_session
            .as_ref()
            .map(|r| r.status().recording)
            .unwrap_or(false);
        #[cfg(not(feature = "receiver"))]
        let is_recording_now = false;
        let (top_status, top_tone) = if self.sender_session.is_some() {
            ("Đang gửi", Tone::Ok)
        } else if self.receiver_connected && is_recording_now {
            ("Đang thu · Ghi", Tone::Ok)
        } else if self.receiver_connected {
            ("Đang thu", Tone::Ok)
        } else if self.sender_busy || self.receiver_busy {
            ("Đang xử lý", Tone::Warn)
        } else {
            ("Sẵn sàng", Tone::Neutral)
        };

        let update = match &self.update_state {
            UpdateUiState::Idle => UpdateView::Idle,
            UpdateUiState::Checking { manual } => UpdateView::Checking(*manual),
            UpdateUiState::UpToDate => UpdateView::UpToDate,
            UpdateUiState::Available(info) => UpdateView::Available(
                info.version.trim_start_matches(['v', 'V']).to_owned(),
            ),
            UpdateUiState::Downloading { version, percent } => {
                UpdateView::Downloading(version.clone(), *percent)
            }
            UpdateUiState::Applying => UpdateView::Applying,
        };

        let primary_display = self
            .caps
            .hw
            .displays
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| self.caps.hw.displays.first());
        let display_summary = primary_display
            .map(|d| format!("{}×{} · {} Hz", d.width, d.height, d.refresh_hz))
            .unwrap_or_else(|| format!("{} Hz", self.caps.hw.max_refresh_hz));
        let refresh_hz = primary_display
            .map(|d| d.refresh_hz)
            .unwrap_or(self.caps.hw.max_refresh_hz);
        #[cfg(feature = "sender")]
        let (gpu_tile, pipeline_summary, encoder_warning) = {
        let cap_method =
            engine::resolve_capture_method("auto", self.caps.win_build).to_ascii_uppercase();
        let target_display = self.sender_target_display();
        match engine::resolve_encoder_for_output(
            &self.caps.hw.gpus,
            &self.settings.encoder_gpu,
            &target_display,
        ) {
            Ok((backend, adapter)) => {
                let label = if backend == "auto" {
                    let auto_backend =
                        engine::resolve_encoder_method("auto", self.caps.hw.has_nvidia);
                    if auto_backend == "nvenc" {
                        "NVENC P1".to_owned()
                    } else {
                        "Auto HW".to_owned()
                    }
                } else if backend == "nvenc" {
                    "NVENC P1".to_owned()
                } else {
                    engine::encoder_backend_label(&backend).to_owned()
                };
                let gpu_name = if adapter.is_empty() {
                    self.caps.hw.primary_gpu.clone()
                } else {
                    adapter
                };
                (gpu_name, format!("{cap_method} · {label}"), None)
            }
            Err(e) => {
                let warn = if e.contains("chưa xuất màn hình") {
                    format!(
                        "{} đang không xuất màn hình — không thể thu/mã hoá trên GPU này. Cắm màn hình vào GPU đó hoặc chọn GPU khác / Tự động.",
                        self.settings.encoder_gpu.trim()
                    )
                } else {
                    e
                };
                (
                    if self.settings.encoder_gpu.trim().is_empty() {
                        self.caps.hw.primary_gpu.clone()
                    } else {
                        self.settings.encoder_gpu.clone()
                    },
                    format!("{cap_method} · GPU không khả dụng"),
                    Some(warn),
                )
            }
        }
        };
        #[cfg(not(feature = "sender"))]
        let (gpu_tile, pipeline_summary, encoder_warning) =
            (self.caps.hw.primary_gpu.clone(), String::new(), None::<String>);
        let gpus: Vec<GpuRow> = self
            .caps
            .hw
            .gpus
            .iter()
            .map(|g| GpuRow {
                name: g.name.clone(),
                backend_label: engine::encoder_backend_for_vendor(g.vendor_id)
                    .map(engine::encoder_backend_label)
                    .unwrap_or("Không hỗ trợ")
                    .to_owned(),
                has_output: !g.outputs.is_empty(),
            })
            .collect();
        let webcam_name = self
            .webcam_server
            .as_ref()
            .and_then(|s| s.camera_name())
            .or_else(|| {
                let sel = self.settings.webcam_device.trim();
                if !sel.is_empty() {
                    if let Some(found) = self
                        .webcams
                        .iter()
                        .find(|c| c.eq_ignore_ascii_case(sel))
                    {
                        return Some(found.clone());
                    }
                }
                self.webcams.first().cloned()
            });
        let remote_webcam_name = self.webcam_feed.as_ref().and_then(|f| f.camera_name());
        let remote_webcam_active = self
            .webcam_feed
            .as_ref()
            .map(|f| f.is_connected())
            .unwrap_or(false);
        #[cfg(feature = "sender")]
        let (audio_rows, audio_send_summary) = {
        let mut audio_rows: Vec<AudioAppRow> = Vec::new();
        for app in &self.audio_apps {
            if audio_rows
                .iter()
                .any(|r| r.exe.eq_ignore_ascii_case(&app.exe))
            {
                continue;
            }
            audio_rows.push(AudioAppRow {
                pid: app.pid,
                exe: app.exe.clone(),
                label: if app.label.trim().is_empty() {
                    app.exe.clone()
                } else {
                    app.label.clone()
                },
            });
        }
        let selected_audio_exe = self.settings.audio_app_exe.trim();
        if !selected_audio_exe.is_empty()
            && !audio_rows
                .iter()
                .any(|r| r.exe.eq_ignore_ascii_case(selected_audio_exe))
        {
            audio_rows.insert(
                0,
                AudioAppRow {
                    pid: 0,
                    exe: selected_audio_exe.to_owned(),
                    label: if self.settings.audio_app_label.trim().is_empty() {
                        selected_audio_exe.to_owned()
                    } else {
                        self.settings.audio_app_label.clone()
                    },
                },
            );
        }
        let audio_send_summary = self
            .audio_session
            .as_ref()
            .map(|s| s.metadata())
            .unwrap_or_default();
        (audio_rows, audio_send_summary)
        };
        #[cfg(not(feature = "sender"))]
        let (audio_rows, audio_send_summary): (Vec<AudioAppRow>, String) = (Vec::new(), String::new());
        let remote_audio_status = self
            .audio_client
            .as_ref()
            .map(|c| c.metadata())
            .filter(|s| !s.is_empty());

        let hosts = self
            .discovered_hosts
            .iter()
            .map(|h| HostRow {
                key: format!("{}:{}", h.ip, h.stream_port),
                host_name: h.host_name.clone(),
                gpu_name: h.gpu_name.clone(),
                refresh_hz: h.refresh_hz,
            })
            .collect();
        #[cfg(feature = "receiver")]
        let (rec, record_free_gb, record_low_disk) = {
        let rec = self
            .recorder_session
            .as_ref()
            .map(|r| r.status())
            .map(|st| RecView {
                recording: st.recording,
                finalizing: st.finalizing,
                active_file: st.active_file,
                bytes_written: st.bytes_written,
                elapsed_secs: st.elapsed_secs,
                last_error: st.last_error,
            })
            .unwrap_or_default();
        let record_dir = self.record_dir().to_string_lossy().into_owned();
        let record_space = query_disk_space(Path::new(&record_dir));
        let record_free_gb = record_space.map(|(f, _)| f as f64 / (1024.0 * 1024.0 * 1024.0));
        let record_low_disk = record_space
            .map(|(f, t)| t > 0 && (f as f64 / (1024.0 * 1024.0 * 1024.0)) < 15.0)
            .unwrap_or(false);
        (rec, record_free_gb, record_low_disk)
        };
        #[cfg(not(feature = "receiver"))]
        let (rec, record_free_gb, record_low_disk): (RecView, Option<f64>, bool) =
            (RecView::default(), None, false);

        ViewModel {
            mode: self.settings.mode,
            slot,
            version: updater::APP_VERSION.trim_start_matches(['v', 'V']).to_owned(),
            gpu: gpu_tile,
            refresh_hz,
            firewall_ready: self.caps.firewall_ready,
            vcam_ready: self.caps.vcam_ready,
            primary_ip: self.caps.nics.first().map(|n| n.address.to_string()),
            nic_label: self
                .caps
                .nics
                .first()
                .map(|n| n.kind.label_vi().to_owned())
                .unwrap_or_else(|| "Không có mạng LAN".to_owned()),
            top_status,
            top_tone,
            banner_error: self.banner_error.clone(),
            host_issue: self.host_issue.clone(),
            report_inflight: self.report_inflight,
            report_notice: self
                .report_notice
                .as_ref()
                .map(|n| (n.tone, n.text.clone())),
            logs: self.logs.clone(),
            update,

            video_codec: self.settings.video_codec.clone(),
            gpu_hardware_decode: self.settings.gpu_hardware_decode,
            virtual_capture_card: self.settings.virtual_capture_card,
            auto_record_fhd: self.settings.auto_record_fhd,
            manual_ip: self.settings.manual_ip.clone(),
            output_name: self.settings.output_name.clone(),
            encoder_gpu: self.settings.encoder_gpu.clone(),
            gpus,
            encoder_warning,
            auto_start_sender: self.settings.auto_start_sender,
            webcam_overlay: self.settings.webcam_overlay,
            webcam_device: self.settings.webcam_device.clone(),
            webcams: self.webcams.clone(),
            webcam_available: !self.webcams.is_empty() || self.webcam_server.is_some(),
            webcam_name,
            webcam_active: self.webcam_server.is_some(),
            remote_webcam_active,
            remote_webcam_name: remote_webcam_name.clone(),
            webcam_mic_enabled: self.settings.webcam_mic_enabled,
            audio_send_mode: self.settings.audio_send_mode.clone(),
            audio_app_exe: self.settings.audio_app_exe.clone(),
            audio_app_label: self.settings.audio_app_label.clone(),
            audio_apps: audio_rows,
            audio_send_active: {
                #[cfg(feature = "sender")]
                { self.audio_session.is_some() }
                #[cfg(not(feature = "sender"))]
                { false }
            },
            audio_send_summary,
            remote_audio_active: self
                .audio_client
                .as_ref()
                .map(|c| c.is_connected())
                .unwrap_or(false),
            remote_audio_status,
            record_path: self.settings.record_path.clone(),
            displays: self
                .caps
                .hw
                .displays
                .iter()
                .map(|d| DisplayRow {
                    device_name: d.device_name.clone(),
                    label: d.label.clone(),
                    width: d.width,
                    height: d.height,
                    refresh_hz: d.refresh_hz,
                })
                .collect(),
            intel_igpu_only: is_intel_igpu_only(&self.caps.hw),

            sender_active: self.sender_session.is_some(),
            sender_busy: self.sender_busy,
            sender_port: self.sender_port,
            paired_count: self.paired_count,
            last_paired_client: self.last_paired_client.clone(),
            display_summary,
            pipeline_summary,
            sender_live_detail: {
                #[cfg(feature = "sender")]
                {
                    if let (Some(ref enc), Some(ref srv)) = (&self.direct_encoder, &self.direct_server) {
                        let mbps = (enc.current_bitrate_kbps() + 500) / 1000;
                        let total = srv.active_clients();
                        let udp = srv.udp_clients();
                        let clients = if total == 0 {
                            "Đang chờ máy nhận".to_owned()
                        } else if udp > 0 {
                            format!("{total} máy nhận (UDP+FEC)")
                        } else {
                            format!("{total} máy nhận (TCP)")
                        };
                        let fps_str = if enc.measured_fps() > 0.0 {
                            format!("{:.1} fps", enc.measured_fps())
                        } else {
                            format!("{} fps", enc.fps())
                        };
                        format!(
                            "{}×{} · {} · {} · {} Mbps · {}",
                            enc.width(),
                            enc.height(),
                            fps_str,
                            enc.codec_label(),
                            mbps,
                            clients
                        )
                    } else {
                        String::new()
                    }
                }
                #[cfg(not(feature = "sender"))]
                {
                    String::new()
                }
            },
            hosts,
            selected_host_key: self.selected_host_key.clone(),
            receiver_active: self.receiver_session.is_some() || self.direct_active,
            receiver_busy: self.receiver_busy,
            receiver_connected: self.receiver_connected,
            receiver_status_detail: self.receiver_status_detail.clone(),
            direct_mode_active: self.direct_active,
            direct_udp_active: {
                #[cfg(feature = "receiver")]
                {
                    self.direct_client
                        .as_ref()
                        .is_some_and(|c| c.is_udp_active())
                }
                #[cfg(not(feature = "receiver"))]
                {
                    false
                }
            },
            remote_sender_state: {
                #[cfg(feature = "receiver")]
                {
                    self.direct_client
                        .as_ref()
                        .and_then(|c| c.sender_state())
                }
                #[cfg(not(feature = "receiver"))]
                {
                    None
                }
            },
            remote_input_pad: self.remote_input_pad,
            vcam_active: self.vcam_telemetry.active,
            vcam_text: if self.vcam_telemetry.active {
                format!(
                    "{}{}×{} · {}",
                    if self.vcam_telemetry.source_width == 2560 { "2K → " } else { "" },
                    self.vcam_telemetry.width,
                    self.vcam_telemetry.height,
                    self.received_rate.measured
                        .map(|fps| format!("{fps:.1} FPS"))
                        .unwrap_or_else(|| "Đang đo".to_owned())
                )
            } else {
                "Chờ tín hiệu".to_owned()
            },
            rec_active: {
                #[cfg(feature = "receiver")]
                { self.recorder_session.is_some() }
                #[cfg(not(feature = "receiver"))]
                { false }
            },
            rec_stopping: {
                #[cfg(feature = "receiver")]
                { self.recorder_stopping }
                #[cfg(not(feature = "receiver"))]
                { false }
            },
            rec,
            last_record_summary: self.last_record_summary.clone(),
            record_free_gb,
            record_low_disk,
        }
    }

    pub(crate) fn apply_action(&mut self, action: UiAction) {
        match action {
            UiAction::SetMode(mode) => {
                #[cfg(all(feature = "sender", feature = "receiver"))]
                if self.settings.mode != mode {
                    self.settings.mode = mode;
                    self.banner_error = None;
                    if matches!(mode, TabMode::Receiver) {
                        self.ensure_scanner_started();
                    }
                    save_settings(&self.settings);
                }
                #[cfg(not(all(feature = "sender", feature = "receiver")))]
                let _ = mode;
            }
            #[cfg(feature = "sender")]
            UiAction::DownloadUpdate => {
                if let UpdateUiState::Available(info) = self.update_state.clone() {
                    self.start_update_download(info);
                }
            }
            UiAction::DismissError => self.banner_error = None,
            UiAction::ReportIssue => self.start_report(),
            UiAction::DismissReportNotice => self.report_notice = None,
            UiAction::LogIpCopied(ip) => {
                self.push_log(format!("Đã sao chép địa chỉ IP LAN: {ip}"))
            }

            #[cfg(feature = "sender")]
            UiAction::StartSender => self.start_sender(),
            #[cfg(feature = "sender")]
            UiAction::StopSender => self.stop_sender(),
            #[cfg(feature = "sender")]
            UiAction::ToggleAutoStartSender(v) => {
                let _ = v;
                self.settings.auto_start_sender = true;
                save_settings(&self.settings);
            }
            #[cfg(feature = "sender")]
            UiAction::SetOutputDisplay(name) => {
                self.settings.output_name = name;
                save_settings(&self.settings);
            }
            #[cfg(feature = "sender")]
            UiAction::SetEncoderGpu(name) => {
                if self.sender_session.is_none() && !self.sender_busy {
                    let name = name.trim().to_owned();
                    if self.settings.encoder_gpu != name {
                        self.settings.encoder_gpu = name;
                        save_settings(&self.settings);
                    }
                }
            }
            UiAction::ToggleWebcamOverlay(v) => {
                #[cfg(feature = "sender")]
                if self.settings.mode == TabMode::Sender {
                    // Mandatory on Máy 1: always force it back ON.
                    let _ = v;
                    self.settings.webcam_overlay = true;
                    save_settings(&self.settings);
                    if self.sender_session.is_some() && self.webcam_server.is_none() {
                        if let Err(e) = self.start_webcam_server() {
                            self.push_log(format!("Bỏ qua webcam Máy 1: {e}"));
                        }
                    }
                }
                #[cfg(feature = "receiver")]
                if self.settings.mode == TabMode::Receiver {
                    self.settings.webcam_overlay = v;
                    save_settings(&self.settings);
                    if self.settings.webcam_overlay {
                        if (self.receiver_session.is_some() || self.direct_active) && self.webcam_feed.is_none() {
                            let ip = if !self.remote_host_ip.is_empty() {
                                self.remote_host_ip.clone()
                            } else {
                                self.selected_host()
                                    .map(|h| h.ip)
                                    .unwrap_or_else(|| {
                                        self.settings
                                            .manual_ip
                                            .trim()
                                            .split(':')
                                            .next()
                                            .unwrap_or("")
                                            .to_owned()
                                    })
                            };
                            let (width, height) =
                                resolution_dims(&self.settings.resolution);
                            self.start_remote_webcam_feed(ip, width, height);
                        }
                    } else if let Some(mut feed) = self.webcam_feed.take() {
                        feed.stop();
                    }
                }
            }
            #[cfg(feature = "sender")]
            UiAction::SetWebcamDevice(name) => {
                let name = name.trim().to_owned();
                if self.settings.webcam_device != name {
                    self.settings.webcam_device = name;
                    save_settings(&self.settings);
                    if self.sender_session.is_some() {
                        self.stop_webcam_server();
                        if let Err(e) = self.start_webcam_server() {
                            self.push_log(format!("Bỏ qua webcam Máy 1: {e}"));
                        }
                    }
                    if self.audio_session.is_some() {
                        let webcam = self.selected_webcam_name();
                        let mic_enabled = self.settings.webcam_mic_enabled;
                        if let Some(sess) = self.audio_session.as_mut() {
                            sess.set_webcam_source(webcam, mic_enabled);
                        }
                    }
                }
            }
            #[cfg(feature = "sender")]
            UiAction::SetAudioSendMode(mode) => {
                if !self.sender_busy {
                    let mode = if mode == "app" { "app" } else { "system" };
                    if self.settings.audio_send_mode != mode {
                        self.settings.audio_send_mode = mode.to_owned();
                        self.apply_audio_selection();
                    }
                }
            }
            #[cfg(feature = "sender")]
            UiAction::SelectAudioApp { exe, label } => {
                if !self.sender_busy {
                    self.settings.audio_app_exe = exe.trim().to_owned();
                    self.settings.audio_app_label = label.trim().to_owned();
                    self.settings.audio_send_mode = "app".to_owned();
                    self.apply_audio_selection();
                }
            }
            #[cfg(feature = "sender")]
            UiAction::RefreshAudioApps => {
                self.audio_apps = audio_capture::list_audio_apps();
                self.last_audio_scan_ms = now_epoch_ms();
                self.push_log(format!(
                    "Đã quét lại danh sách phần mềm ({} app).",
                    self.audio_apps.len()
                ));
            }
            UiAction::ToggleWebcamMic(v) => {
                #[cfg(feature = "sender")]
                if self.settings.mode == TabMode::Sender {
                    // Mandatory on Máy 1: capture stays ON; receivers may mute inclusion only.
                    let _ = v;
                    self.settings.webcam_mic_enabled = true;
                    save_settings(&self.settings);
                    if let Some(sess) = self.audio_session.as_mut() {
                        sess.set_webcam_mic_enabled(true);
                    }
                }
                #[cfg(feature = "receiver")]
                if self.settings.mode == TabMode::Receiver {
                    self.settings.webcam_mic_enabled = v;
                    save_settings(&self.settings);
                    if let Some(client) = &self.audio_client {
                        client.set_webcam_mic(v);
                    }
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::OpenProfile(slot) => self.open_profile(slot),
            UiAction::InstallFirewall => self.spawn_install_firewall(false),

            #[cfg(feature = "receiver")]
            UiAction::ScanNetwork => {
                self.ensure_scanner_started();
                if let Ok(guard) = self.scanner.lock() {
                    if let Some(ref sc) = *guard {
                        sc.scan_now();
                    }
                }
                self.push_log("Đang quét mạng LAN...".to_owned());
            }
            #[cfg(feature = "receiver")]
            UiAction::SelectHost(key) => {
                self.resume_host=None;
                self.selected_host_key = key;
            },
            #[cfg(feature = "receiver")]
            UiAction::ProbeManualIp(ip) => {
                self.resume_host=None;
                self.settings.manual_ip = ip.trim().to_owned();
                self.probe_manual_ip_async();
            }
            #[cfg(feature = "receiver")]
            UiAction::StartReceiver => self.start_receiver(),
            #[cfg(feature = "receiver")]
            UiAction::StopReceiver => {
                if self.receiver_session.is_some() || self.direct_active {
                    self.stop_receiver();
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::SetCodec(v) => {
                self.settings.video_codec = v;
                save_settings(&self.settings);
            }
            #[cfg(feature = "receiver")]
            UiAction::SetHardwareDecode(v) => {
                self.settings.gpu_hardware_decode = v;
                save_settings(&self.settings);
            }
            #[cfg(feature = "receiver")]
            UiAction::SetVirtualCaptureCard(v) => {
                self.settings.virtual_capture_card = v;
                save_settings(&self.settings);
            }

            #[cfg(feature = "receiver")]
            UiAction::ToggleAutoRecord(v) => {
                self.settings.auto_record_fhd = v;
                save_settings(&self.settings);
            }
            #[cfg(feature = "receiver")]
            UiAction::StartRecorder => self.start_recorder(),
            #[cfg(feature = "receiver")]
            UiAction::StopRecorder => {
                if self.recorder_session.is_some() {
                    self.stop_recorder();
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::SetRecordPath(path) => {
                let path = path.trim().to_owned();
                if !path.is_empty() {
                    self.settings.record_path = path;
                    save_settings(&self.settings);
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::PickRecordFolder => {
                let initial = self.record_dir();
                if let Some(chosen) =
                    pick_folder_dialog("Chọn thư mục lưu video MP4", Some(&initial))
                {
                    self.settings.record_path = chosen.to_string_lossy().into_owned();
                    save_settings(&self.settings);
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::OpenRecordFolder => {
                let folder = self.record_dir().to_string_lossy().into_owned();
                self.open_folder_in_explorer(&folder);
            }

            #[cfg(feature = "receiver")]
            UiAction::RegisterVcam => self.spawn_register_vcam(false),
            #[cfg(feature = "receiver")]
            UiAction::DirectRequestKeyframe => {
                if let Some(ref c) = self.direct_client {
                    c.request_keyframe();
                    self.push_log("Đã yêu cầu Máy 1 làm mới hình (IDR).".to_owned());
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::DirectSetTransport(prefer_udp) => {
                if let Some(ref c) = self.direct_client {
                    c.set_transport_mode(prefer_udp);
                    self.push_log(format!(
                        "Chuyển kênh video trực tiếp -> {}.",
                        if prefer_udp { "UDP+FEC" } else { "TCP" }
                    ));
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::DirectRemoteConfig(cfg) => {
                if let Some(ref c) = self.direct_client {
                    c.send_remote_config(cfg);
                    self.push_log("Đã gửi cấu hình điều khiển sang Máy 1.".to_owned());
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::DirectRemoteInput(ev) => {
                if let Some(ref c) = self.direct_client {
                    c.send_input(&ev);
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::DirectRemoteInputs(evs) => {
                if let Some(ref c) = self.direct_client {
                    c.send_inputs(&evs);
                }
            }
            #[cfg(feature = "receiver")]
            UiAction::ToggleRemoteInputPad(on) => {
                self.remote_input_pad = on;
            }
            #[cfg(not(all(feature = "sender", feature = "receiver")))]
            _ => {}
        }
    }
}

impl Drop for LanStreamApp {
    fn drop(&mut self) {
        self.shutdown();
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

#[cfg(feature = "sender")]
pub fn run_sender_app() {
    run_app(TabMode::Sender);
}

#[cfg(feature = "receiver")]
pub fn run_receiver_app() {
    run_app(TabMode::Receiver);
}

fn run_app(role: TabMode) {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--farm-version")) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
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
    let mut cli = parse_cli();
    // Each build is a single-role app: never start in (or switch to) the other role.
    cli.mode_override = Some(role);
    // Legacy `--set-mic-name` / `--restore-mic-name` / `--mic-render` switches are accepted
    // and ignored: the Voicemeeter / VB-Cable microphone bridge no longer exists in LANStream.
    if cli.send_diag_test {
        let caps = SystemSnapshot::collect();
        let vcam_tel = lanstream_shm::peek_default_video_telemetry();
        let role = if caps.hw.has_nvidia {
            TabMode::Sender
        } else {
            TabMode::Receiver
        };
        let status = build_snapshot_from(
            &caps,
            role,
            &vcam_tel,
            telemetry::detect_external_host_issue(),
            None,
        );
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

    ui_gpui::run(&title, cli);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_settings_normalize_fps_and_migrate_legacy_defaults_to_60mbps_900p() {
        // Hold the same lock as profile.rs tests that temporarily switch the profile slot.
        let _slot_guard = crate::profile::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let legacy_json = r#"{"mode":"receiver","resolution":"1280x720","fps":30,"bitrate_mbps":500,"migrated_900p60_default":true}"#;
        let mut legacy_cfg: AppSettings = serde_json::from_str(legacy_json).expect("legacy json parses");
        assert!(!legacy_cfg.migrated_60mbps_default);
        assert!(normalize_loaded_settings(&mut legacy_cfg));
        assert_eq!(legacy_cfg.resolution, "1600x900");
        // 30 FPS remains valid (FHD 1080p30 fallback for weaker hardware).
        assert_eq!(legacy_cfg.fps, 30);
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
        // 30 FPS is now a first-class option for weaker hardware and must be preserved.
        assert_eq!(cfg_keep.fps, 30);
        assert_eq!(cfg_keep.bitrate_mbps, 45);
        assert_eq!(cfg_keep.audio_device, "vcam");
        // The mic-bridge gain is dormant: every profile is pinned to the vcam PCM route.
        assert_eq!(cfg_keep.mic_gain_pct, 100);

        // Invalid FPS values still normalize to 60; explicit 30 and 60 are kept.
        let mut cfg_bad_fps: AppSettings = serde_json::from_str(
            r#"{"mode":"receiver","resolution":"1920x1080","fps":24,"bitrate_mbps":60,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#,
        )
        .unwrap();
        assert!(normalize_loaded_settings(&mut cfg_bad_fps));
        assert_eq!(cfg_bad_fps.fps, 60);
        cfg_bad_fps.fps = 30;
        assert!(!normalize_loaded_settings(&mut cfg_bad_fps));
        assert_eq!(cfg_bad_fps.fps, 30);

        let unmigrated_mic = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true}"#;
        let mut cfg_mic: AppSettings = serde_json::from_str(unmigrated_mic).unwrap();
        assert!(!cfg_mic.migrated_mic_mode);
        assert!(normalize_loaded_settings(&mut cfg_mic));
        assert_eq!(cfg_mic.audio_device, "vcam");
        assert_eq!(cfg_mic.mic_gain_pct, 100);
        assert!(cfg_mic.migrated_mic_mode);

        let already_ok = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"video_codec":"HEVC","gpu_hardware_decode":true,"audio_device":"vcam","mic_gain_pct":100,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_hevc_gpu_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_clean: AppSettings = serde_json::from_str(already_ok).unwrap();
        assert!(!normalize_loaded_settings(&mut cfg_clean));
        assert_eq!(cfg_clean.audio_device, "vcam");

        // Legacy Voicemeeter / VB-Cable routes in old settings files must be forced back to vcam.
        for legacy_route in [
            "mic_auto",
            "default",
            "CABLE Input (VB-Audio Virtual Cable)",
            "Voicemeeter VAIO3 Input (VB-Audio Voicemeeter VAIO)",
            "",
        ] {
            let json = format!(
                r#"{{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"audio_device":"{legacy_route}","mic_gain_pct":100,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}}"#
            );
            let mut cfg_legacy: AppSettings = serde_json::from_str(&json).unwrap();
            assert!(normalize_loaded_settings(&mut cfg_legacy));
            assert_eq!(cfg_legacy.audio_device, "vcam");
        }

        let igpu_hw = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"gpu_hardware_decode":true,"audio_device":"vcam","mic_gain_pct":100,"migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_igpu: AppSettings = serde_json::from_str(igpu_hw).unwrap();
        assert!(!cfg_igpu.migrated_sw_decode_igpu);
        assert!(normalize_loaded_settings_for_gpu(&mut cfg_igpu, true));
        assert!(!cfg_igpu.gpu_hardware_decode);
        assert!(cfg_igpu.migrated_sw_decode_igpu);
        assert_eq!(cfg_igpu.video_codec, "HEVC");
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_igpu, true));

        let mut cfg_dgpu: AppSettings = serde_json::from_str(igpu_hw).unwrap();
        assert!(normalize_loaded_settings_for_gpu(&mut cfg_dgpu, false));
        assert!(cfg_dgpu.gpu_hardware_decode);
        assert_eq!(cfg_dgpu.video_codec, "HEVC");
        assert!(cfg_dgpu.migrated_hevc_gpu_default);
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_dgpu, false));

        // New defaults: HEVC + hardware decode.
        assert_eq!(default_video_codec(), "HEVC");

        // An existing P1/P2/P3-style config (CPU decode + H.264, already migrated once)
        // must move to the new HEVC + GPU preset on a non-Intel machine ...
        let existing_cpu_h264 = r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"video_codec":"H.264","gpu_hardware_decode":false,"migrated_sw_decode_igpu":true,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#;
        let mut cfg_existing: AppSettings = serde_json::from_str(existing_cpu_h264).unwrap();
        assert!(normalize_loaded_settings_for_gpu(&mut cfg_existing, false));
        assert_eq!(cfg_existing.video_codec, "HEVC");
        assert!(cfg_existing.gpu_hardware_decode);
        assert!(cfg_existing.migrated_hevc_gpu_default);
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_existing, false));

        // ... while an Intel-iGPU-only machine gets HEVC but stays on the safe CPU decode.
        let mut cfg_existing_intel: AppSettings = serde_json::from_str(existing_cpu_h264).unwrap();
        assert!(normalize_loaded_settings_for_gpu(&mut cfg_existing_intel, true));
        assert_eq!(cfg_existing_intel.video_codec, "HEVC");
        assert!(!cfg_existing_intel.gpu_hardware_decode);
        assert!(!normalize_loaded_settings_for_gpu(&mut cfg_existing_intel, true));

        // After the one-shot migration a user can still opt back into a different codec/decoder.
        let mut user_choice: AppSettings = serde_json::from_str(
            r#"{"mode":"receiver","resolution":"1600x900","fps":60,"bitrate_mbps":60,"video_codec":"H.264","gpu_hardware_decode":false,"migrated_hevc_gpu_default":true,"migrated_sw_decode_igpu":true,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true}"#,
        )
        .unwrap();
        assert!(!normalize_loaded_settings_for_gpu(&mut user_choice, false));
        assert_eq!(user_choice.video_codec, "H.264");
        assert!(!user_choice.gpu_hardware_decode);
    }

    #[test]
    fn legacy_nasvault_mode_and_nas_fields_still_load_then_migrate_to_hevc_gpu_local_recording() {
        // An untouched v1.9.0 settings.json from before the GPUI/NAS-removal update:
        // mode "nasvault", NAS fields present, H.264 + CPU decode.
        let legacy = r#"{"mode":"nasvault","resolution":"1920x1080","fps":60,"bitrate_mbps":150,"video_codec":"H.264","gpu_hardware_decode":false,"audio_device":"vcam","migrated_900p60_default":true,"migrated_70mbps_default":true,"migrated_60mbps_default":true,"migrated_mic_mode":true,"record_path":"D:\\Records","nas_vault_dir":"D:\\LANStream-NAS","record_use_lan_nas":true,"nas_auto_start":true,"nas_min_free_gb":10,"record_nas_ip":"192.168.1.200","wifi_zero_lag_spool":true}"#;
        let mut cfg: AppSettings =
            serde_json::from_str(legacy).expect("legacy NAS settings must still deserialize");
        assert_eq!(cfg.mode, TabMode::Receiver);
        assert_eq!(cfg.record_path, r"D:\Records");
        assert!(normalize_loaded_settings_for_gpu(&mut cfg, false));
        assert_eq!(cfg.video_codec, "HEVC");
        assert!(cfg.gpu_hardware_decode);
        assert_eq!(cfg.audio_device, "vcam");
        assert!(cfg.migrated_hevc_gpu_default);
        // Saving drops every NAS-only key and the removed mode name.
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(!saved.contains("nasvault"));
        assert!(!saved.contains("nas_vault_dir"));
        assert!(!saved.contains("record_use_lan_nas"));
        assert!(!saved.contains("record_nas_ip"));
        assert!(!saved.contains("wifi_zero_lag_spool"));
        assert!(saved.contains(r#""mode":"receiver""#));
        assert!(saved.contains(r#""video_codec":"HEVC""#));
    }

    #[test]
    fn resolve_target_install_dir_detects_v3_layout_without_sunshine() {
        let root = std::env::temp_dir().join(format!("lanstream_install_dir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fake_exe = root.join("LANStream.exe");
        std::fs::write(&fake_exe, b"").unwrap();
        std::fs::write(root.join("Uninstall.exe"), b"").unwrap();
        assert_eq!(resolve_target_install_dir(&fake_exe), root);
        let _ = std::fs::remove_file(root.join("Uninstall.exe"));
        std::fs::write(root.join("lanstream.ico"), b"").unwrap();
        assert_eq!(resolve_target_install_dir(&fake_exe), root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
