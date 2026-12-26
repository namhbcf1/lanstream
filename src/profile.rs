//! Multi-profile support for LANStream on a single Windows PC.
//!
//! Up to three independent receiver profiles can run together. Profile 1 keeps the
//! legacy data folder (`%APPDATA%\LANStream`), legacy shared-memory names and the
//! legacy single-instance mutex, so an existing single-profile setup keeps working.
//! Profiles 2 and 3 get their own data folder, settings, SHM namespace, virtual
//! camera CLSIDs and instance mutex.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};

pub const MAX_PROFILE_SLOTS: u8 = 3;
pub const PROFILE_ENV: &str = "LANSTREAM_PROFILE_SLOT";
pub const MULTI_PROFILE_ENV: &str = "LANSTREAM_MULTI_PROFILE";

static ACTIVE_SLOT: AtomicU8 = AtomicU8::new(0);

/// Parses `--profile=N`, `--profile N` or `--profile=pN`. Accepted slots: 1..=3.
pub fn parse_profile_arg<I: Iterator<Item = String>>(args: I) -> Result<Option<u8>, String> {
    let mut it = args.peekable();
    while let Some(arg) = it.next() {
        let raw = if let Some(v) = arg.strip_prefix("--profile=") {
            Some(v.to_owned())
        } else if arg == "--profile" {
            Some(
                it.next()
                    .ok_or_else(|| "--profile cần số profile 1..=3".to_owned())?,
            )
        } else {
            None
        };
        if let Some(raw) = raw {
            let cleaned = raw.trim().trim_start_matches(['p', 'P']);
            let slot = cleaned.parse::<u8>().map_err(|_| {
                format!("Giá trị --profile '{raw}' không hợp lệ; chỉ nhận 1..={MAX_PROFILE_SLOTS}")
            })?;
            if !(1..=MAX_PROFILE_SLOTS).contains(&slot) {
                return Err(format!(
                    "Profile {slot} vượt giới hạn; chỉ chạy tối đa {MAX_PROFILE_SLOTS} profile"
                ));
            }
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

/// Resolves the active slot from CLI args first, then the inherited environment.
/// Must be called from `main()` before any worker threads or app directories are used.
pub fn configure_from_args<I: Iterator<Item = String>>(args: I) -> Result<u8, String> {
    let cli_slot = parse_profile_arg(args)?;
    let slot = match cli_slot {
        Some(slot) => slot,
        None => match std::env::var(PROFILE_ENV) {
            Ok(raw) if !raw.trim().is_empty() => {
                let cleaned = raw.trim().trim_start_matches(['p', 'P']);
                let parsed = cleaned.parse::<u8>().map_err(|_| {
                    format!("{PROFILE_ENV}='{raw}' không hợp lệ; chỉ nhận 1..={MAX_PROFILE_SLOTS}")
                })?;
                if !(1..=MAX_PROFILE_SLOTS).contains(&parsed) {
                    return Err(format!(
                        "{PROFILE_ENV}='{raw}' vượt giới hạn 1..={MAX_PROFILE_SLOTS}"
                    ));
                }
                parsed
            }
            _ => 0,
        },
    };
    ACTIVE_SLOT.store(slot, Ordering::Release);
    lanstream_shm::set_profile_slot(slot);
    if slot > 0 {
        // SAFETY: main() calls this before spawning app/worker threads or child processes.
        // Child Moonlight/tap DLLs inherit the slot through this environment variable.
        unsafe {
            std::env::set_var(PROFILE_ENV, slot.to_string());
            std::env::set_var(MULTI_PROFILE_ENV, "1");
        }
    }
    Ok(slot)
}

/// Active profile slot: 0 for a legacy no-argument launch, 1..=3 for explicit profiles.
pub fn active_slot() -> u8 {
    ACTIVE_SLOT.load(Ordering::Acquire)
}

/// Profiles 2 and 3 are the scoped profiles with separate data and kernel objects.
pub fn is_scoped() -> bool {
    active_slot() >= 2
}

fn base_appdata() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LANStream")
}

/// Profile 0/1 keep `%APPDATA%\LANStream`; profiles 2/3 use `profiles\pN`.
pub fn app_data_dir(slot: u8) -> PathBuf {
    let base = base_appdata();
    if (2..=MAX_PROFILE_SLOTS).contains(&slot) {
        base.join("profiles").join(format!("p{slot}"))
    } else {
        base
    }
}

/// Kernel mutex name for a slot. Legacy and profile 1 intentionally share the same
/// mutex (they own the same data), while profiles 2 and 3 are independent.
pub fn instance_mutex_name(slot: u8) -> String {
    let base = "Local\\LANStream_SingleInstance_v1";
    if (2..=MAX_PROFILE_SLOTS).contains(&slot) {
        format!("{base}_p{slot}")
    } else {
        base.to_owned()
    }
}

/// Visible window title. The legacy no-argument launch keeps the original title.
pub fn window_title(slot: u8) -> String {
    if slot == 0 {
        "LANStream".to_owned()
    } else {
        format!("LANStream [P{slot}]")
    }
}

/// Default LANStream audio render route for a fresh profile.
/// - P1/legacy: `mic_auto` -> Voicemeeter AUX -> B2 (existing behaviour).
/// - P2: VB-CABLE input/output (independent, no Voicemeeter strip needed).
/// - P3: Voicemeeter VAIO3 -> B3 (requires Voicemeeter Potato).
pub fn default_audio_device(slot: u8) -> &'static str {
    match slot {
        2 => "CABLE Input (VB-Audio Virtual Cable)",
        3 => "Voicemeeter VAIO3 Input (VB-Audio Voicemeeter VAIO)",
        _ => "mic_auto",
    }
}

/// Default recordings folder suffix for profiles 2/3; P1 keeps the legacy folder.
pub fn record_profile_subfolder(slot: u8) -> Option<String> {
    (2..=MAX_PROFILE_SLOTS)
        .contains(&slot)
        .then(|| format!("P{slot}"))
}

fn copy_moonlight_tree(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("Không tạo được thư mục Moonlight riêng {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("Không đọc được {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("Lỗi duyệt {}: {e}", src.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        let target = dst.join(&name);
        if path.is_dir() {
            // Writable/stateful folders are deliberately not copied from profile 1.
            // Profiles 2/3 start with a clean Moonlight config and cache.
            if matches!(
                name_str.as_ref(),
                "Moonlight Game Streaming Project" | "cache" | "boxart" | "qmlcache"
            ) {
                continue;
            }
            copy_moonlight_tree(&path, &target)?;
        } else if path.is_file() {
            if name_str.ends_with(".log") || name_str.starts_with("Moonlight-") {
                continue;
            }
            std::fs::copy(&path, &target).map_err(|e| {
                format!(
                    "Không sao chép được Moonlight {} -> {}: {e}",
                    path.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Returns the Moonlight executable to use for the active profile.
///
/// Legacy/profile 1 uses the shared vendor copy. Profiles 2/3 receive a private
/// Moonlight directory (portable.dat + fresh Moonlight.ini + own cache/logs), so
/// concurrent pairing/streaming never rewrites another profile's host list,
/// client certificate or portable settings, and the tap DLL can be updated
/// without touching the copy used by a running legacy profile.
pub fn prepare_moonlight_runtime(vendor_exe: &std::path::Path) -> Result<PathBuf, String> {
    let slot = active_slot();
    if !(2..=MAX_PROFILE_SLOTS).contains(&slot) {
        return Ok(vendor_exe.to_path_buf());
    }
    if !vendor_exe.is_file() {
        return Err(format!(
            "Không tìm thấy Moonlight nguồn: {}",
            vendor_exe.display()
        ));
    }
    let src_dir = vendor_exe
        .parent()
        .ok_or_else(|| "Đường dẫn Moonlight không có thư mục cha".to_owned())?;
    let exe_name = vendor_exe
        .file_name()
        .ok_or_else(|| "Đường dẫn Moonlight không có tên tệp".to_owned())?;
    let dst_dir = app_data_dir(slot).join("moonlight-runtime");
    let dst_exe = dst_dir.join(exe_name);
    if !dst_exe.is_file() {
        copy_moonlight_tree(src_dir, &dst_dir)?;
    }
    // portable.dat is what makes Moonlight keep its INI/cache beside the cwd.
    let portable = dst_dir.join("portable.dat");
    if !portable.is_file() {
        std::fs::write(&portable, b"1\r\n")
            .map_err(|e| format!("Không tạo được portable.dat: {e}"))?;
    }
    if !dst_exe.is_file() {
        return Err(format!(
            "Bản Moonlight riêng cho P{slot} không có tệp chạy: {}",
            dst_exe.display()
        ));
    }
    Ok(dst_exe)
}

/// Serializes tests that mutate the process-wide active profile slot / APPDATA,
/// so parallel test threads in `src/main.rs` never observe a half-switched slot.
#[cfg(test)]
pub(crate) static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod runtime_tests {
    use super::*;

    #[test]
    fn private_moonlight_copy_excludes_state_and_has_portable_marker() {
        let _guard = TEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("lanstream-profile-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vendor = root.join("vendor-moonlight");
        std::fs::create_dir_all(vendor.join("Moonlight Game Streaming Project")).unwrap();
        std::fs::create_dir_all(vendor.join("platforms")).unwrap();
        std::fs::create_dir_all(vendor.join("cache")).unwrap();
        std::fs::write(vendor.join("Moonlight.exe"), b"exe").unwrap();
        std::fs::write(vendor.join("portable.dat"), b"1\r\n").unwrap();
        std::fs::write(vendor.join("platforms/qwindows.dll"), b"dll").unwrap();
        std::fs::write(vendor.join("Moonlight Game Streaming Project/Moonlight.ini"), b"secret").unwrap();
        std::fs::write(vendor.join("cache/stale.bin"), b"cache").unwrap();
        std::fs::write(vendor.join("Moonlight-2026.log"), b"log").unwrap();
        let appdata = root.join("appdata");
        std::fs::create_dir_all(&appdata).unwrap();
        let old_appdata = std::env::var_os("APPDATA");
        let old_slot = std::env::var_os(PROFILE_ENV);
        // SAFETY: serialized by ENV_LOCK in this test module; only this test reads APPDATA.
        unsafe {
            std::env::set_var("APPDATA", &appdata);
            std::env::set_var(PROFILE_ENV, "2");
        }
        ACTIVE_SLOT.store(2, Ordering::Release);
        let exe = prepare_moonlight_runtime(&vendor.join("Moonlight.exe")).unwrap();
        let expect = app_data_dir(2).join("moonlight-runtime").join("Moonlight.exe");
        assert_eq!(exe, expect);
        assert!(exe.is_file());
        assert!(exe.parent().unwrap().join("portable.dat").is_file());
        assert!(exe.parent().unwrap().join("platforms/qwindows.dll").is_file());
        assert!(!exe.parent().unwrap().join("Moonlight Game Streaming Project").exists());
        assert!(!exe.parent().unwrap().join("cache").exists());
        assert!(!exe.parent().unwrap().join("Moonlight-2026.log").exists());
        ACTIVE_SLOT.store(0, Ordering::Release);
        unsafe {
            match old_slot {
                Some(v) => std::env::set_var(PROFILE_ENV, v),
                None => std::env::remove_var(PROFILE_ENV),
            }
            match old_appdata {
                Some(v) => std::env::set_var("APPDATA", v),
                None => std::env::remove_var("APPDATA"),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> impl Iterator<Item = String> + use<> {
        items
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn profile_argument_accepts_all_forms_and_caps_at_three() {
        assert_eq!(parse_profile_arg(args(&[])), Ok(None));
        assert_eq!(parse_profile_arg(args(&["--profile=1"])), Ok(Some(1)));
        assert_eq!(parse_profile_arg(args(&["--profile", "2"])), Ok(Some(2)));
        assert_eq!(parse_profile_arg(args(&["--profile=P3"])), Ok(Some(3)));
        assert_eq!(
            parse_profile_arg(args(&["--mode=receiver", "--profile=2"])),
            Ok(Some(2))
        );
        assert!(parse_profile_arg(args(&["--profile=0"])).is_err());
        assert!(parse_profile_arg(args(&["--profile=4"])).is_err());
        assert!(parse_profile_arg(args(&["--profile=abc"])).is_err());
        assert!(parse_profile_arg(args(&["--profile"])).is_err());
    }

    #[test]
    fn profile_data_dirs_and_mutexes_keep_legacy_and_isolate_scoped_profiles() {
        let legacy = app_data_dir(0);
        assert_eq!(legacy, app_data_dir(1));
        assert_eq!(legacy.file_name().unwrap(), "LANStream");
        let p2 = app_data_dir(2);
        let p3 = app_data_dir(3);
        assert_ne!(p2, legacy);
        assert_ne!(p2, p3);
        assert!(p2.ends_with("LANStream\\profiles\\p2"));
        assert!(p3.ends_with("LANStream\\profiles\\p3"));

        assert_eq!(instance_mutex_name(0), "Local\\LANStream_SingleInstance_v1");
        assert_eq!(instance_mutex_name(1), instance_mutex_name(0));
        assert_eq!(
            instance_mutex_name(2),
            "Local\\LANStream_SingleInstance_v1_p2"
        );
        assert_eq!(
            instance_mutex_name(3),
            "Local\\LANStream_SingleInstance_v1_p3"
        );
        assert_ne!(instance_mutex_name(2), instance_mutex_name(3));
    }

    #[test]
    fn profile_titles_and_audio_defaults_are_profile_specific() {
        assert_eq!(window_title(0), "LANStream");
        assert_eq!(window_title(1), "LANStream [P1]");
        assert_eq!(window_title(2), "LANStream [P2]");
        assert_eq!(window_title(3), "LANStream [P3]");
        assert_eq!(default_audio_device(0), "mic_auto");
        assert_eq!(default_audio_device(1), "mic_auto");
        assert!(default_audio_device(2).starts_with("CABLE Input"));
        assert!(default_audio_device(3).starts_with("Voicemeeter VAIO3 Input"));
        assert_eq!(record_profile_subfolder(0), None);
        assert_eq!(record_profile_subfolder(1), None);
        assert_eq!(record_profile_subfolder(2).as_deref(), Some("P2"));
        assert_eq!(record_profile_subfolder(3).as_deref(), Some("P3"));
    }
}
