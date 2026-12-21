#![allow(non_snake_case)]

//! One-click setup of the virtual microphone ("Micro Máy 1") Machine 2 presents to
//! TikTok LIVE Studio / OBS.
//!
//! Why a driver is required
//! ------------------------
//! Windows Core Audio only surfaces *capture endpoints* created by kernel-mode audio
//! drivers signed by Microsoft. A user-mode app cannot add an entry to the Microphone list
//! of WASAPI/Core Audio consumers (TikTok enumerates via `AudioDeviceEnumeratorWin`, OBS
//! via Core Audio too), and our in-proc DirectShow filter is invisible to them.
//!
//! So the only practical path is the VB-Audio Virtual Cable driver, which Windows already
//! treats as a real playback + capture pair. This module makes that a single click:
//! download the *unmodified official* package from vb-audio.com over HTTPS, sanity-check
//! it, unpack it locally, and run the vendor's own `VBCABLE_Setup_x64.exe` elevated.
//! We never repack, patch or embed the driver (that would violate VB-Audio's redistribution
//! terms); we only fetch and launch what VB-Audio publishes.
//!
//! After the driver is installed the app renames the capture endpoint to the user's chosen
//! name (`rename_paired_mic_for_render`) so TikTok lists it as e.g. `Mic May 1` instead of
//! the generic `CABLE Output (VB-Audio Virtual Cable)`.

use crate::win_native;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Official VB-CABLE driver packs, newest first. Kept as a list so a retired pack can fall
/// through to the previous one instead of failing the install.
pub const VB_CABLE_PACK_URLS: [&str; 2] = [
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip",
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip",
];

/// SHA-256 of the Pack 46 archive at the time this code was written. Used as a *bonus*
/// integrity check: a mismatch is logged but not fatal, because VB-Audio ships new packs
/// under the same URL and a hard pin would silently break the installer forever.
pub const VB_CABLE_PACK_SHA256_KNOWN: &str =
    "bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90";

const SETUP_EXE_NAME: &str = "VBCABLE_Setup_x64.exe";
/// Files that must be present in a genuine VB-CABLE driver pack.
const REQUIRED_PACK_FILES: [&str; 3] = [
    "VBCABLE_Setup_x64.exe",
    "vbMmeCable64_win10.inf",
    "vbaudio_cable64_win10.sys",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualMicState {
    /// A VB-Audio cable exists and its capture side can be used as the microphone.
    Ready,
    /// Driver files are on disk (registry key present) but no endpoint is live yet, which
    /// normally means Windows needs a reboot to finish installing the audio device.
    DriverInstalledRebootPending,
    /// No virtual cable driver at all: offer the one-click installer.
    Missing,
}

pub fn is_vb_audio_endpoint_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("vb-audio")
}

/// Detects the virtual microphone driver without prompting for anything.
pub fn detect_state() -> VirtualMicState {
    let endpoints = win_native::list_audio_render_endpoints_detailed();
    detect_state_with_endpoints(endpoints.iter().map(|e| e.name.as_str()))
}

/// Same as [`detect_state`] but reuses an endpoint list already scanned by the caller, so
/// the UI refresh does not enumerate Core Audio twice.
pub fn detect_state_with_endpoints<'a>(names: impl Iterator<Item = &'a str>) -> VirtualMicState {
    if names.into_iter().any(is_vb_audio_endpoint_name) {
        return VirtualMicState::Ready;
    }
    // The VB-Audio installer records its presence under HKLM\SOFTWARE\VB-Audio even before
    // the audio endpoint shows up, so a key without an endpoint means "reboot pending".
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
fn extract_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest)
        .map_err(|e| format!("Không tạo được thư mục giải nén: {e}"))?;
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
    if tar_ok && dest.join(SETUP_EXE_NAME).exists() {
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
    if ps_ok && dest.join(SETUP_EXE_NAME).exists() {
        Ok(())
    } else {
        Err("Không giải nén được gói cài mic ảo của VB-Audio.".to_owned())
    }
}

/// Downloads and unpacks the official VB-CABLE pack, returning the path of the vendor's
/// setup executable. Reuses an already-downloaded copy so retries are instant.
pub fn prepare_installer(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let dir = pack_dir();
    let setup = dir.join(SETUP_EXE_NAME);
    if is_valid_pack_file(&setup) {
        return Ok(setup);
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;

    let mut last_err = String::from("Chưa tải được gói cài VB-Audio.");
    for (idx, url) in VB_CABLE_PACK_URLS.iter().enumerate() {
        if !is_trusted_pack_url(url) {
            continue;
        }
        on_progress(format!(
            "Đang tải mic ảo VB-Audio ({}/{}): {}",
            idx + 1,
            VB_CABLE_PACK_URLS.len(),
            url
        ));
        let zip = dir.join(format!("vb-cable-pack-{}.zip", idx + 1));
        let _ = std::fs::remove_file(&zip);
        let no_progress = |_done: u64, _total: Option<u64>| {};
        match win_native::winhttp_download_to_file(url, &zip, 60_000, &no_progress) {
            Ok(_) => {}
            Err(e) => {
                last_err = format!("Tải gói mic ảo thất bại: {e}");
                continue;
            }
        }
        let magic = std::fs::read(&zip).unwrap_or_default();
        if !looks_like_zip(magic.get(..8).unwrap_or(&magic)) {
            last_err = "Gói tải về không phải tệp ZIP hợp lệ.".to_owned();
            let _ = std::fs::remove_file(&zip);
            continue;
        }
        // Soft integrity check: VB-Audio republishes new packs on the same URL, so a mismatch
        // is reported but must not block a legitimate newer package.
        if let Ok(actual) = crate::updater::sha256_file_hex(&zip) {
            if !actual.eq_ignore_ascii_case(VB_CABLE_PACK_SHA256_KNOWN) {
                on_progress(format!(
                    "Ghi chú: gói VB-Audio mới hơn bản đã biết (SHA-256 {}) — vẫn tiếp tục vì tải từ vb-audio.com.",
                    &actual[..16.min(actual.len())]
                ));
            }
        }
        on_progress("Đang giải nén gói cài mic ảo...".to_owned());
        if let Err(e) = extract_zip(&zip, &dir) {
            last_err = e;
            let _ = std::fs::remove_file(&zip);
            continue;
        }
        let _ = std::fs::remove_file(&zip);
        let missing: Vec<&str> = REQUIRED_PACK_FILES
            .iter()
            .copied()
            .filter(|name| !dir.join(name).exists())
            .collect();
        if !missing.is_empty() {
            last_err = format!(
                "Gói VB-Audio thiếu tệp mong đợi ({}).",
                missing.join(", ")
            );
            continue;
        }
        if !is_valid_pack_file(&setup) {
            last_err = "Bộ cài VB-Audio tải về bị hỏng (thiếu header MZ).".to_owned();
            continue;
        }
        return Ok(setup);
    }
    Err(last_err)
}

/// Runs the vendor installer elevated. VB-Audio's setup is interactive by design (it prints
/// its own progress and asks for a reboot), so we hand the user straight to it instead of
/// trying to script an undocumented silent mode.
pub fn launch_installer_elevated(setup: &Path) -> Result<(), String> {
    win_native::run_file_elevated(&setup.display().to_string(), "")
        .map_err(|e| format!("Không mở được bộ cài mic ảo: {e}"))
}

/// Full one-click flow: prepare the vendor installer then launch it elevated.
pub fn install_virtual_mic(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let setup = prepare_installer(on_progress)?;
    on_progress(
        "Đang mở bộ cài VB-Audio. Trong cửa sổ đó bấm Install, sau đó khởi động lại máy."
            .to_owned(),
    );
    launch_installer_elevated(&setup)?;
    Ok(setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_official_vb_audio_https_urls_are_trusted() {
        assert!(is_trusted_pack_url(VB_CABLE_PACK_URLS[0]));
        assert!(is_trusted_pack_url(
            "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip"
        ));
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
    fn known_pack_hash_is_well_formed_sha256() {
        assert_eq!(VB_CABLE_PACK_SHA256_KNOWN.len(), 64);
        assert!(VB_CABLE_PACK_SHA256_KNOWN
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        assert!(REQUIRED_PACK_FILES.contains(&SETUP_EXE_NAME));
    }
}
