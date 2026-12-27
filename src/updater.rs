use crate::win_native::{parse_http_url, winhttp_download_to_file, winhttp_https_get, CREATE_NO_WINDOW};
use std::cmp::Ordering as CmpOrdering;
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "namhbcf1/lanstream";

const MIN_INSTALLER_BYTES: u64 = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub download_url: String,
    pub sha256: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate(String),
    Available(ReleaseInfo),
    Offline(String),
}

// Pure safe Rust RFC 6234 SHA-256 implementation.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
                0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let off = i * 4;
            w[i] = u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = (self.total_bytes as u128).wrapping_mul(8) as u64;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }

        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            for byte in word.to_be_bytes() {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{byte:02x}");
            }
        }
        hex
    }
}

#[allow(dead_code)]
pub fn sha256_bytes_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Không mở được tệp để kiểm tra SHA-256 ({}): {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Lỗi đọc tệp kiểm tra SHA-256: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreId {
    Num(u64),
    Alpha(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<Vec<PreId>>,
}

fn parse_semver(raw: &str) -> Option<Semver> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next()?.trim();
    if without_build.is_empty() {
        return None;
    }

    let (core_str, pre_str) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };

    let mut nums = core_str.split('.');
    let major: u64 = nums.next()?.parse().ok()?;
    let minor: u64 = nums.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = nums.next().unwrap_or("0").parse().ok()?;
    if nums.next().is_some() {
        return None;
    }

    let pre = match pre_str {
        Some(p) => {
            if p.is_empty() {
                return None;
            }
            let mut ids = Vec::new();
            for part in p.split('.') {
                if part.is_empty() {
                    return None;
                }
                if part.chars().all(|c| c.is_ascii_digit()) {
                    ids.push(PreId::Num(part.parse().ok()?));
                } else {
                    ids.push(PreId::Alpha(part.to_ascii_lowercase()));
                }
            }
            Some(ids)
        }
        None => None,
    };

    Some(Semver {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_pre_ids(a: &[PreId], b: &[PreId]) -> CmpOrdering {
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = match (x, y) {
            (PreId::Num(nx), PreId::Num(ny)) => nx.cmp(ny),
            (PreId::Num(_), PreId::Alpha(_)) => CmpOrdering::Less,
            (PreId::Alpha(_), PreId::Num(_)) => CmpOrdering::Greater,
            (PreId::Alpha(ax), PreId::Alpha(ay)) => ax.cmp(ay),
        };
        if ord != CmpOrdering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    let core_ord = (cand.major, cand.minor, cand.patch).cmp(&(cur.major, cur.minor, cur.patch));
    if core_ord != CmpOrdering::Equal {
        return core_ord == CmpOrdering::Greater;
    }
    match (&cur.pre, &cand.pre) {
        (None, None) => false,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(a), Some(b)) => compare_pre_ids(b, a) == CmpOrdering::Greater,
    }
}

fn normalize_sha256_hex(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let stripped = if s.len() >= 7 && s[..7].eq_ignore_ascii_case("sha256:") {
        s[7..].trim()
    } else {
        s
    };
    if stripped.len() != 64 || !stripped.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Định dạng sha256 trong metadata phát hành không hợp lệ.".to_owned());
    }
    Ok(Some(stripped.to_ascii_lowercase()))
}

pub fn parse_latest_json(json: &str) -> Result<ReleaseInfo, String> {
    let val: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("latest.json không hợp lệ: {e}"))?;
    let raw_ver = val
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let version = raw_ver.trim_start_matches(['v', 'V']).to_owned();
    if version.is_empty() || parse_semver(&version).is_none() {
        return Err("latest.json thiếu trường version hợp lệ.".to_owned());
    }

    let tag = val
        .get("tag")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("v{version}"));

    let download_url = val
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if download_url.is_empty() {
        return Err("latest.json thiếu URL tải xuống.".to_owned());
    }
    parse_http_url(&download_url)?;

    let sha256 = normalize_sha256_hex(val.get("sha256").and_then(|v| v.as_str()))?;
    let size_bytes = val.get("size").and_then(|v| v.as_u64());

    Ok(ReleaseInfo {
        version,
        tag,
        download_url,
        sha256,
        size_bytes,
    })
}

pub fn parse_github_release_api_json(json: &str) -> Result<ReleaseInfo, String> {
    let val: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("Phản hồi GitHub API không hợp lệ: {e}"))?;
    if val.get("draft").and_then(|v| v.as_bool()) == Some(true) {
        return Err("Bản phát hành đang ở trạng thái nháp.".to_owned());
    }

    let raw_tag = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let version = raw_tag.trim_start_matches(['v', 'V']).to_owned();
    if version.is_empty() || parse_semver(&version).is_none() {
        return Err("GitHub release thiếu tag_name hợp lệ.".to_owned());
    }
    let tag = if raw_tag.is_empty() {
        format!("v{version}")
    } else {
        raw_tag.to_owned()
    };

    let assets = val
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "GitHub release không có danh sách tệp tải.".to_owned())?;

    let mut chosen: Option<(i32, String, Option<u64>, Option<String>)> = None;
    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let url = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let is_exe = name.to_ascii_lowercase().ends_with(".exe")
            || url.to_ascii_lowercase().ends_with(".exe");
        if !is_exe || parse_http_url(url).is_err() {
            continue;
        }

        let low_name = name.to_ascii_lowercase();
        let score = if low_name.contains("lanstream") && low_name.contains("setup") {
            3
        } else if low_name.contains("setup") {
            2
        } else {
            1
        };
        let size_bytes = asset.get("size").and_then(|v| v.as_u64());
        let sha256 = normalize_sha256_hex(asset.get("digest").and_then(|v| v.as_str()))
            .ok()
            .flatten();

        if chosen.as_ref().map(|c| score > c.0).unwrap_or(true) {
            chosen = Some((score, url.to_owned(), size_bytes, sha256));
        }
    }

    let (_, download_url, size_bytes, sha256) =
        chosen.ok_or_else(|| "GitHub release chưa có tệp cài đặt .exe.".to_owned())?;

    Ok(ReleaseInfo {
        version,
        tag,
        download_url,
        sha256,
        size_bytes,
    })
}

pub fn check_github_update() -> UpdateCheckOutcome {
    let manifest_url =
        format!("https://github.com/{GITHUB_REPO}/releases/latest/download/latest.json");
    let primary_res = match winhttp_https_get(&manifest_url, 3500) {
        Ok((200, body)) => parse_latest_json(&body),
        Ok((status, _)) => Err(format!("latest.json trả về HTTP {status}")),
        Err(e) => Err(e),
    };

    let info = match primary_res {
        Ok(info) => info,
        Err(primary_err) => {
            let api_url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
            let fallback_res = match winhttp_https_get(&api_url, 4000) {
                Ok((200, body)) => parse_github_release_api_json(&body),
                Ok((status, _)) => Err(format!("GitHub API trả về HTTP {status}")),
                Err(e) => Err(e),
            };
            match fallback_res {
                Ok(info) => info,
                Err(fallback_err) => {
                    return UpdateCheckOutcome::Offline(format!("{primary_err}; {fallback_err}"));
                }
            }
        }
    };

    if is_newer_version(APP_VERSION, &info.version) {
        UpdateCheckOutcome::Available(info)
    } else {
        UpdateCheckOutcome::UpToDate(info.version)
    }
}

fn sanitize_version_for_filename(version: &str) -> String {
    let cleaned: String = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() {
        "latest".to_owned()
    } else {
        cleaned
    }
}

fn download_update_installer_with_min_size(
    info: &ReleaseInfo,
    min_size_bytes: u64,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let safe_ver = sanitize_version_for_filename(&info.version);
    let dest = std::env::temp_dir().join(format!("LANStream-Setup-v{safe_ver}.exe"));
    let downloaded = winhttp_download_to_file(&info.download_url, &dest, 30_000, on_progress)?;

    if downloaded < min_size_bytes {
        let _ = fs::remove_file(&dest);
        return Err(format!(
            "Tệp cài đặt tải về quá nhỏ ({downloaded} bytes < {min_size_bytes} bytes)."
        ));
    }
    if let Some(expected_sz) = info.size_bytes {
        if downloaded != expected_sz {
            let _ = fs::remove_file(&dest);
            return Err(format!(
                "Kích thước tệp cài đặt không khớp ({downloaded} != {expected_sz} bytes)."
            ));
        }
    }

    let mut header = [0u8; 2];
    let hdr_ok = File::open(&dest)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && &header == b"MZ";
    if !hdr_ok {
        let _ = fs::remove_file(&dest);
        return Err("Tệp tải về không phải bộ cài đặt Windows PE hợp lệ (thiếu MZ).".to_owned());
    }

    if let Some(ref expected_raw) = info.sha256 {
        let expected = expected_raw.trim();
        if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
            let _ = fs::remove_file(&dest);
            return Err("Mã SHA-256 trong thông tin bản cập nhật không hợp lệ.".to_owned());
        }
        let actual = match sha256_file_hex(&dest) {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_file(&dest);
                return Err(e);
            }
        };
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(&dest);
            return Err(format!(
                "Kiểm tra SHA-256 thất bại (kỳ vọng {}, thực tế {}). Đã xóa tệp tải về.",
                expected.to_ascii_lowercase(),
                actual
            ));
        }
    }

    Ok(dest)
}

pub fn download_update_installer(
    info: &ReleaseInfo,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    download_update_installer_with_min_size(info, MIN_INSTALLER_BYTES, on_progress)
}

fn normalize_install_dir_for_nsis(dir: &Path) -> Result<String, String> {
    let raw = dir.to_string_lossy();
    let trimmed = if raw.len() > 3 {
        raw.trim_end_matches(['\\', '/'])
    } else {
        raw.as_ref()
    };
    if trimmed.is_empty() || trimmed.contains(['\r', '\n', '"']) {
        return Err("Thư mục cài đặt đích không hợp lệ.".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn build_apply_update_cmd(installer_path: &Path, target_install_dir: &Path) -> Result<String, String> {
    let inst = installer_path.to_string_lossy();
    if inst.is_empty() || inst.contains(['\r', '\n', '"', '\'']) {
        return Err("Đường dẫn bộ cài đặt cập nhật không hợp lệ.".to_owned());
    }
    let dir_unquoted = normalize_install_dir_for_nsis(target_install_dir)?;
    if dir_unquoted.contains('\'') {
        return Err("Thư mục cài đặt đích không hợp lệ.".to_owned());
    }
    let exe_path = Path::new(&dir_unquoted).join("LANStream.exe");
    let exe_str = exe_path.to_string_lossy();

    // Use PowerShell Start-Process so UAC elevation works cleanly when RequestExecutionLevel is highest,
    // while keeping NSIS's `/D=` unquoted as the final argument.
    Ok(format!(
        "@echo off\r\nping 127.0.0.1 -n 3 >nul\r\npowershell.exe -NoProfile -WindowStyle Hidden -Command \"Start-Process -FilePath '{inst}' -ArgumentList '/S /D={dir_unquoted}' -Wait\"\r\ndel /f /q \"{inst}\" >nul 2>&1\r\nif exist \"{exe_str}\" start \"\" \"{exe_str}\"\r\n(goto) 2>nul & del /f /q \"%~f0\"\r\n"
    ))
}

pub fn spawn_self_update_and_relaunch(
    installer_path: &Path,
    target_install_dir: &Path,
) -> Result<(), String> {
    if !installer_path.exists() {
        return Err(format!(
            "Không tìm thấy tệp cài đặt đã tải: {}",
            installer_path.display()
        ));
    }
    let script = build_apply_update_cmd(installer_path, target_install_dir)?;
    let cmd_path = std::env::temp_dir().join("lanstream_apply_update.cmd");
    fs::write(&cmd_path, script.as_bytes())
        .map_err(|e| format!("Không ghi được script tự động cập nhật: {e}"))?;

    Command::new("cmd.exe")
        .arg("/C")
        .arg(&cmd_path)
        // CREATE_NO_WINDOW alone keeps cmd.exe/powershell hidden. Do NOT add
        // DETACHED_PROCESS here: Windows ignores CREATE_NO_WINDOW when combined
        // with it, which made a cmd window flash on every self-update.
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Không khởi chạy được trình cài đặt cập nhật: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn sha256_matches_nist_vectors_and_streaming_file() {
        assert_eq!(
            sha256_bytes_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // Multi-chunk (> 64 KB) streaming file check.
        let mut payload = vec![0x5Au8; 140_000];
        payload[0] = b'M';
        payload[1] = b'Z';
        let expected = sha256_bytes_hex(&payload);
        let tmp_file = std::env::temp_dir().join(format!("lanstream_sha_test_{}.bin", std::process::id()));
        fs::write(&tmp_file, &payload).unwrap();
        let actual = sha256_file_hex(&tmp_file).unwrap();
        let _ = fs::remove_file(&tmp_file);
        assert_eq!(actual, expected);
    }

    #[test]
    fn semver_is_newer_version_matrix() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.0.0", "1.1.0"));
        assert!(is_newer_version("1.0.0", "2.0.0"));
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(!is_newer_version("1.0.0", "V1.0.0"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));
        assert!(!is_newer_version("1.0.0", "1.0.0-beta.1"));
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.2"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0-beta.2"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.0.0-rc.1", "1.0.0-beta.9"));
        assert!(is_newer_version("1.0.0", "1.0.1-rc.1"));
        assert!(!is_newer_version("1.0.0", "invalid"));
    }

    #[test]
    fn parses_latest_json_and_github_release_api_json() {
        let valid_sha = "a".repeat(64);
        let latest_json = format!(
            r#"{{"version":"1.2.3","tag":"v1.2.3","url":"https://github.com/namhbcf1/lanstream/releases/download/v1.2.3/LANStream-Setup-1.2.3.exe","sha256":"{}","size":56115645}}"#,
            valid_sha.to_uppercase()
        );
        let parsed = parse_latest_json(&latest_json).unwrap();
        assert_eq!(parsed.version, "1.2.3");
        assert_eq!(parsed.tag, "v1.2.3");
        assert_eq!(parsed.sha256.as_deref(), Some(valid_sha.as_str()));
        assert_eq!(parsed.size_bytes, Some(56_115_645));

        let minimal_latest = r#"{"version":"v1.0.1","url":"https://github.com/namhbcf1/lanstream/releases/download/v1.0.1/LANStream-Setup-1.0.1.exe"}"#;
        let parsed_min = parse_latest_json(minimal_latest).unwrap();
        assert_eq!(parsed_min.version, "1.0.1");
        assert_eq!(parsed_min.tag, "v1.0.1");
        assert_eq!(parsed_min.sha256, None);

        let gh_api_json = format!(
            r#"{{
                "tag_name": "v1.3.0",
                "draft": false,
                "assets": [
                    {{"name": "latest.json", "browser_download_url": "https://github.com/namhbcf1/lanstream/releases/download/v1.3.0/latest.json", "size": 300}},
                    {{"name": "LANStream-Setup-1.3.0.exe", "browser_download_url": "https://github.com/namhbcf1/lanstream/releases/download/v1.3.0/LANStream-Setup-1.3.0.exe", "size": 58000000, "digest": "sha256:{valid_sha}"}}
                ]
            }}"#
        );
        let gh_parsed = parse_github_release_api_json(&gh_api_json).unwrap();
        assert_eq!(gh_parsed.version, "1.3.0");
        assert_eq!(gh_parsed.tag, "v1.3.0");
        assert!(gh_parsed.download_url.ends_with("LANStream-Setup-1.3.0.exe"));
        assert_eq!(gh_parsed.sha256.as_deref(), Some(valid_sha.as_str()));
        assert_eq!(gh_parsed.size_bytes, Some(58_000_000));

        assert!(parse_latest_json(r#"{"version":"1.0.1","url":"http://example.com/setup.exe"}"#).is_err());
        assert!(parse_github_release_api_json(r#"{"tag_name":"v1.0.1","assets":[]}"#).is_err());
    }

    #[test]
    fn loopback_download_verifies_mz_and_sha256_and_rejects_mismatch() {
        let mut pe_bytes = vec![0x90u8; 70_000];
        pe_bytes[0] = b'M';
        pe_bytes[1] = b'Z';
        let expected_sha = sha256_bytes_hex(&pe_bytes);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload_arc = Arc::new(pe_bytes);
        let srv_payload = Arc::clone(&payload_arc);

        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let req_txt = String::from_utf8_lossy(&req_buf);
                if req_txt.contains("GET /bad-mz.exe") {
                    let bad_body = b"NOT_AN_EXE_PAYLOAD";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bad_body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(bad_body);
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        srv_payload.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&srv_payload);
                }
            }
        });

        let ver_tag = format!("99.0.1-test{}", std::process::id());
        let expected_dest = std::env::temp_dir().join(format!("LANStream-Setup-v{ver_tag}.exe"));
        let _ = fs::remove_file(&expected_dest);

        // 1. Valid multi-chunk (>64KB) MZ + uppercase SHA-256 download succeeds.
        let progress_calls = Arc::new(Mutex::new(Vec::<(u64, Option<u64>)>::new()));
        let pc_cb = Arc::clone(&progress_calls);
        let good_info = ReleaseInfo {
            version: ver_tag.clone(),
            tag: format!("v{ver_tag}"),
            download_url: format!("http://127.0.0.1:{port}/LANStream-Setup.exe"),
            sha256: Some(expected_sha.to_uppercase()),
            size_bytes: Some(payload_arc.len() as u64),
        };
        let path = download_update_installer(&good_info, &move |dl, tot| {
            pc_cb.lock().unwrap().push((dl, tot));
        })
        .expect("Valid loopback download should pass MZ + SHA-256 verification");
        assert_eq!(path, expected_dest);
        assert!(path.exists());
        assert!(!path.with_extension("part").exists());
        {
            let calls = progress_calls.lock().unwrap();
            assert!(!calls.is_empty());
            assert_eq!(calls.last().copied(), Some((payload_arc.len() as u64, Some(payload_arc.len() as u64))));
        }
        let _ = fs::remove_file(&path);

        // 2. SHA-256 mismatch must fail and delete the downloaded file.
        let bad_sha_info = ReleaseInfo {
            version: ver_tag.clone(),
            tag: format!("v{ver_tag}"),
            download_url: format!("http://127.0.0.1:{port}/LANStream-Setup.exe"),
            sha256: Some("0".repeat(64)),
            size_bytes: Some(payload_arc.len() as u64),
        };
        let err = download_update_installer(&bad_sha_info, &|_, _| {})
            .expect_err("SHA-256 mismatch must be rejected");
        assert!(err.contains("SHA-256"));
        assert!(!expected_dest.exists());
        assert!(!expected_dest.with_extension("part").exists());

        // 3. Non-MZ payload rejected even with relaxed test min size.
        let bad_mz_info = ReleaseInfo {
            version: ver_tag,
            tag: "vtest".to_owned(),
            download_url: format!("http://127.0.0.1:{port}/bad-mz.exe"),
            sha256: None,
            size_bytes: None,
        };
        let mz_err = download_update_installer_with_min_size(&bad_mz_info, 1, &|_, _| {})
            .expect_err("Missing MZ header must be rejected");
        assert!(mz_err.contains("MZ"));
        assert!(!expected_dest.exists());

        let _ = srv.join();
    }

    #[test]
    fn build_update_script_places_unquoted_d_last() {
        let inst = Path::new(r"C:\Temp\LANStream-Setup-v1.1.0.exe");
        let dir = Path::new(r"C:\Users\Player Name\AppData\Local\Programs\LANStream\");
        let cmd = build_apply_update_cmd(inst, dir).unwrap();
        assert!(cmd.contains("ping 127.0.0.1 -n 3 >nul"));
        assert!(cmd.contains(
            r"Start-Process -FilePath 'C:\Temp\LANStream-Setup-v1.1.0.exe' -ArgumentList '/S /D=C:\Users\Player Name\AppData\Local\Programs\LANStream' -Wait"
        ));
        assert!(!cmd.contains(r#"/D=""#));
        assert!(cmd.contains(
            r#"start "" "C:\Users\Player Name\AppData\Local\Programs\LANStream\LANStream.exe""#
        ));
    }
}
