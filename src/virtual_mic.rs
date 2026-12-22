#![allow(non_snake_case)]

//! One-click setup of the virtual microphone ("Mic Máy 1") Machine 2 presents to
//! TikTok LIVE Studio / OBS using **Voicemeeter** (Potato / Banana, free donationware
//! by VB-Audio).
//!
//! Routing layout (no VB-CABLE):
//! - TRUONGPHATDPI uses `Voicemeeter Input` -> bus **B1** (`Voicemeeter Out B1`, "Mic đã lọc").
//! - LANStream uses `Voicemeeter AUX Input` -> bus **B2** (`Voicemeeter Out B2`, renamed to
//!   the user's `mic_display_name`).
//!
//! What this module does
//! ---------------------
//! Downloads the *unmodified official* Voicemeeter installer from vb-audio.com over HTTPS,
//! verifies PK/MZ headers and Authenticode signature (`BUREL VINCENT`), unpacks it locally,
//! and launches the vendor's own elevated setup. We never repack, patch, or embed the driver.

use crate::win_native::{self, AudioRenderEndpointInfo};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Official VB-Audio Voicemeeter package (includes Standard, Banana, and Potato).
pub const VOICEMEETER_PACK_URL: &str =
    "https://download.vb-audio.com/Download_CABLE/VoicemeeterSetup_v2134.zip";

const VOICEMEETER_SETUP_EXE: &str = "voicemeeterprosetup.exe";

/// Registry uninstall key created by the Voicemeeter installer.
pub const VOICEMEETER_UNINSTALL_KEY: &str =
    r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\VB:Voicemeeter {17359A74-1236-5467}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualMicState {
    /// `Voicemeeter AUX Input` is present and ready to route Machine 1's audio to B2.
    Ready,
    /// Voicemeeter is installed in the registry, but Windows has not created the audio
    /// endpoints yet (reboot pending).
    DriverInstalledRebootPending,
    /// Voicemeeter is not installed.
    Missing,
}

pub fn is_voicemeeter_endpoint_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("voicemeeter")
}

/// Endpoints whose names TikTok's built-in `silent_devices` list disables.
/// Voicemeeter endpoints are never blacklisted.
pub fn is_tiktok_blacklisted_endpoint(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low == "cable input (vb-audio virtual cable)"
        || low == "cable output (vb-audio virtual cable)"
}

/// Detects Voicemeeter without prompting for anything.
pub fn detect_state() -> VirtualMicState {
    let endpoints = win_native::list_audio_render_endpoints_detailed();
    detect_state_for_endpoints(&endpoints)
}

/// Same as [`detect_state`] but reuses an endpoint scan the caller already performed.
pub fn detect_state_for_endpoints(endpoints: &[AudioRenderEndpointInfo]) -> VirtualMicState {
    if endpoints.iter().any(|e| e.is_secondary_cable) {
        return VirtualMicState::Ready;
    }
    if win_native::hklm_key_exists(VOICEMEETER_UNINSTALL_KEY)
        || win_native::hklm_key_exists(r"SOFTWARE\VB-Audio\MultiCable")
        || Path::new(r"C:\Program Files (x86)\VB\Voicemeeter\VoicemeeterRemote64.dll").exists()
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

/// Working directory for the downloaded (never modified) Voicemeeter package.
pub fn pack_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LANStream")
        .join("Voicemeeter")
}

fn is_valid_pack_file(path: &Path) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => looks_like_windows_exe(&bytes),
        Err(_) => false,
    }
}

fn verify_authenticode_vb_audio(exe: &Path) -> Result<(), String> {
    let escaped = exe.display().to_string().replace('\'', "''");
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{escaped}'; \
         if ($s.Status -eq 'Valid' -and $s.SignerCertificate.Subject -match 'BUREL VINCENT') {{ exit 0 }} else {{ Write-Output \"$($s.Status)|$($s.SignerCertificate.Subject)\"; exit 1 }}"
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("Không kiểm tra được chữ ký số bộ cài: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Err(format!(
            "Chữ ký số của bộ cài Voicemeeter không hợp lệ ({detail})."
        ))
    }
}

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
        Err("Không giải nén được gói cài Voicemeeter của VB-Audio.".to_owned())
    }
}

fn download_pack(url: &str, dest_zip: &Path, on_progress: &dyn Fn(String)) -> Result<(), String> {
    if !is_trusted_pack_url(url) {
        return Err(format!("Từ chối tải từ nguồn không tin cậy: {url}"));
    }
    on_progress(format!("Đang tải gói chính thức của VB-Audio: {url}"));
    let _ = std::fs::remove_file(dest_zip);
    let no_progress = |_done: u64, _total: Option<u64>| {};
    win_native::winhttp_download_to_file(url, dest_zip, 300_000, &no_progress)
        .map_err(|e| format!("Tải gói Voicemeeter thất bại: {e}"))?;

    let bytes = std::fs::read(dest_zip).unwrap_or_default();
    if !looks_like_zip(bytes.get(..8).unwrap_or(&bytes)) {
        let _ = std::fs::remove_file(dest_zip);
        return Err("Gói tải về không phải tệp ZIP hợp lệ.".to_owned());
    }
    Ok(())
}

/// Downloads, verifies, and unpacks the official Voicemeeter package from vb-audio.com.
pub fn prepare_installer(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let dir = pack_dir();
    let setup = dir.join(VOICEMEETER_SETUP_EXE);
    if is_valid_pack_file(&setup) {
        return Ok(setup);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;

    let zip = dir.join("voicemeeter-setup.zip");
    download_pack(VOICEMEETER_PACK_URL, &zip, on_progress)?;
    on_progress("Đang giải nén gói cài Voicemeeter...".to_owned());
    if let Err(e) = extract_zip(&zip, &dir, VOICEMEETER_SETUP_EXE) {
        let _ = std::fs::remove_file(&zip);
        return Err(e);
    }
    let _ = std::fs::remove_file(&zip);
    if !is_valid_pack_file(&setup) {
        return Err("Bộ cài Voicemeeter tải về bị hỏng (thiếu header MZ).".to_owned());
    }
    on_progress("Đang xác minh chữ ký số VB-Audio...".to_owned());
    verify_authenticode_vb_audio(&setup)?;
    Ok(setup)
}

/// Runs the vendor installer elevated.
pub fn launch_installer_elevated(setup: &Path) -> Result<(), String> {
    win_native::run_file_elevated(&setup.display().to_string(), "")
        .map_err(|e| format!("Không mở được bộ cài Voicemeeter: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(name: &str, secondary: bool) -> AudioRenderEndpointInfo {
        AudioRenderEndpointInfo {
            id: format!("id-{name}"),
            name: name.to_owned(),
            is_virtual_cable: secondary,
            is_secondary_cable: secondary,
            in_use_by_other: false,
            mic_pair_name: None,
        }
    }

    #[test]
    fn only_official_vb_audio_https_urls_are_trusted() {
        assert!(is_trusted_pack_url(VOICEMEETER_PACK_URL));
        assert!(!is_trusted_pack_url(
            "http://download.vb-audio.com/Download_CABLE/VoicemeeterSetup_v2134.zip"
        ));
        assert!(!is_trusted_pack_url("https://evil.example.com/vm.zip"));
        assert!(!is_trusted_pack_url(
            "https://vb-audio.com.evil.example/vm.zip"
        ));
    }

    #[test]
    fn detects_voicemeeter_endpoint_names() {
        assert!(is_voicemeeter_endpoint_name(
            "Voicemeeter AUX Input (VB-Audio Voicemeeter VAIO)"
        ));
        assert!(is_voicemeeter_endpoint_name(
            "Voicemeeter Out B2 (VB-Audio Voicemeeter VAIO)"
        ));
        assert!(!is_voicemeeter_endpoint_name("Speakers (Realtek(R) Audio)"));
    }

    #[test]
    fn tiktok_blacklist_does_not_block_voicemeeter() {
        assert!(is_tiktok_blacklisted_endpoint(
            "CABLE Output (VB-Audio Virtual Cable)"
        ));
        assert!(!is_tiktok_blacklisted_endpoint(
            "Voicemeeter Out B2 (VB-Audio Voicemeeter VAIO)"
        ));
        assert!(!is_tiktok_blacklisted_endpoint(
            "Voicemeeter AUX Input (VB-Audio Voicemeeter VAIO)"
        ));
    }

    #[test]
    fn state_checks_voicemeeter_aux_ready() {
        let none = detect_state_for_endpoints(&[]);
        assert!(matches!(
            none,
            VirtualMicState::Missing | VirtualMicState::DriverInstalledRebootPending
        ));

        let ready = detect_state_for_endpoints(&[ep(
            "Voicemeeter AUX Input (VB-Audio Voicemeeter VAIO)",
            true,
        )]);
        assert_eq!(ready, VirtualMicState::Ready);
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
}
