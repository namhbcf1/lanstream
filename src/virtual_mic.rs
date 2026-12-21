#![allow(non_snake_case)]

//! One-click setup of the virtual microphone ("Mic Máy 1") Machine 2 presents to
//! TikTok LIVE Studio / OBS.
//!
//! Why a driver is required
//! ------------------------
//! Windows Core Audio only surfaces *capture endpoints* created by kernel-mode audio
//! drivers signed by Microsoft. A user-mode app cannot add an entry to the Microphone list
//! of WASAPI/Core Audio consumers (TikTok enumerates via `AudioDeviceEnumeratorWin`, OBS via
//! Core Audio), and our in-proc DirectShow filter is invisible to them.
//!
//! Why Hi-Fi Cable instead of plain VB-CABLE
//! -----------------------------------------
//! TikTok LIVE Studio's RTC engine ships a hard-coded `silent_devices` blacklist that
//! contains `CABLE Input (VB-Audio Virtual Cable)` and `CABLE Output (VB-Audio Virtual
//! Cable)`. Any endpoint whose name matches is disabled in its audio mixer no matter which
//! application holds it. Plain VB-CABLE only ever creates that one kit, and the driver
//! refuses a second instance (`SetupDiCreateDeviceInfo` -> 0xE0000205), so there is no way
//! to expose a *selectable* microphone through it.
//!
//! VB-Audio **Hi-Fi Cable** is a separate free product whose endpoints are named
//! `Hi-Fi Cable Input/Output (VB-Audio Hi-Fi Cable)`, which the blacklist does not match.
//! Installing it gives LANStream a private cable for Machine 1's audio while TikTok sees a
//! normal, selectable microphone.
//!
//! What this module does
//! ---------------------
//! Downloads the *unmodified official* package from vb-audio.com over HTTPS, sanity-checks
//! it, unpacks it locally, and runs the vendor's own elevated setup. We never repack, patch
//! or embed the driver (that would violate VB-Audio's redistribution terms).

use crate::win_native::{self, AudioRenderEndpointInfo};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Official VB-Audio packages, newest first.
pub const HIFI_CABLE_PACK_URL: &str =
    "https://download.vb-audio.com/Download_CABLE/HiFiCableAsioBridgeSetup_v1007.zip";
pub const VB_CABLE_PACK_URL: &str =
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip";

/// SHA-256 of the archives at the time this code was written. Used as a *bonus* integrity
/// check: a mismatch is logged but not fatal, because VB-Audio ships new packs under the same
/// URL and a hard pin would silently break the installer forever.
pub const HIFI_CABLE_PACK_SHA256_KNOWN: &str =
    "3ecf204bfd8579d36bb918f9856eb1eaddd49c75146f5e8a8f59dcb8375ae89a";
pub const VB_CABLE_PACK_SHA256_KNOWN: &str =
    "bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90";

/// Files that must be present in a genuine Hi-Fi Cable package.
const HIFI_SETUP_EXE: &str = "HiFiCableAsioBridgeSetup.exe";
/// Files that must be present in a genuine VB-CABLE driver pack.
const VB_SETUP_EXE: &str = "VBCABLE_Setup_x64.exe";
const VB_REQUIRED_FILES: [&str; 3] = [
    "VBCABLE_Setup_x64.exe",
    "vbMmeCable64_win10.inf",
    "vbaudio_cable64_win10.sys",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualMicState {
    /// A dedicated (secondary) virtual cable exists: its capture side can be selected in
    /// TikTok LIVE Studio under the user's chosen name.
    Ready,
    /// Only the primary "VB-Audio Virtual Cable" kit exists. TikTok's RTC engine blacks it
    /// out, so a dedicated cable (Hi-Fi Cable) still has to be installed.
    OnlyPrimaryCable,
    /// Driver files are registered but Windows has not created the endpoints yet, which
    /// normally means a reboot is pending.
    DriverInstalledRebootPending,
    /// No virtual cable driver at all.
    Missing,
}

pub fn is_vb_audio_endpoint_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("vb-audio")
}

/// Endpoints whose names TikTok's built-in `silent_devices` list disables.
pub fn is_tiktok_blacklisted_endpoint(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low == "cable input (vb-audio virtual cable)"
        || low == "cable output (vb-audio virtual cable)"
}

/// Detects the virtual microphone driver without prompting for anything.
pub fn detect_state() -> VirtualMicState {
    let endpoints = win_native::list_audio_render_endpoints_detailed();
    detect_state_for_endpoints(&endpoints)
}

/// Same as [`detect_state`] but reuses an endpoint scan the caller already performed, so a
/// UI refresh does not enumerate Core Audio twice.
pub fn detect_state_for_endpoints(endpoints: &[AudioRenderEndpointInfo]) -> VirtualMicState {
    if endpoints.iter().any(|e| e.is_secondary_cable) {
        return VirtualMicState::Ready;
    }
    if endpoints.iter().any(|e| is_vb_audio_endpoint_name(&e.name)) {
        // Plain VB-CABLE is installed but TikTok will not let the user select it.
        return VirtualMicState::OnlyPrimaryCable;
    }
    if win_native::hklm_key_exists(r"SOFTWARE\VB-Audio")
        || win_native::hklm_key_exists(r"SOFTWARE\WOW6432Node\VB-Audio")
    {
        return VirtualMicState::DriverInstalledRebootPending;
    }
    VirtualMicState::Missing
}

/// Only https URLs on VB-Audio's own host may be downloaded from.
pub fn is_trusted_pack_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://download.vb-audio.com/")
        || lower.starts_with("https://vb-audio.com/")
        || lower.starts_with("https://www.vb-audio.com/")
}

pub fn looks_like_zip(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[..2] == [b'P', b'K'] && (bytes[2] == 3 || bytes[2] == 5)
}

pub fn looks_like_windows_exe(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && &bytes[..2] == b"MZ"
}

/// Working directory for the downloaded (never modified) VB-Audio package.
pub fn pack_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LANStream")
        .join("VirtualMic")
}

fn is_valid_pack_file(path: &Path) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => looks_like_windows_exe(&bytes),
        Err(_) => false,
    }
}

/// Extracts with the built-in `bsdtar` (Windows 10 1803+), falling back to PowerShell.
/// `expected` is the executable the caller needs from the archive; extraction is only
/// considered successful when it is present afterwards.
fn extract_zip(zip: &Path, dest: &Path, expected: &str) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("Không tạo được thư mục giải nén: {e}"))?;
    let tar_ok = Command::new("tar.exe")
        .args([
            "-xf",
            &zip.display().to_string(),
            "-C",
            &dest.display().to_string(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if tar_ok && dest.join(expected).exists() {
        return Ok(());
    }
    let script = format!(
        "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
        zip.display().to_string().replace('\'', "''"),
        dest.display().to_string().replace('\'', "''"),
    );
    let ps_ok = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ps_ok && dest.join(expected).exists() {
        Ok(())
    } else {
        Err("Không giải nén được gói cài mic ảo của VB-Audio.".to_owned())
    }
}

/// Downloads and verifies one VB-Audio archive into `dest_zip`.
fn download_pack(url: &str, dest_zip: &Path, known_sha: &str, on_progress: &dyn Fn(String)) -> Result<(), String> {
    if !is_trusted_pack_url(url) {
        return Err(format!("Từ chối tải từ nguồn không tin cậy: {url}"));
    }
    on_progress(format!("Đang tải gói chính thức của VB-Audio: {url}"));
    let _ = std::fs::remove_file(dest_zip);
    let no_progress = |_done: u64, _total: Option<u64>| {};
    win_native::winhttp_download_to_file(url, dest_zip, 180_000, &no_progress)
        .map_err(|e| format!("Tải gói mic ảo thất bại: {e}"))?;

    let bytes = std::fs::read(dest_zip).unwrap_or_default();
    if !looks_like_zip(bytes.get(..8).unwrap_or(&bytes)) {
        let _ = std::fs::remove_file(dest_zip);
        return Err("Gói tải về không phải tệp ZIP hợp lệ.".to_owned());
    }
    if let Ok(actual) = crate::updater::sha256_file_hex(dest_zip) {
        if !actual.eq_ignore_ascii_case(known_sha) {
            on_progress(format!(
                "Ghi chú: gói VB-Audio mới hơn bản đã biết (SHA-256 {}) — vẫn tiếp tục vì tải từ vb-audio.com.",
                &actual[..16.min(actual.len())]
            ));
        }
    }
    Ok(())
}

/// Downloads and unpacks the official Hi-Fi Cable package, returning the vendor setup path.
///
/// Hi-Fi Cable is preferred over plain VB-CABLE because TikTok LIVE Studio's RTC engine
/// blacklists `CABLE Input/Output (VB-Audio Virtual Cable)`: a microphone backed by plain
/// VB-CABLE can never be selected there, while `Hi-Fi Cable Output` can.
pub fn prepare_installer(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let dir = pack_dir();
    let setup = dir.join(HIFI_SETUP_EXE);
    if is_valid_pack_file(&setup) {
        return Ok(setup);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;

    let zip = dir.join("hifi-cable-pack.zip");
    download_pack(
        HIFI_CABLE_PACK_URL,
        &zip,
        HIFI_CABLE_PACK_SHA256_KNOWN,
        on_progress,
    )?;
    on_progress("Đang giải nén gói cài mic ảo Hi-Fi Cable...".to_owned());
    if let Err(e) = extract_zip(&zip, &dir, HIFI_SETUP_EXE) {
        let _ = std::fs::remove_file(&zip);
        return Err(e);
    }
    let _ = std::fs::remove_file(&zip);
    if !is_valid_pack_file(&setup) {
        return Err("Bộ cài Hi-Fi Cable tải về bị hỏng (thiếu header MZ).".to_owned());
    }
    Ok(setup)
}

/// Downloads plain VB-CABLE (kept for machines that only need a hardware-agnostic cable,
/// e.g. routing audio between LANStream components). Not offered in the UI, because TikTok
/// LIVE Studio blacklists its endpoint name.
#[allow(dead_code)]
pub fn prepare_vb_cable_installer(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let dir = pack_dir();
    let setup = dir.join(VB_SETUP_EXE);
    if is_valid_pack_file(&setup) {
        return Ok(setup);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;
    let zip = dir.join("vb-cable-pack.zip");
    download_pack(
        VB_CABLE_PACK_URL,
        &zip,
        VB_CABLE_PACK_SHA256_KNOWN,
        on_progress,
    )?;
    on_progress("Đang giải nén gói cài VB-CABLE...".to_owned());
    if let Err(e) = extract_zip(&zip, &dir, VB_SETUP_EXE) {
        let _ = std::fs::remove_file(&zip);
        return Err(e);
    }
    let _ = std::fs::remove_file(&zip);
    let missing: Vec<&str> = VB_REQUIRED_FILES
        .iter()
        .copied()
        .filter(|name| !dir.join(name).exists())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Gói VB-CABLE thiếu tệp mong đợi ({}).",
            missing.join(", ")
        ));
    }
    if !is_valid_pack_file(&setup) {
        return Err("Bộ cài VB-CABLE tải về bị hỏng (thiếu header MZ).".to_owned());
    }
    Ok(setup)
}

/// Runs the vendor installer elevated. VB-Audio's setup is interactive by design (it prints
/// its own progress and asks for a reboot), so we hand the user straight to it instead of
/// trying to script an undocumented silent mode.
pub fn launch_installer_elevated(setup: &Path) -> Result<(), String> {
    win_native::run_file_elevated(&setup.display().to_string(), "")
        .map_err(|e| format!("Không mở được bộ cài mic ảo: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(name: &str, secondary: bool) -> AudioRenderEndpointInfo {
        AudioRenderEndpointInfo {
            id: format!("id-{name}"),
            name: name.to_owned(),
            is_virtual_cable: true,
            is_secondary_cable: secondary,
            in_use_by_other: false,
            mic_pair_name: None,
        }
    }

    #[test]
    fn only_official_vb_audio_https_urls_are_trusted() {
        assert!(is_trusted_pack_url(HIFI_CABLE_PACK_URL));
        assert!(is_trusted_pack_url(VB_CABLE_PACK_URL));
        assert!(!is_trusted_pack_url(
            "http://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip"
        ));
        assert!(!is_trusted_pack_url("https://evil.example.com/VBCABLE.zip"));
        assert!(!is_trusted_pack_url(
            "https://vb-audio.com.evil.example/VBCABLE.zip"
        ));
    }

    #[test]
    fn detects_vb_audio_endpoint_names() {
        assert!(is_vb_audio_endpoint_name(
            "CABLE Input (VB-Audio Virtual Cable)"
        ));
        assert!(is_vb_audio_endpoint_name(
            "Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)"
        ));
        assert!(!is_vb_audio_endpoint_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_vb_audio_endpoint_name("Mic May 1"));
    }

    #[test]
    fn tiktok_blacklist_matches_only_the_primary_vb_cable() {
        assert!(is_tiktok_blacklisted_endpoint(
            "CABLE Output (VB-Audio Virtual Cable)"
        ));
        assert!(is_tiktok_blacklisted_endpoint(
            "cable input (vb-audio virtual cable)"
        ));
        // Hi-Fi Cable is the whole point: TikTok accepts it.
        assert!(!is_tiktok_blacklisted_endpoint(
            "Hi-Fi Cable Output (VB-Audio Hi-Fi Cable)"
        ));
        // A renamed endpoint is no longer the blacklisted string either.
        assert!(!is_tiktok_blacklisted_endpoint(
            "Mic May 1 (VB-Audio Virtual Cable)"
        ));
    }

    #[test]
    fn state_prefers_a_dedicated_cable() {
        // Nothing installed at all: offer the installer.
        let none = detect_state_for_endpoints(&[]);
        assert!(matches!(
            none,
            VirtualMicState::Missing | VirtualMicState::DriverInstalledRebootPending
        ));

        // Only plain VB-CABLE: TikTok would blacklist it, so it is not "Ready".
        let primary_only = detect_state_for_endpoints(&[ep(
            "CABLE Input (VB-Audio Virtual Cable)",
            false,
        )]);
        assert_eq!(primary_only, VirtualMicState::OnlyPrimaryCable);

        // Hi-Fi Cable present: selectable microphone.
        let hifi = detect_state_for_endpoints(&[
            ep("CABLE Input (VB-Audio Virtual Cable)", false),
            ep("Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)", true),
        ]);
        assert_eq!(hifi, VirtualMicState::Ready);
    }

    #[test]
    fn validates_zip_and_exe_magic_bytes() {
        assert!(looks_like_zip(b"PK\x03\x04rest"));
        assert!(looks_like_zip(b"PK\x05\x06rest"));
        assert!(!looks_like_zip(b"PK"));
        assert!(!looks_like_zip(b"MZ\x90\x00"));
        assert!(looks_like_windows_exe(b"MZ\x90\x00"));
        assert!(!looks_like_windows_exe(b"PK\x03\x04"));
        assert!(!looks_like_windows_exe(b"M"));
    }

    #[test]
    fn known_pack_hashes_are_well_formed_sha256() {
        for hex in [HIFI_CABLE_PACK_SHA256_KNOWN, VB_CABLE_PACK_SHA256_KNOWN] {
            assert_eq!(hex.len(), 64);
            assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        }
        assert!(VB_REQUIRED_FILES.contains(&VB_SETUP_EXE));
    }
}
