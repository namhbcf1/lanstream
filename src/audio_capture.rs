//! Thu âm thanh trên Windows bằng WASAPI loopback.
//!
//! - [`CaptureTarget::System`]: loopback thiết bị phát mặc định (toàn bộ âm thanh máy).
//! - [`CaptureTarget::Process`]: process loopback (Windows 10 2004+, build 19041+), thu âm thanh
//!   của đúng cây tiến trình ứng dụng (tiến trình đích + các tiến trình con), không lẫn âm thanh
//!   của ứng dụng khác.
//!
//! Đầu ra luôn là PCM f32 48 kHz stereo, chia đúng từng khối 480 frame (10 ms) = 960 float.
//! Khi nguồn không có dữ liệu (im lặng), bộ thu vẫn phát khối im lặng để giữ nhịp đồng hồ ổn định
//! cho bộ trộn phía sau.
//!
//! Chỉ dùng cho Windows; không có mục đích sử dụng trên nền tảng khác.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{Interface, IUnknown, GUID, HRESULT, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

/// Sample rate of the emitted PCM stream (Hz).
const OUT_RATE: u32 = 48_000;
/// Frames per emitted block (10 ms at 48 kHz).
const CHUNK_FRAMES: usize = 480;
/// Floats per emitted block: 480 frames × 2 channels.
const CHUNK_FLOATS: usize = CHUNK_FRAMES * 2;
/// Upper bound of the converted-frame queue (2 s). Older frames are dropped if a slow consumer
/// lets the queue grow beyond this, keeping latency bounded.
const MAX_QUEUED_FRAMES: usize = OUT_RATE as usize * 2;
/// Shared-mode buffer duration: 100 ms in 100 ns units.
const BUFFER_DURATION_HNS: i64 = 1_000_000;
/// How long to wait for the process-loopback activation callback.
const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(4_000);
/// How long `LoopbackCapture::start` waits for the capture thread to finish initializing.
const START_TIMEOUT: Duration = Duration::from_millis(4_500);
/// Upper bound for joining the capture thread in `stop()`/`Drop`.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `VT_BLOB` — the activation parameter blob used by process loopback.
const VT_BLOB: u16 = 65;

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` {00000003-0000-0010-8000-00aa00389b71}.
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
/// `KSDATAFORMAT_SUBTYPE_PCM` {00000001-0000-0010-8000-00aa00389b71}.
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Một ứng dụng đang có phiên âm thanh trên thiết bị phát mặc định.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioAppSession {
    pub pid: u32,
    /// Tên tệp thực thi, chữ thường, không có đường dẫn, ví dụ `"chrome.exe"`.
    pub exe: String,
    /// Tên thân thiện để hiển thị trên giao diện, ví dụ `"Google Chrome"`; luôn không rỗng.
    pub label: String,
}

/// Nguồn âm thanh cần thu.
#[derive(Clone, Debug)]
pub enum CaptureTarget {
    /// Loopback thiết bị phát mặc định (toàn bộ âm thanh máy).
    System,
    /// Process loopback: tiến trình đích và toàn bộ tiến trình con của nó.
    Process(u32),
}

/// Bộ thu âm thanh chạy trên một luồng riêng. Gọi [`LoopbackCapture::stop`] hoặc bỏ rơi (Drop)
/// để dừng; việc dừng có giới hạn thời gian (≤ 1 giây) và an toàn khi gọi lặp lại.
pub struct LoopbackCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    label: String,
}

impl LoopbackCapture {
    /// Khởi tạo và bắt đầu thu. Trả về lỗi (tiếng Việt) nếu không khởi tạo được thiết bị/bộ thu
    /// (ví dụ ứng dụng đã thoát hoặc process loopback không khả dụng).
    ///
    /// `on_audio` được gọi liên tục với các khối 48 kHz stereo f32 interleaved, đúng 480 frame
    /// (960 float) mỗi khối, kể cả khi im lặng. `on_log` nhận trạng thái/lỗi ngắn gọn bằng
    /// tiếng Việt.
    pub fn start(
        target: CaptureTarget,
        on_audio: Arc<dyn Fn(&[f32]) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        if let CaptureTarget::Process(pid) = target {
            if pid == 0 {
                return Err("PID ứng dụng không hợp lệ (0)".to_owned());
            }
        }
        let label = target_label_for(&target);
        let stop = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let thread_stop = Arc::clone(&stop);
        let thread_label = label.clone();
        let handle = thread::Builder::new()
            .name("lanstream-audio-capture".to_owned())
            .spawn(move || {
                capture_thread(target, thread_stop, on_audio, on_log, init_tx, thread_label);
            })
            .map_err(|e| format!("Không tạo được luồng thu âm thanh: {e}"))?;

        match init_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                stop,
                handle: Some(handle),
                label,
            }),
            Ok(Err(msg)) => {
                // Luồng đã gửi lỗi và đang kết thúc; tách luồng để không chặn người gọi.
                drop(handle);
                Err(msg)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                drop(handle);
                Err("Hết thời gian khởi tạo thu âm thanh (quá 4,5 giây)".to_owned())
            }
        }
    }

    pub fn finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Dừng thu và chờ luồng kết thúc tối đa 1 giây. Gọi nhiều lần vẫn an toàn.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
            // Quá hạn: bỏ handle (tách luồng). Luồng sẽ tự thoát ở vòng lặp kế tiếp khi thấy cờ stop.
        }
    }

    /// Nhãn tiếng Việt mô tả nguồn đang thu, ví dụ `"Toàn bộ âm thanh máy"` hoặc
    /// `"chrome.exe (PID 1234)"`.
    pub fn target_label(&self) -> String {
        self.label.clone()
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Liệt kê các ứng dụng người dùng có thể chọn để thu âm thanh.
///
/// Danh sách là hợp của hai nguồn:
/// 1. các ứng dụng đang có phiên âm thanh (render) trên thiết bị phát mặc định — kể cả phiên
///    `Inactive`, chỉ bỏ phiên `Expired`; và
/// 2. các tiến trình đang sở hữu cửa sổ cấp cao nhất nhìn thấy được (kể cả cửa sổ đang thu nhỏ)
///    có tiêu đề — nhờ vậy game/ứng dụng chưa phát âm thanh lúc mở danh sách vẫn chọn được.
///
/// Bỏ qua system sounds (PID 0), PID 4, tiến trình của chính LANStream, tiến trình ở phiên
/// Windows khác (session 0/dịch vụ), các tiến trình hệ thống/vỏ shell và tiêu đề cửa sổ chung
/// chung. Gộp theo tên tệp thực thi (chữ thường): nếu cùng exe vừa có phiên âm thanh vừa có cửa
/// sổ thì giữ PID đang sở hữu phiên âm thanh (thu được ngay); nếu chỉ có cửa sổ thì lấy PID nhỏ
/// nhất. Nhãn: tên thân thiện đã biết (Google Chrome, VALORANT, …) nếu có; nếu exe lạ thì ưu tiên
/// tiêu đề cửa sổ đã làm sạch; cuối cùng mới đến tên suy ra từ exe. Kết quả sắp xếp theo nhãn.
pub fn list_audio_apps() -> Vec<AudioAppSession> {
    let _com = ComGuard::mta();
    let processes = process_executables();
    if processes.is_empty() {
        return Vec::new();
    }
    let own_pid = std::process::id();
    let own_session = process_session_id(own_pid);

    // 1. Owners of live render audio sessions (enumeration may fail: the window list still works).
    let mut sessions: Vec<(u32, String)> = Vec::new();
    let mut active = Vec::new();
    if let Ok(session_pids) = unsafe { render_sessions() } {
        for (pid,playing) in session_pids {
            if playing {active.push(pid);}
            if pid == 0 || pid == own_pid || !in_own_session(pid, own_session) {
                continue;
            }
            if let Some(exe) = processes.get(&pid) {
                sessions.push((pid, exe.clone()));
            }
        }
    }

    // 2. Processes that own a visible, titled top-level window (including minimized windows).
    let mut windows: Vec<(u32, String, String)> = Vec::new();
    for (pid, title) in enumerate_visible_windows() {
        if pid == 0 || pid == own_pid || !in_own_session(pid, own_session) {
            continue;
        }
        if let Some(exe) = processes.get(&pid) {
            windows.push((pid, exe.clone(), title));
        }
    }

    let mut apps = merge_app_sources(&sessions, &windows, own_pid);
    for app in &mut apps {
        if let Some(pid) = sessions.iter().filter(|(pid,name)| active.contains(pid) && name.eq_ignore_ascii_case(&app.exe)).map(|(pid,_)| *pid).min() {
            app.pid=pid;
        }
    }
    apps.sort_by_key(|app| !active.contains(&app.pid));
    apps
}

/// Tìm PID đang chạy theo tên tệp thực thi (không phân biệt hoa thường, có hoặc không có `.exe`).
///
/// Ưu tiên tiến trình đang sở hữu phiên âm thanh (theo [`list_audio_apps`]); nếu không có thì lấy
/// tiến trình khớp đầu tiên (PID nhỏ nhất) từ ảnh chụp danh sách tiến trình.
#[cfg(test)]
pub fn find_pid_by_exe(exe: &str) -> Option<u32> {
    resolve_process(exe,None)
}

// ---------------------------------------------------------------------------
// COM helpers
// ---------------------------------------------------------------------------

/// Giữ một lần `CoInitializeEx` MTA và tự `CoUninitialize` khi rơi.
struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK / S_FALSE: phải gọi CoUninitialize. RPC_E_CHANGED_MODE: không được gọi.
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

fn hr_text(hr: HRESULT) -> String {
    let message = windows::core::Error::from(hr).message();
    format!("{} (0x{:08X})", message.trim(), hr.0 as u32)
}

fn log_line(on_log: &(dyn Fn(String) + Send + Sync), message: String) {
    let _ = catch_unwind(AssertUnwindSafe(|| on_log(message)));
}

// ---------------------------------------------------------------------------
// Process list / names
// ---------------------------------------------------------------------------

/// Ảnh chụp (PID, tên exe) của mọi tiến trình. Không cần quyền đặc biệt.
fn snapshot_processes() -> Vec<(u32, String)> {
    let mut processes = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return processes;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                if len > 0 && entry.th32ProcessID != 0 {
                    processes.push((
                        entry.th32ProcessID,
                        String::from_utf16_lossy(&entry.szExeFile[..len]),
                    ));
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    processes
}

fn process_executables() -> HashMap<u32, String> {
    snapshot_processes().into_iter().collect()
}

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dwprocessid: u32, psessionid: *mut u32) -> i32;
}

/// Windows session id của một tiến trình (`None` nếu tiến trình không còn tồn tại).
fn process_session_id(pid: u32) -> Option<u32> {
    let mut session = 0u32;
    let ok = unsafe { ProcessIdToSessionId(pid, &mut session) };
    if ok != 0 {
        Some(session)
    } else {
        None
    }
}

/// `pid` có chạy cùng phiên Windows với tiến trình hiện tại (desktop tương tác) không. Tiến trình
/// ở session 0/dịch vụ hoặc phiên đăng nhập khác bị loại khỏi danh sách chọn.
fn in_own_session(pid: u32, own_session: Option<u32>) -> bool {
    match own_session {
        Some(own) => process_session_id(pid) == Some(own),
        None => true,
    }
}

/// Các cửa sổ cấp cao nhất đang hiển thị (kể cả đang thu nhỏ) có tiêu đề: `(pid, tiêu đề)`.
///
/// Bỏ cửa sổ công cụ (`WS_EX_TOOLWINDOW`: overlay, palette nổi, helper ẩn) và cửa sổ không có
/// tiêu đề. `EnumWindows` chỉ duyệt desktop của phiên hiện tại nên cửa sổ session 0 không lọt vào.
fn enumerate_visible_windows() -> Vec<(u32, String)> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let windows = &mut *(lparam.0 as *mut Vec<(u32, String)>);
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
                return BOOL(1);
            }
            let length = GetWindowTextLengthW(hwnd);
            if length <= 0 {
                return BOOL(1);
            }
            let mut buffer = vec![0u16; length as usize + 1];
            let copied = GetWindowTextW(hwnd, &mut buffer);
            if copied <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&buffer[..copied as usize]);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0 {
                windows.push((pid, title));
            }
        }
        BOOL(1)
    }

    let mut windows: Vec<(u32, String)> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect),
            LPARAM(&mut windows as *mut Vec<(u32, String)> as isize),
        );
    }
    windows
}

/// Chuẩn hoá tên exe để so khớp: bỏ khoảng trắng/dấu ngoặc/đường dẫn, chữ thường, thêm `.exe`.
fn normalize_exe_name(input: &str) -> Option<String> {
    let mut name = input.trim().trim_matches('"').to_ascii_lowercase();
    if let Some(index) = name.rfind(['\\', '/']) {
        name = name[index + 1..].to_owned();
    }
    if name.is_empty() {
        return None;
    }
    if !name.ends_with(".exe") {
        name.push_str(".exe");
    }
    Some(name)
}

/// Tên thân thiện đã biết cho từng exe (khóa là tên exe chữ thường, có `.exe`).
///
/// Các tên này thắng tiêu đề cửa sổ để nhãn ổn định, dễ nhận ra (tiêu đề trang Chrome không thay
/// thế "Google Chrome"). Game/ứng dụng lạ không có trong bảng sẽ dùng tiêu đề cửa sổ.
const FRIENDLY_NAMES: &[(&str, &str)] = &[
    ("chrome.exe", "Google Chrome"),
    ("msedge.exe", "Microsoft Edge"),
    ("firefox.exe", "Firefox"),
    ("brave.exe", "Brave"),
    ("opera.exe", "Opera"),
    ("zalo.exe", "Zalo"),
    ("tiktoktp.exe", "tiktokTP"),
    ("tiktok live studio.exe", "TikTok LIVE Studio"),
    ("tiktok.exe", "TikTok"),
    ("mediasdk_server.exe", "MediaSDK Server"),
    ("spotify.exe", "Spotify"),
    ("discord.exe", "Discord"),
    ("telegram.exe", "Telegram"),
    ("vlc.exe", "VLC media player"),
    ("wmplayer.exe", "Windows Media Player"),
    ("music.ui.exe", "Media Player"),
    ("obs64.exe", "OBS Studio"),
    ("obs32.exe", "OBS Studio"),
    ("lanstream.exe", "LANStream"),
    ("teams.exe", "Microsoft Teams"),
    ("ms-teams.exe", "Microsoft Teams"),
    ("zoom.exe", "Zoom"),
    ("code.exe", "Visual Studio Code"),
    ("steam.exe", "Steam"),
    ("capcut.exe", "CapCut"),
    ("explorer.exe", "Windows Explorer"),
    ("taskmgr.exe", "Task Manager"),
    ("windowsterminal.exe", "Windows Terminal"),
    ("notepad.exe", "Notepad"),
    ("gamebar.exe", "Xbox Game Bar"),
    // Games (the friendly name is stable; window titles are kept for unknown exes).
    ("valorant-win64-shipping.exe", "VALORANT"),
    ("valorant.exe", "VALORANT"),
    ("tslgame.exe", "PUBG: BATTLEGROUNDS"),
    ("deltaforceclient-win64-shipping.exe", "Delta Force"),
    ("deltaforceclient.exe", "Delta Force"),
    ("cs2.exe", "Counter-Strike 2"),
    ("league of legends.exe", "League of Legends"),
    ("dota2.exe", "Dota 2"),
    ("gta5.exe", "Grand Theft Auto V"),
    ("r5apex.exe", "Apex Legends"),
    ("overwatch.exe", "Overwatch"),
    ("fortniteclient-win64-shipping.exe", "Fortnite"),
    ("genshinimpact.exe", "Genshin Impact"),
    ("yuanshen.exe", "Genshin Impact"),
    ("starrail.exe", "Honkai: Star Rail"),
    ("zenlesszonezero.exe", "Zenless Zone Zero"),
    ("narakabladepoint.exe", "Naraka: Bladepoint"),
    ("minecraft.windows.exe", "Minecraft"),
];

/// Độ dài tối đa (tính theo ký tự) của tiêu đề cửa sổ được dùng làm nhãn.
const MAX_WINDOW_TITLE_CHARS: usize = 60;

/// Nhãn thân thiện đã biết cho một exe (chữ thường, có `.exe`), nếu có trong bảng.
fn known_friendly_label(exe: &str) -> Option<&'static str> {
    FRIENDLY_NAMES
        .iter()
        .find(|(key, _)| *key == exe)
        .map(|(_, label)| *label)
}

/// Nhãn suy ra từ tên exe (dùng khi không có tiêu đề cửa sổ dùng được).
fn friendly_label(exe: &str) -> String {
    let lower = exe.to_ascii_lowercase();
    if let Some(label) = known_friendly_label(&lower) {
        return label.to_owned();
    }
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    let words: Vec<String> = stem
        .split(|c: char| c == '_' || c == '-' || c == ' ' || c == '.')
        .filter(|word| !word.is_empty())
        .map(capitalize_word)
        .collect();
    if words.is_empty() {
        if lower.is_empty() {
            "Ứng dụng".to_owned()
        } else {
            lower
        }
    } else {
        words.join(" ")
    }
}

/// Chọn nhãn cho một dòng trong bảng chọn: tên thân thiện đã biết > tiêu đề cửa sổ đã làm sạch >
/// tên suy ra từ exe.
fn choose_label(exe: &str, window_title: Option<&str>) -> String {
    if let Some(label) = known_friendly_label(exe) {
        return label.to_owned();
    }
    if let Some(title) = window_title.and_then(clean_window_title) {
        return title;
    }
    friendly_label(exe)
}

/// Tiến trình hệ thống / vỏ shell / helper không bao giờ là "ứng dụng" người dùng muốn chọn.
fn is_excluded_exe(exe: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "system",
        "system idle process",
        "registry",
        "memcompression",
        "secure system",
        "smss.exe",
        "csrss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "lsaiso.exe",
        "svchost.exe",
        "dwm.exe",
        "fontdrvhost.exe",
        "sihost.exe",
        "ctfmon.exe",
        "taskhostw.exe",
        "taskhost.exe",
        "spoolsv.exe",
        "audiodg.exe",
        "dllhost.exe",
        "applicationframehost.exe",
        "textinputhost.exe",
        "searchhost.exe",
        "searchapp.exe",
        "startmenuexperiencehost.exe",
        "shellexperiencehost.exe",
        "lockapp.exe",
        "runtimebroker.exe",
        "backgroundtaskhost.exe",
        "wudfhost.exe",
        "wmiprvse.exe",
        "conhost.exe",
        "dashost.exe",
        "smartscreen.exe",
        "securityhealthservice.exe",
        "securityhealthsystray.exe",
        "msmpeng.exe",
        "nissrv.exe",
        "lanstream.exe",
    ];
    EXCLUDED.contains(&exe)
}

/// Làm sạch tiêu đề cửa sổ để dùng làm nhãn: bỏ ký tự điều khiển, gộp khoảng trắng, loại tiêu đề
/// chung chung của vỏ shell/helper, cắt bớt tiêu đề quá dài còn [`MAX_WINDOW_TITLE_CHARS`] ký tự.
fn clean_window_title(raw: &str) -> Option<String> {
    const GENERIC_TITLES: &[&str] = &[
        "program manager",
        "default ime",
        "msctfime ui",
        "windows input experience",
        "microsoft text input application",
        "nvidia geforce overlay",
        "popuphost",
        "hidden window",
        "windows shell experience host",
        "immersive shell",
        "search",
        "start",
        "cortana",
        "action center",
        "task switching",
        "notification area",
    ];
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    if GENERIC_TITLES.contains(&cleaned.to_lowercase().as_str()) {
        return None;
    }
    if cleaned.chars().count() > MAX_WINDOW_TITLE_CHARS {
        let truncated: String = cleaned.chars().take(MAX_WINDOW_TITLE_CHARS - 1).collect();
        Some(format!("{}…", truncated.trim_end()))
    } else {
        Some(cleaned)
    }
}

/// Gộp hai nguồn ứng dụng thành danh sách đã khử trùng, có nhãn và sắp xếp (hàm thuần, có test).
///
/// - `sessions`: `(pid, exe)` của tiến trình đang sở hữu phiên âm thanh (render).
/// - `windows`: `(pid, exe, tiêu đề cửa sổ thô)` của tiến trình đang sở hữu cửa sổ cấp cao nhất
///   nhìn thấy được, có tiêu đề.
///
/// Khóa khử trùng là tên exe chữ thường. Với cùng một exe, PID đang sở hữu phiên âm thanh luôn
/// thắng PID chỉ có cửa sổ (thu được ngay); nhiều phiên thì lấy PID nhỏ nhất; chỉ có cửa sổ thì
/// lấy PID nhỏ nhất trong các cửa sổ. Bỏ PID 0, chính tiến trình hiện tại, exe hệ thống/vỏ shell
/// ([`is_excluded_exe`]) và tiêu đề chung chung ([`clean_window_title`]).
fn merge_app_sources(
    sessions: &[(u32, String)],
    windows: &[(u32, String, String)],
    own_pid: u32,
) -> Vec<AudioAppSession> {
    struct Winner {
        pid: u32,
        from_session: bool,
        window_title: Option<String>,
    }

    fn exe_key(pid: u32, exe_raw: &str, own_pid: u32) -> Option<String> {
        if pid == 0 || pid == own_pid {
            return None;
        }
        let exe = exe_raw.trim().to_ascii_lowercase();
        if exe.is_empty() || is_excluded_exe(&exe) {
            return None;
        }
        Some(exe)
    }

    let mut winners: HashMap<String, Winner> = HashMap::new();

    // 1. Audio-session owners first: they keep the PID (so capture works immediately) and the
    //    lowest PID wins for the same exe.
    for (pid, exe_raw) in sessions {
        let Some(exe) = exe_key(*pid, exe_raw, own_pid) else {
            continue;
        };
        winners
            .entry(exe)
            .and_modify(|winner| {
                winner.from_session = true;
                if *pid < winner.pid {
                    winner.pid = *pid;
                }
            })
            .or_insert(Winner {
                pid: *pid,
                from_session: true,
                window_title: None,
            });
    }

    // 2. Window owners: add apps that have no audio session yet, and provide a window title for
    //    the label when the exe has no known friendly name.
    for (pid, exe_raw, title_raw) in windows {
        let Some(exe) = exe_key(*pid, exe_raw, own_pid) else {
            continue;
        };
        let Some(title) = clean_window_title(title_raw) else {
            continue;
        };
        match winners.get_mut(&exe) {
            Some(winner) => {
                if !winner.from_session && *pid < winner.pid {
                    winner.pid = *pid;
                }
                if winner.window_title.is_none() {
                    winner.window_title = Some(title);
                }
            }
            None => {
                winners.insert(
                    exe,
                    Winner {
                        pid: *pid,
                        from_session: false,
                        window_title: Some(title),
                    },
                );
            }
        }
    }

    let mut apps: Vec<AudioAppSession> = winners
        .into_iter()
        .map(|(exe, winner)| {
            let label = choose_label(&exe, winner.window_title.as_deref());
            AudioAppSession {
                pid: winner.pid,
                exe,
                label,
            }
        })
        .collect();
    apps.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.exe.cmp(&b.exe))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    apps
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => {
            let mut out: String = first.to_uppercase().collect();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn pid_exe(pid: u32) -> Option<String> {
    snapshot_processes()
        .into_iter()
        .find(|(p, _)| *p == pid)
        .map(|(_, name)| name.to_ascii_lowercase())
        .filter(|name| !name.is_empty())
}

fn target_label_for(target: &CaptureTarget) -> String {
    match target {
        CaptureTarget::System => "Toàn bộ âm thanh máy".to_owned(),
        CaptureTarget::Process(pid) => match pid_exe(*pid) {
            Some(exe) => format!("{exe} (PID {pid})"),
            None => format!("PID {pid}"),
        },
    }
}

// ---------------------------------------------------------------------------
// WASAPI session enumeration
// ---------------------------------------------------------------------------

pub fn default_output_id() -> Option<String> {
    let _com = ComGuard::mta();
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = e.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let id = dev.GetId().ok()?;
        let name = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        name
    }
}

// Include games routed to USB/Bluetooth outputs even when the default output is HDMI.
unsafe fn render_sessions() -> Result<Vec<(u32,bool)>, String> {
    let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        .map_err(|e| e.to_string())?;
    let devices = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(|e| e.to_string())?;
    let mut result = Vec::new();
    for d in 0..devices.GetCount().unwrap_or(0) {
        let Ok(device) = devices.Item(d) else { continue };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
        for i in 0..sessions.GetCount().unwrap_or(0) {
            let Ok(control) = sessions.GetSession(i) else { continue };
            let Ok(state) = control.GetState() else { continue };
            if state == AudioSessionStateExpired { continue; }
            let Ok(ctrl) = control.cast::<IAudioSessionControl2>() else { continue };
            if let Ok(pid) = ctrl.GetProcessId() {
                result.push((pid, state == AudioSessionStateActive));
            }
        }
    }
    Ok(result)
}

fn choose_process(candidates: &[(u32,bool)], current: Option<u32>) -> Option<u32> {
    candidates.iter().min_by_key(|(pid,active)| (!active,Some(*pid)!=current,*pid)).map(|pair| pair.0)
}

pub fn has_render_session(pid:u32)->bool {
    let _com = ComGuard::mta();
    unsafe { render_sessions() }.is_ok_and(|sessions| sessions.contains(&(pid,true)))
}
pub fn resolve_process(exe: &str, current: Option<u32>) -> Option<u32> {
    let wanted = normalize_exe_name(exe)?;
    let own = std::process::id();
    let session = process_session_id(own);
    let _com = ComGuard::mta();
    let sessions = unsafe {render_sessions()}.unwrap_or_default();
    let candidates: Vec<_> = snapshot_processes().into_iter()
        .filter(|(pid,name)| *pid != 0 && *pid != own && name.eq_ignore_ascii_case(&wanted) && in_own_session(*pid,session))
        .map(|(pid,_)| (pid,sessions.contains(&(pid,true)))).collect();
    choose_process(&candidates,current)
}

#[test]
fn prefer_active_game_and_follow_restart() {
    assert_eq!(choose_process(&[(11,false),(20,true)],Some(11)),Some(20));
    assert_eq!(choose_process(&[(11,true),(20,true)],Some(20)),Some(20));
    assert_eq!(choose_process(&[(21,true)],Some(20)),Some(21));
    assert_eq!(choose_process(&[],Some(20)),None);
}

// ---------------------------------------------------------------------------
// Process-loopback activation (Windows 10 2004+)
// ---------------------------------------------------------------------------

/// `IActivateAudioInterfaceCompletionHandler` is an external interface; the `windows` crate does
/// not generate an `_Impl` trait for it, so declare an identical local interface (same IID and
/// vtable) that can be implemented with `#[implement]`.
///
/// The handler object is only a tiny reference-counted channel. `ActivateCompleted` runs on a COM
/// worker thread: it AddRefs the async operation (via `clone`) and hands the owned reference to
/// the capture thread, which calls `GetActivateResult` once `ActivateAudioInterfaceAsync` has
/// returned. (Calling `GetActivateResult` directly inside the callback crashed with an access
/// violation in testing, so the result is always read on the waiting thread.)
///
/// Note: the `#[interface]` / `#[implement]` macro expansions refer to `::windows_core::...`,
/// so `windows-core = "0.58"` must stay a direct dependency of the crate.
#[allow(non_snake_case)]
mod activation {
    use super::*;
    use std::sync::Mutex;
    use windows::core::{implement, IUnknown_Vtbl};

    #[windows::core::interface("41d949ab-9862-444a-80f6-c261334da5eb")]
    pub(super) unsafe trait IMyActivateAudioCompletionHandler: IUnknown {
        fn ActivateCompleted(&self, op: *mut c_void) -> HRESULT;
    }

    #[implement(IMyActivateAudioCompletionHandler)]
    pub(super) struct ActivationHandler(Mutex<Option<mpsc::Sender<usize>>>);

    impl IMyActivateAudioCompletionHandler_Impl for ActivationHandler_Impl {
        unsafe fn ActivateCompleted(&self, op: *mut c_void) -> HRESULT {
            let mut raw = 0usize;
            if !op.is_null() {
                let borrowed = IActivateAudioInterfaceAsyncOperation::from_raw(op);
                let owned = borrowed.clone();
                raw = owned.into_raw() as usize;
                std::mem::forget(borrowed);
            }
            if let Some(tx) = self.0.lock().ok().and_then(|mut guard| guard.take()) {
                let _ = tx.send(raw);
            }
            HRESULT(0)
        }
    }

    /// Create the callback object and return the channel that receives the raw
    /// `IActivateAudioInterfaceAsyncOperation*` (owned reference; 0 on failure) from the callback.
    pub(super) fn new_handler(
    ) -> windows::core::Result<(mpsc::Receiver<usize>, IActivateAudioInterfaceCompletionHandler)> {
        let (tx, rx) = mpsc::channel::<usize>();
        let local: IMyActivateAudioCompletionHandler = ActivationHandler(Mutex::new(Some(tx))).into();
        let builtin: IActivateAudioInterfaceCompletionHandler = local.cast()?;
        Ok((rx, builtin))
    }
}
/// Raw `PROPVARIANT` layout with `vt = VT_BLOB` pointing at an `AUDIOCLIENT_ACTIVATION_PARAMS`.
///
/// `InitPropVariantFromBuffer` produces `VT_VECTOR | VT_UI1` (not `VT_BLOB`), which makes
/// `ActivateAudioInterfaceAsync` fail with `E_INVALIDARG`, and `windows_core::PROPVARIANT`'s Drop
/// would free the blob — so the blob variant is built by hand and kept on the stack for the
/// duration of the activation.
#[repr(C)]
struct BlobPropVariant {
    vt: u16,
    reserved: [u16; 3],
    cb_size: u32,
    _pad: u32,
    blob: *const u8,
}

const _: () = assert!(std::mem::size_of::<BlobPropVariant>() == std::mem::size_of::<PROPVARIANT>());

/// Activate `IAudioClient` for the process tree rooted at `pid`, initialize it for 48 kHz stereo
/// f32 loopback capture and start it. Must be called on a COM-initialized MTA thread.
unsafe fn init_process_loopback(
    pid: u32,
) -> Result<(IAudioClient, IAudioCaptureClient, MixFormat), String> {
    let (rx, completion) = activation::new_handler().map_err(|e| {
        format!(
            "Không chuẩn bị được bộ thu âm thanh theo ứng dụng: {}",
            hr_text(e.code())
        )
    })?;
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let raw_pv = BlobPropVariant {
        vt: VT_BLOB,
        reserved: [0; 3],
        cb_size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        _pad: 0,
        blob: &params as *const AUDIOCLIENT_ACTIVATION_PARAMS as *const u8,
    };
    let async_op = ActivateAudioInterfaceAsync(
        windows::core::w!("VAD\\Process_Loopback"),
        &IAudioClient::IID,
        Some(&raw_pv as *const BlobPropVariant as *const PROPVARIANT),
        &completion,
    )
    .map_err(|e| {
        format!(
            "Không khởi tạo được thu âm thanh theo ứng dụng (PID {pid}): {}",
            hr_text(e.code())
        )
    })?;

    let raw_op = match rx.recv_timeout(ACTIVATION_TIMEOUT) {
        Ok(raw) => raw,
        Err(_) => {
            return Err(format!(
                "Hết thời gian chờ khởi tạo thu âm thanh theo ứng dụng (PID {pid})"
            ));
        }
    };
    // Keep the activation blob and async operation alive until the callback has completed.
    let _keep_alive = (&params, &raw_pv, &async_op);
    if raw_op == 0 {
        return Err(format!(
            "Không nhận được phản hồi khởi tạo thu âm thanh theo ứng dụng (PID {pid})"
        ));
    }
    let op = IActivateAudioInterfaceAsyncOperation::from_raw(raw_op as *mut c_void);
    let mut activate_hr = HRESULT(0);
    let mut activated: Option<IUnknown> = None;
    op.GetActivateResult(&mut activate_hr, &mut activated)
        .map_err(|e| {
            format!(
                "Không đọc được kết quả khởi tạo thu âm thanh theo ứng dụng: {}",
                hr_text(e.code())
            )
        })?;
    if activate_hr.is_err() {
        return Err(format!(
            "Không thu được âm thanh của ứng dụng (PID {pid}): {}",
            hr_text(activate_hr)
        ));
    }
    let unknown = activated.ok_or_else(|| {
        format!("Không nhận được bộ thu âm thanh cho ứng dụng (PID {pid})")
    })?;
    let client: IAudioClient = unknown.cast().map_err(|e| {
        format!(
            "Không lấy được bộ thu âm thanh theo ứng dụng: {}",
            hr_text(e.code())
        )
    })?;

    // Process loopback accepts an explicit shared-mode format. 48 kHz / stereo / f32 means the
    // data comes out already in the format downstream expects (no resampling needed).
    let format = MixFormat {
        rate: OUT_RATE,
        channels: 2,
        block_align: 8,
        encoding: SampleEncoding::F32,
    };
    let wave_format = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: 2,
            nSamplesPerSec: OUT_RATE,
            nAvgBytesPerSec: OUT_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0x3, // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        SubFormat: SUBTYPE_IEEE_FLOAT,
    };
    client
        .Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            BUFFER_DURATION_HNS,
            0,
            &wave_format.Format,
            None,
        )
        .map_err(|e| {
            format!(
                "Không khởi tạo được luồng thu âm thanh của ứng dụng (PID {pid}): {}",
                hr_text(e.code())
            )
        })?;
    let capture: IAudioCaptureClient = client.GetService().map_err(|e| {
        format!(
            "Không lấy được bộ đọc âm thanh của ứng dụng: {}",
            hr_text(e.code())
        )
    })?;
    client.Start().map_err(|e| {
        format!(
            "Không bắt đầu được thu âm thanh của ứng dụng (PID {pid}): {}",
            hr_text(e.code())
        )
    })?;
    Ok((client, capture, format))
}

// ---------------------------------------------------------------------------
// System loopback
// ---------------------------------------------------------------------------

/// Activate the default render endpoint for loopback capture, use its mix format, initialize and
/// start. Must be called on a COM-initialized MTA thread.
unsafe fn init_system_loopback() -> Result<(IAudioClient, IAudioCaptureClient, MixFormat), String> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        .map_err(|e| format!("Không truy cập được thiết bị âm thanh: {}", hr_text(e.code())))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("Không có thiết bị phát âm thanh mặc định: {}", hr_text(e.code())))?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| {
        format!(
            "Không khởi tạo được bộ thu âm thanh hệ thống: {}",
            hr_text(e.code())
        )
    })?;
    let mix_ptr = client.GetMixFormat().map_err(|e| {
        format!(
            "Không đọc được định dạng âm thanh hệ thống: {}",
            hr_text(e.code())
        )
    })?;
    let format = match read_mix_format(mix_ptr) {
        Ok(format) => format,
        Err(message) => {
            CoTaskMemFree(Some(mix_ptr as *const c_void));
            return Err(message);
        }
    };
    let init_result = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        BUFFER_DURATION_HNS,
        0,
        mix_ptr,
        None,
    );
    CoTaskMemFree(Some(mix_ptr as *const c_void));
    init_result.map_err(|e| {
        format!(
            "Không khởi tạo được luồng thu âm thanh hệ thống: {}",
            hr_text(e.code())
        )
    })?;
    let capture: IAudioCaptureClient = client.GetService().map_err(|e| {
        format!(
            "Không lấy được bộ đọc âm thanh hệ thống: {}",
            hr_text(e.code())
        )
    })?;
    client.Start().map_err(|e| {
        format!(
            "Không bắt đầu được thu âm thanh hệ thống: {}",
            hr_text(e.code())
        )
    })?;
    Ok((client, capture, format))
}

/// Read a `WAVEFORMATEX*` (possibly `WAVEFORMATEXTENSIBLE`) into a [`MixFormat`].
unsafe fn read_mix_format(ptr: *const WAVEFORMATEX) -> Result<MixFormat, String> {
    if ptr.is_null() {
        return Err("Định dạng âm thanh hệ thống rỗng".to_owned());
    }
    let wave = &*ptr;
    let (sub_format, bits_per_sample) = if wave.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
        if wave.cbSize < 22 {
            return Err("Định dạng âm thanh mở rộng bị thiếu thông tin".to_owned());
        }
        let extended = &*(ptr as *const WAVEFORMATEXTENSIBLE);
        (Some(extended.SubFormat), extended.Format.wBitsPerSample)
    } else {
        (None, wave.wBitsPerSample)
    };
    parse_wave_format(
        wave.wFormatTag,
        wave.nChannels,
        wave.nSamplesPerSec,
        bits_per_sample,
        wave.nBlockAlign,
        sub_format,
    )
}

// ---------------------------------------------------------------------------
// Format conversion (pure, unit-tested)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleEncoding {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct MixFormat {
    rate: u32,
    channels: u16,
    /// Bytes per frame (all channels interleaved).
    block_align: u16,
    encoding: SampleEncoding,
}

/// Validate and normalise a WAVE format description to the encodings this module decodes.
fn parse_wave_format(
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    block_align: u16,
    sub_format: Option<GUID>,
) -> Result<MixFormat, String> {
    let is_float = match format_tag {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_PCM => false,
        WAVE_FORMAT_EXTENSIBLE => match sub_format {
            Some(guid) if guid == SUBTYPE_IEEE_FLOAT => true,
            Some(guid) if guid == SUBTYPE_PCM => false,
            _ => return Err("định dạng âm thanh mở rộng không được hỗ trợ".to_owned()),
        },
        other => {
            return Err(format!(
                "định dạng âm thanh không được hỗ trợ (tag 0x{other:04X})"
            ))
        }
    };
    if channels == 0 || channels > 8 {
        return Err(format!("số kênh âm thanh không hợp lệ ({channels})"));
    }
    if sample_rate == 0 || sample_rate > 768_000 {
        return Err(format!(
            "tần số lấy mẫu âm thanh không hợp lệ ({sample_rate} Hz)"
        ));
    }
    let encoding = match (is_float, bits_per_sample) {
        (true, 32) => SampleEncoding::F32,
        (true, _) => {
            return Err(format!(
                "âm thanh dấu phẩy động {bits_per_sample}-bit chưa được hỗ trợ"
            ))
        }
        (false, 16) => SampleEncoding::I16,
        (false, 24) => SampleEncoding::I24,
        (false, 32) => SampleEncoding::I32,
        (false, _) => return Err(format!("âm thanh PCM {bits_per_sample}-bit chưa được hỗ trợ")),
    };
    let bytes_per_sample = (bits_per_sample / 8) as usize;
    let expected_align = channels as usize * bytes_per_sample;
    if block_align == 0 || block_align as usize != expected_align {
        return Err(format!(
            "kích thước khung âm thanh không hợp lệ ({block_align} byte cho {channels} kênh {bits_per_sample}-bit)"
        ));
    }
    Ok(MixFormat {
        rate: sample_rate,
        channels,
        block_align,
        encoding,
    })
}

/// Decode interleaved source frames into stereo f32 frames: mono is duplicated to both channels,
/// multi-channel takes the first two channels (front left / front right), everything else is
/// ignored. `bits_per_sample` values are left-aligned in their container, so full-container
/// scaling is correct even when valid bits < container bits.
fn decode_into(fmt: &MixFormat, raw: &[u8], frames: usize, out: &mut Vec<[f32; 2]>) {
    let channels = fmt.channels as usize;
    let stride = fmt.block_align as usize;
    let bytes_per_sample = stride / channels;
    let available = raw.len() / stride;
    let count = frames.min(available);
    out.reserve(count);
    for frame_index in 0..count {
        let frame = &raw[frame_index * stride..(frame_index + 1) * stride];
        let read = |channel: usize| -> f32 {
            let start = channel * bytes_per_sample;
            let bytes = &frame[start..start + bytes_per_sample];
            match fmt.encoding {
                SampleEncoding::F32 => {
                    f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                }
                SampleEncoding::I16 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32_768.0,
                SampleEncoding::I24 => {
                    let value =
                        (bytes[0] as i32) | ((bytes[1] as i32) << 8) | ((bytes[2] as i8) as i32) << 16;
                    value as f32 / 8_388_608.0
                }
                SampleEncoding::I32 => {
                    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                        / 2_147_483_648.0
                }
            }
        };
        let (left, right) = if channels == 1 {
            let mono = read(0);
            (mono, mono)
        } else {
            (read(0), read(1))
        };
        out.push([left, right]);
    }
}

/// Streaming linear resampler from an arbitrary source rate to 48 kHz.
///
/// State is carried across packets: the last source frame of the previous packet (`prev`) and the
/// fractional phase (`pos`, in source frames relative to `prev`). When the source rate equals
/// 48 kHz this is bypassed entirely (no drift, bit-exact passthrough).
struct StreamResampler {
    step: f64,
    pos: f64,
    prev: [f32; 2],
    started: bool,
}

impl StreamResampler {
    fn new(source_rate: u32) -> Self {
        Self {
            step: source_rate as f64 / OUT_RATE as f64,
            pos: 0.0,
            prev: [0.0, 0.0],
            started: false,
        }
    }

    fn push(&mut self, input: &[[f32; 2]], out: &mut VecDeque<[f32; 2]>) {
        let count = input.len();
        if count == 0 {
            return;
        }
        let started = self.started;
        let prev = self.prev;
        // Virtual buffer: when started, index 0 is the previous packet's last frame and index i
        // (i >= 1) is input[i - 1]; otherwise index i is input[i].
        let total = if started { count + 1 } else { count };
        let last_index = total - 1;
        let sample_at = move |index: usize| -> [f32; 2] {
            if started {
                if index == 0 {
                    prev
                } else {
                    input[index - 1]
                }
            } else {
                input[index]
            }
        };
        while self.pos < last_index as f64 {
            let index = self.pos.floor() as usize;
            if index + 1 >= total {
                break;
            }
            let frac = (self.pos - index as f64) as f32;
            let a = sample_at(index);
            let b = sample_at(index + 1);
            out.push_back([
                a[0] + (b[0] - a[0]) * frac,
                a[1] + (b[1] - a[1]) * frac,
            ]);
            self.pos += self.step;
        }
        self.pos -= last_index as f64;
        if self.pos < 0.0 {
            self.pos = 0.0;
        }
        self.prev = input[count - 1];
        self.started = true;
    }
}

/// Converts packets from the capture client's native format into 48 kHz stereo f32 frames.
struct SampleConverter {
    fmt: MixFormat,
    resampler: Option<StreamResampler>,
    scratch: Vec<[f32; 2]>,
}

impl SampleConverter {
    fn new(fmt: MixFormat) -> Self {
        let resampler = if fmt.rate == OUT_RATE {
            None
        } else {
            Some(StreamResampler::new(fmt.rate))
        };
        Self {
            fmt,
            resampler,
            scratch: Vec::new(),
        }
    }

    /// Consume one packet of `frames` source frames. `raw` is only read when `silent` is false
    /// and `frames > 0`; a silent packet contributes `frames` zero frames (when resampling, run
    /// through the resampler so timing stays aligned). Never lets the queue exceed
    /// [`MAX_QUEUED_FRAMES`].
    unsafe fn push_packet(
        &mut self,
        raw: *const u8,
        frames: usize,
        silent: bool,
        queue: &mut VecDeque<[f32; 2]>,
    ) {
        if frames == 0 {
            return;
        }
        self.scratch.clear();
        if silent || raw.is_null() {
            self.scratch.resize(frames, [0.0, 0.0]);
        } else {
            let byte_len = frames.saturating_mul(self.fmt.block_align as usize);
            let bytes = unsafe { std::slice::from_raw_parts(raw, byte_len) };
            decode_into(&self.fmt, bytes, frames, &mut self.scratch);
        }
        if self.scratch.is_empty() {
            return;
        }
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.push(&self.scratch, queue);
        } else {
            queue.extend(self.scratch.iter().copied());
        }
        while queue.len() > MAX_QUEUED_FRAMES {
            queue.pop_front();
        }
    }
}

/// Fill one 480-frame stereo chunk from the queue; missing frames are padded with silence.
fn fill_chunk(queue: &mut VecDeque<[f32; 2]>, chunk: &mut [f32; CHUNK_FLOATS]) {
    for frame in 0..CHUNK_FRAMES {
        let [left, right] = queue.pop_front().unwrap_or([0.0, 0.0]);
        chunk[frame * 2] = left;
        chunk[frame * 2 + 1] = right;
    }
}

// ---------------------------------------------------------------------------
// Capture thread
// ---------------------------------------------------------------------------

fn init_target(
    target: CaptureTarget,
) -> Result<(IAudioClient, IAudioCaptureClient, SampleConverter), String> {
    let (client, capture, format) = unsafe {
        match target {
            CaptureTarget::System => init_system_loopback()?,
            CaptureTarget::Process(pid) => init_process_loopback(pid)?,
        }
    };
    Ok((client, capture, SampleConverter::new(format)))
}

fn capture_thread(
    target: CaptureTarget,
    stop: Arc<AtomicBool>,
    on_audio: Arc<dyn Fn(&[f32]) + Send + Sync>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
    init_tx: mpsc::Sender<Result<(), String>>,
    label: String,
) {
    let _com = ComGuard::mta();
    let (client, capture, converter) = match init_target(target) {
        Ok(parts) => parts,
        Err(message) => {
            log_line(&*on_log, format!("Lỗi thu âm thanh: {message}"));
            let _ = init_tx.send(Err(message));
            return;
        }
    };
    if init_tx.send(Ok(())).is_err() {
        // Người gọi đã bỏ cuộc (timeout); dọn dẹp và thoát.
        unsafe {
            let _ = client.Stop();
        }
        return;
    }
    log_line(&*on_log, format!("Đang thu âm thanh: {label}"));
    run_capture_loop(&capture, converter, &stop, &*on_audio, &*on_log);
    unsafe {
        let _ = client.Stop();
    }
    log_line(&*on_log, format!("Đã dừng thu âm thanh: {label}"));
}

/// Poll every packet currently available from the capture client and convert it into `queue`.
unsafe fn pump_packets(
    capture: &IAudioCaptureClient,
    converter: &mut SampleConverter,
    queue: &mut VecDeque<[f32; 2]>,
) -> windows::core::Result<()> {
    unsafe {
        loop {
            let packet_frames = capture.GetNextPacketSize()?;
            if packet_frames == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if frames > 0 {
                converter.push_packet(data, frames as usize, silent, queue);
            }
            capture.ReleaseBuffer(frames)?;
        }
    }
    Ok(())
}

/// Main pacing loop: polls WASAPI every ~2 ms and emits exactly one 480-frame chunk per 10 ms of
/// wall-clock time, padding with silence whenever the converted queue is empty.
fn run_capture_loop(
    capture: &IAudioCaptureClient,
    mut converter: SampleConverter,
    stop: &AtomicBool,
    on_audio: &(dyn Fn(&[f32]) + Send + Sync),
    on_log: &(dyn Fn(String) + Send + Sync),
) {
    let _timer = TimerResolution::new(1);
    let mut queue: VecDeque<[f32; 2]> = VecDeque::with_capacity(OUT_RATE as usize);
    let mut clock_start = Instant::now();
    let mut emitted_frames: u64 = 0;

    let mut panic_logged = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(error) = unsafe { pump_packets(capture, &mut converter, &mut queue) } {
            log_line(on_log, format!("Lỗi thu âm thanh: {}", hr_text(error.code())));
            break; // supervisor reopens WASAPI while the mixer keeps the TCP stream alive
        }

        let due_frames =
            (clock_start.elapsed().as_nanos() * OUT_RATE as u128 / 1_000_000_000) as u64;
        if due_frames > emitted_frames + (CHUNK_FRAMES as u64) * 4 {
            // Tụt nhịp quá 40 ms (máy ngủ, CPU bị treo, callback chậm): đặt lại mốc để không xả dồn.
            clock_start = Instant::now();
            emitted_frames = 0;
            continue;
        }
        while emitted_frames + CHUNK_FRAMES as u64 <= due_frames {
            let mut chunk = [0.0f32; CHUNK_FLOATS];
            fill_chunk(&mut queue, &mut chunk);
            if catch_unwind(AssertUnwindSafe(|| on_audio(&chunk))).is_err() && !panic_logged {
                panic_logged = true;
                log_line(on_log, "Lỗi xử lý âm thanh trong bộ thu".to_owned());
            }
            emitted_frames += CHUNK_FRAMES as u64;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// Timer resolution (1 ms sleep granularity for a steady 10 ms cadence)
// ---------------------------------------------------------------------------

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

struct TimerResolution {
    period: u32,
    active: bool,
}

impl TimerResolution {
    fn new(period: u32) -> Self {
        let active = unsafe { timeBeginPeriod(period) == 0 };
        Self { period, active }
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        if self.active {
            unsafe { timeEndPeriod(self.period) };
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn stereo_f32_format(rate: u32) -> MixFormat {
        parse_wave_format(WAVE_FORMAT_IEEE_FLOAT, 2, rate, 32, 8, None).unwrap()
    }

    fn f32_bytes(frames: &[[f32; 2]]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(frames.len() * 8);
        for [left, right] in frames {
            bytes.extend_from_slice(&left.to_le_bytes());
            bytes.extend_from_slice(&right.to_le_bytes());
        }
        bytes
    }

    fn drain(queue: &mut VecDeque<[f32; 2]>) -> Vec<[f32; 2]> {
        queue.drain(..).collect()
    }

    #[test]
    fn stereo_f32_48k_passes_through_exactly() {
        let fmt = stereo_f32_format(48_000);
        let input: Vec<[f32; 2]> = vec![
            [0.25, -0.5],
            [1.0, -1.0],
            [0.0, 0.125],
            [-0.75, 0.5],
        ];
        let bytes = f32_bytes(&input);
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        unsafe { converter.push_packet(bytes.as_ptr(), input.len(), false, &mut queue) };
        let output = drain(&mut queue);
        assert_eq!(output.len(), input.len());
        for (got, want) in output.iter().zip(input.iter()) {
            assert_eq!(got[0], want[0]);
            assert_eq!(got[1], want[1]);
        }
        // A second packet continues seamlessly (no resampler state to drift).
        unsafe { converter.push_packet(bytes.as_ptr(), input.len(), false, &mut queue) };
        assert_eq!(drain(&mut queue), input);
    }

    #[test]
    fn mono_i16_is_duplicated_to_stereo_and_scaled() {
        let fmt = parse_wave_format(WAVE_FORMAT_PCM, 1, 48_000, 16, 2, None).unwrap();
        let samples: [i16; 4] = [0, 16_384, -32_768, 32_767];
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        unsafe { converter.push_packet(bytes.as_ptr(), samples.len(), false, &mut queue) };
        let output = drain(&mut queue);
        assert_eq!(output.len(), samples.len());
        for (got, sample) in output.iter().zip(samples.iter()) {
            let expected = *sample as f32 / 32_768.0;
            assert_eq!(got[0], expected);
            assert_eq!(got[1], expected);
        }
    }

    #[test]
    fn i24_and_i32_pcm_decode_scale_to_minus_one_to_one() {
        // 24-bit stereo: 3-byte little-endian signed samples.
        let fmt24 = parse_wave_format(WAVE_FORMAT_PCM, 2, 48_000, 24, 6, None).unwrap();
        let mut raw24 = Vec::new();
        for (left, right) in [(4_194_304i32, -8_388_608i32), (-4_194_304, 8_388_607)] {
            for value in [left, right] {
                let bytes = value.to_le_bytes();
                raw24.extend_from_slice(&bytes[..3]);
            }
        }
        let mut converter = SampleConverter::new(fmt24);
        let mut queue = VecDeque::new();
        unsafe { converter.push_packet(raw24.as_ptr(), 2, false, &mut queue) };
        let output = drain(&mut queue);
        assert_eq!(output.len(), 2);
        assert!((output[0][0] - 0.5).abs() < 1e-6);
        assert!((output[0][1] + 1.0).abs() < 1e-6);
        assert!((output[1][0] + 0.5).abs() < 1e-6);
        assert!((output[1][1] - 1.0).abs() < 1e-6);

        // 32-bit stereo PCM.
        let fmt32 = parse_wave_format(WAVE_FORMAT_PCM, 2, 48_000, 32, 8, None).unwrap();
        let mut raw32 = Vec::new();
        for value in [1_073_741_824i32, -2_147_483_648i32] {
            raw32.extend_from_slice(&value.to_le_bytes());
        }
        let mut converter = SampleConverter::new(fmt32);
        let mut queue = VecDeque::new();
        unsafe { converter.push_packet(raw32.as_ptr(), 1, false, &mut queue) };
        let output = drain(&mut queue);
        assert_eq!(output, vec![[0.5, -1.0]]);
    }

    #[test]
    fn multichannel_mix_takes_front_left_and_front_right() {
        let fmt = parse_wave_format(WAVE_FORMAT_IEEE_FLOAT, 6, 48_000, 32, 24, None).unwrap();
        let frame = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        let mut bytes = Vec::new();
        for value in frame {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        unsafe { converter.push_packet(bytes.as_ptr(), 1, false, &mut queue) };
        let output = drain(&mut queue);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0][0], 0.1f32);
        assert_eq!(output[0][1], 0.2f32);
    }

    #[test]
    fn wave_format_parsing_handles_extensible_and_rejects_unsupported() {
        let ext_float = parse_wave_format(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            32,
            8,
            Some(SUBTYPE_IEEE_FLOAT),
        )
        .unwrap();
        assert_eq!(ext_float.encoding, SampleEncoding::F32);
        assert_eq!(ext_float.channels, 2);
        assert_eq!(ext_float.rate, 48_000);

        let ext_pcm = parse_wave_format(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            44_100,
            24,
            6,
            Some(SUBTYPE_PCM),
        )
        .unwrap();
        assert_eq!(ext_pcm.encoding, SampleEncoding::I24);
        assert_eq!(ext_pcm.rate, 44_100);

        // Unknown extensible sub-format, compressed tag, 64-bit float, bad channel count, bad rate,
        // inconsistent block alignment are all rejected with a message.
        assert!(parse_wave_format(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            32,
            8,
            Some(GUID::from_u128(1))
        )
        .is_err());
        assert!(parse_wave_format(0x0002, 2, 48_000, 4, 1, None).is_err());
        assert!(parse_wave_format(WAVE_FORMAT_IEEE_FLOAT, 2, 48_000, 64, 16, None).is_err());
        assert!(parse_wave_format(WAVE_FORMAT_PCM, 0, 48_000, 16, 2, None).is_err());
        assert!(parse_wave_format(WAVE_FORMAT_PCM, 2, 0, 16, 4, None).is_err());
        assert!(parse_wave_format(WAVE_FORMAT_PCM, 2, 48_000, 16, 6, None).is_err());
        assert!(parse_wave_format(WAVE_FORMAT_PCM, 2, 48_000, 8, 2, None).is_err());
    }

    #[test]
    fn resampling_44k1_to_48k_keeps_the_expected_frame_rate_across_packets() {
        let fmt = stereo_f32_format(44_100);
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        let input: Vec<[f32; 2]> = (0..441)
            .map(|index| {
                let value = (index as f32 / 441.0) * 0.5;
                [value, -value]
            })
            .collect();
        let bytes = f32_bytes(&input);
        let mut total_out = 0usize;
        for _ in 0..100 {
            unsafe { converter.push_packet(bytes.as_ptr(), input.len(), false, &mut queue) };
            total_out += queue.len();
            queue.clear();
        }
        // 44 100 input frames over 100 chunks must produce ≈ 48 000 output frames (1 s at 48 kHz).
        let difference = (total_out as i64 - 48_000).abs();
        assert!(
            difference <= 5,
            "44.1k→48k produced {total_out} frames for 44 100 input frames (lệch {difference})"
        );
        // Each individual 441-frame packet yields ≈ 480 frames at 48 kHz.
        assert!(total_out >= 47_990 && total_out <= 48_010);
    }

    #[test]
    fn resampling_keeps_a_constant_signal_constant_and_state_continuous() {
        let fmt = stereo_f32_format(44_100);
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        let input = vec![[0.5f32, -0.25f32]; 441];
        let bytes = f32_bytes(&input);
        for _ in 0..5 {
            unsafe { converter.push_packet(bytes.as_ptr(), input.len(), false, &mut queue) };
        }
        assert!(
            queue.len() >= 2_390 && queue.len() <= 2_410,
            "expected ≈ 2 400 frames from 5 × 441 @ 44.1 kHz, got {}",
            queue.len()
        );
        for [left, right] in queue.iter() {
            assert!((left - 0.5).abs() < 1e-5, "left {left}");
            assert!((right + 0.25).abs() < 1e-5, "right {right}");
        }
    }

    #[test]
    fn silence_packets_and_missing_frames_become_zeros_and_chunks_stay_ordered() {
        let fmt = stereo_f32_format(48_000);
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();

        // A silent packet contributes its frame count as zeros and never dereferences `raw`.
        unsafe { converter.push_packet(std::ptr::null(), 100, true, &mut queue) };
        assert_eq!(queue.len(), 100);
        assert!(queue.iter().all(|frame| *frame == [0.0, 0.0]));

        // 100 queued frames + 380 padded frames = one full silent chunk.
        let mut chunk = [1.0f32; CHUNK_FLOATS];
        fill_chunk(&mut queue, &mut chunk);
        assert!(queue.is_empty());
        assert!(chunk.iter().all(|value| *value == 0.0));

        // FIFO ordering across chunk boundaries.
        let mut ordered: VecDeque<[f32; 2]> = VecDeque::new();
        ordered.extend(std::iter::repeat([1.0, -1.0]).take(CHUNK_FRAMES));
        ordered.extend(std::iter::repeat([2.0, -2.0]).take(CHUNK_FRAMES));
        ordered.push_back([3.0, -3.0]);
        let mut first = [0.0f32; CHUNK_FLOATS];
        let mut second = [0.0f32; CHUNK_FLOATS];
        fill_chunk(&mut ordered, &mut first);
        fill_chunk(&mut ordered, &mut second);
        assert!(first.chunks_exact(2).all(|pair| pair == [1.0, -1.0]));
        assert!(second.chunks_exact(2).all(|pair| pair == [2.0, -2.0]));
        // The 961st frame stays queued for the next chunk (no frame is invented or lost).
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered.pop_front(), Some([3.0, -3.0]));
        assert!(ordered.is_empty());

        // A garbage data pointer with the SILENT flag set must be ignored entirely.
        let mut queue2 = VecDeque::new();
        let garbage = [0xFFu8; 8];
        unsafe { converter.push_packet(garbage.as_ptr(), 1, true, &mut queue2) };
        assert_eq!(drain(&mut queue2), vec![[0.0, 0.0]]);
    }

    #[test]
    fn queue_is_bounded_when_the_consumer_falls_behind() {
        let fmt = stereo_f32_format(48_000);
        let mut converter = SampleConverter::new(fmt);
        let mut queue = VecDeque::new();
        let input = vec![[0.25f32, 0.75f32]; 480];
        let bytes = f32_bytes(&input);
        for _ in 0..(MAX_QUEUED_FRAMES / 480 + 20) {
            unsafe { converter.push_packet(bytes.as_ptr(), input.len(), false, &mut queue) };
        }
        assert_eq!(queue.len(), MAX_QUEUED_FRAMES);
        // The oldest frames were dropped: the most recent frame is still the last pushed one.
        assert_eq!(queue.back().copied(), Some([0.25, 0.75]));
    }

    #[test]
    fn friendly_labels_are_non_empty_and_exe_names_are_normalised() {
        assert_eq!(friendly_label("chrome.exe"), "Google Chrome");
        assert_eq!(friendly_label("MediaSDK_Server.exe"), "MediaSDK Server");
        assert_eq!(friendly_label("my_audio-app.exe"), "My Audio App");
        assert_eq!(friendly_label("tiktokTP.exe"), "tiktokTP");
        assert_eq!(friendly_label("weird.exe"), "Weird");
        assert!(!friendly_label("").is_empty());

        assert_eq!(normalize_exe_name(" Chrome ").as_deref(), Some("chrome.exe"));
        assert_eq!(normalize_exe_name("CHROME.EXE").as_deref(), Some("chrome.exe"));
        assert_eq!(
            normalize_exe_name(r"C:\Program Files\Google\Chrome\Application\chrome.exe").as_deref(),
            Some("chrome.exe")
        );
        assert_eq!(
            normalize_exe_name("\"C:\\Program Files\\Zalo\\Zalo.exe\"").as_deref(),
            Some("zalo.exe")
        );
        assert_eq!(normalize_exe_name("   "), None);
        assert_eq!(normalize_exe_name(""), None);
    }

    fn session(pid: u32, exe: &str) -> (u32, String) {
        (pid, exe.to_owned())
    }

    fn window(pid: u32, exe: &str, title: &str) -> (u32, String, String) {
        (pid, exe.to_owned(), title.to_owned())
    }

    #[test]
    fn merge_includes_windowed_games_and_apps_without_an_audio_session() {
        let own_pid = 4242;
        let sessions = vec![session(200, "chrome.exe"), session(700, "MediaSDK_Server.exe")];
        let windows = vec![
            window(100, "chrome.exe", "Some very long page title - Google Chrome"),
            window(500, "DeltaForceClient-Win64-Shipping.exe", "Delta Force"),
            window(510, "TslGame.exe", "PUBG: BATTLEGROUNDS"),
            window(600, "explorer.exe", "Downloads"),
            window(610, "MyIndieGame-Win64-Shipping.exe", "  My   Indie Game — Chapter 1  "),
            window(4242, "own-test-process.exe", "Own test window (must be skipped)"),
            window(0, "csrss.exe", "PID 0 window (must be skipped)"),
        ];
        let apps = merge_app_sources(&sessions, &windows, own_pid);

        // Pure windowed apps are listed even though they have no audio session.
        let delta = apps
            .iter()
            .find(|a| a.exe == "deltaforceclient-win64-shipping.exe")
            .expect("Delta Force window must be listed");
        assert_eq!(delta.pid, 500);
        assert_eq!(delta.label, "Delta Force");

        let pubg = apps.iter().find(|a| a.exe == "tslgame.exe").expect("PUBG window must be listed");
        assert_eq!(pubg.pid, 510);
        assert_eq!(pubg.label, "PUBG: BATTLEGROUNDS");

        // Unknown exe with a window: the cleaned window title becomes the label.
        let indie = apps
            .iter()
            .find(|a| a.exe == "myindiegame-win64-shipping.exe")
            .expect("windowed unknown exe must be listed");
        assert_eq!(indie.pid, 610);
        assert_eq!(indie.label, "My Indie Game — Chapter 1");

        // Chrome: session-owning PID wins and the known friendly label beats the page title.
        let chrome = apps.iter().find(|a| a.exe == "chrome.exe").expect("chrome listed");
        assert_eq!(chrome.pid, 200, "session PID must be preferred over the window PID");
        assert_eq!(chrome.label, "Google Chrome");

        // Explorer: known friendly label, not the folder title.
        let explorer = apps.iter().find(|a| a.exe == "explorer.exe").expect("explorer listed");
        assert_eq!(explorer.pid, 600);
        assert_eq!(explorer.label, "Windows Explorer");

        // Session-only app keeps its friendly label.
        let media = apps.iter().find(|a| a.exe == "mediasdk_server.exe").expect("media listed");
        assert_eq!(media.pid, 700);
        assert_eq!(media.label, "MediaSDK Server");

        assert!(apps.iter().all(|a| a.pid != own_pid && a.pid != 0));
        assert!(!apps.iter().any(|a| a.exe == "own-test-process.exe"));
        assert!(!apps.iter().any(|a| a.exe == "csrss.exe"));
        assert_eq!(apps.len(), 6);
    }

    #[test]
    fn merge_dedupes_case_insensitively_and_keeps_the_audio_session_pid() {
        let apps = merge_app_sources(
            &[session(300, "TslGame.EXE")],
            &[
                window(250, "tslgame.exe", "PUBG: BATTLEGROUNDS"),
                window(150, "TSLGAME.EXE", "PUBG"),
            ],
            1,
        );
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].pid, 300, "session PID must win so capture works immediately");
        assert_eq!(apps[0].exe, "tslgame.exe", "exe is lowercased");
        assert_eq!(apps[0].label, "PUBG: BATTLEGROUNDS");
    }

    #[test]
    fn merge_prefers_window_title_for_unknown_exe_even_when_a_session_exists() {
        let apps = merge_app_sources(
            &[session(300, "MyGame-Win64-Shipping.exe")],
            &[window(280, "mygame-win64-shipping.exe", "  My   Game — Chapter 1  ")],
            1,
        );
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].pid, 300, "session PID kept");
        assert_eq!(apps[0].label, "My Game — Chapter 1", "window title beats the exe-stem fallback");

        // Without a usable window title the same exe falls back to the derived stem label.
        let fallback = merge_app_sources(&[session(300, "MyGame-Win64-Shipping.exe")], &[], 1);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].label, "Mygame Win64 Shipping");
    }

    #[test]
    fn merge_truncates_long_titles_and_drops_generic_titles_and_shell_processes() {
        let long_title = format!("{} - {}", "A".repeat(80), "B".repeat(20));
        let apps = merge_app_sources(
            &[
                session(900, "svchost.exe"),
                session(901, "System"),
                session(902, "TextInputHost.exe"),
            ],
            &[
                window(10, "longgame.exe", &long_title),
                window(11, "explorer.exe", "Program Manager"),
                window(12, "helper.exe", "Default IME"),
                window(13, "blank.exe", "   \t  "),
                window(14, "ApplicationFrameHost.exe", "Settings"),
                window(15, "audiodg.exe", "Windows Audio"),
            ],
            1,
        );
        assert_eq!(apps.len(), 1, "only the long-titled game survives: {apps:?}");
        assert_eq!(apps[0].exe, "longgame.exe");
        let label = &apps[0].label;
        assert_eq!(label.chars().count(), MAX_WINDOW_TITLE_CHARS);
        assert!(label.ends_with('…'), "truncated label should end with an ellipsis: {label}");
        assert!(label.starts_with("AAAA"));
    }

    #[test]
    fn merge_window_only_apps_pick_the_lowest_pid_and_lowest_title_owner() {
        let apps = merge_app_sources(
            &[session(900, "alpha_shooter.exe"), session(800, "alpha_shooter.exe")],
            &[
                window(600, "alpha_shooter.exe", "Alpha Shooter"),
                window(500, "beta_racer.exe", "Beta Racer: Ultimate Edition"),
                window(400, "beta_racer.exe", "Beta Racer"),
                window(450, "gamma_notes.exe", "Gamma Notes"),
            ],
            1,
        );
        let alpha = apps.iter().find(|a| a.exe == "alpha_shooter.exe").unwrap();
        assert_eq!(alpha.pid, 800, "lowest audio-session PID wins");
        assert_eq!(alpha.label, "Alpha Shooter", "window title beats derived 'Alpha Shooter'");

        let beta = apps.iter().find(|a| a.exe == "beta_racer.exe").unwrap();
        assert_eq!(beta.pid, 400, "lowest window-owning PID wins");
        assert!(beta.label == "Beta Racer" || beta.label == "Beta Racer: Ultimate Edition");

        let gamma = apps.iter().find(|a| a.exe == "gamma_notes.exe").unwrap();
        assert_eq!(gamma.pid, 450);
        assert_eq!(gamma.label, "Gamma Notes");
    }

    #[test]
    fn merge_results_are_sorted_by_label_case_insensitively() {
        let apps = merge_app_sources(
            &[session(10, "zalo.exe")],
            &[
                window(20, "aardvark.exe", "aardvark player"),
                window(30, "chrome.exe", "Some page - Google Chrome"),
            ],
            1,
        );
        let labels: Vec<&str> = apps.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(labels, vec!["aardvark player", "Google Chrome", "Zalo"]);
    }

    #[test]
    fn label_choice_helpers_keep_known_names_and_clean_window_titles() {
        assert_eq!(known_friendly_label("chrome.exe"), Some("Google Chrome"));
        assert_eq!(known_friendly_label("unknown.exe"), None);
        assert_eq!(
            choose_label("chrome.exe", Some("Huge page title - Google Chrome")),
            "Google Chrome"
        );
        assert_eq!(choose_label("unknown_app.exe", Some("  Cool   App  ")), "Cool App");
        assert_eq!(choose_label("unknown_app.exe", Some("Default IME")), "Unknown App");
        assert_eq!(choose_label("unknown_app.exe", None), "Unknown App");

        assert_eq!(clean_window_title("  "), None);
        assert_eq!(clean_window_title("Program Manager"), None);
        assert_eq!(clean_window_title("program manager"), None);
        assert_eq!(clean_window_title("A\u{0007}B").as_deref(), Some("AB"));

        // Games with known friendly names keep them regardless of the window title.
        assert_eq!(known_friendly_label("valorant-win64-shipping.exe"), Some("VALORANT"));
        assert_eq!(known_friendly_label("tslgame.exe"), Some("PUBG: BATTLEGROUNDS"));
        assert_eq!(known_friendly_label("deltaforceclient-win64-shipping.exe"), Some("Delta Force"));
        assert_eq!(
            choose_label("valorant-win64-shipping.exe", Some("VALORANT 1.23 - Windowed")),
            "VALORANT"
        );

        assert!(is_excluded_exe("svchost.exe"));
        assert!(is_excluded_exe("applicationframehost.exe"));
        assert!(is_excluded_exe("lanstream.exe"));
        assert!(!is_excluded_exe("explorer.exe"));
        assert!(!is_excluded_exe("chrome.exe"));
        assert!(!is_excluded_exe("tslgame.exe"));
    }

    #[test]
    fn target_labels_are_vietnamese() {
        assert_eq!(target_label_for(&CaptureTarget::System), "Toàn bộ âm thanh máy");
        let process_label = target_label_for(&CaptureTarget::Process(1234));
        assert!(
            process_label == "PID 1234" || process_label.ends_with(" (PID 1234)"),
            "unexpected process label: {process_label}"
        );
        // PID 0 is rejected before a thread is spawned.
        let result = LoopbackCapture::start(
            CaptureTarget::Process(0),
            Arc::new(|_: &[f32]| {}),
            Arc::new(|_: String| {}),
        );
        assert!(result.is_err());
    }

    fn run_live_capture(
        target: CaptureTarget,
        duration_ms: u64,
        min_chunks: usize,
        name: &'static str,
    ) {
        let chunks: Arc<Mutex<Vec<Vec<f32>>>> = Arc::new(Mutex::new(Vec::new()));
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let chunks_cb = Arc::clone(&chunks);
        let logs_cb = Arc::clone(&logs);
        let on_audio: Arc<dyn Fn(&[f32]) + Send + Sync> = Arc::new(move |data: &[f32]| {
            chunks_cb.lock().unwrap().push(data.to_vec());
        });
        let on_log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line: String| {
            println!("[live:{name}] log: {line}");
            logs_cb.lock().unwrap().push(line);
        });
        let started_at = Instant::now();
        let mut capture = match LoopbackCapture::start(target, on_audio, on_log) {
            Ok(capture) => capture,
            Err(error) => {
                println!("[live:{name}] START FAILED: {error}");
                panic!("{name}: không bắt đầu được thu âm thanh: {error}");
            }
        };
        println!(
            "[live:{name}] started in {} ms, target_label = {:?}",
            started_at.elapsed().as_millis(),
            capture.target_label()
        );
        thread::sleep(Duration::from_millis(duration_ms));
        let stop_started = Instant::now();
        capture.stop();
        let stop_ms = stop_started.elapsed().as_millis();
        capture.stop(); // idempotent
        drop(capture); // Drop also calls stop(): must be harmless.

        let snapshot = chunks.lock().unwrap();
        let total_frames: usize = snapshot.iter().map(|chunk| chunk.len() / 2).sum();
        let bad_len = snapshot
            .iter()
            .filter(|chunk| chunk.len() != CHUNK_FLOATS)
            .count();
        let peak = snapshot
            .iter()
            .flat_map(|chunk| chunk.iter())
            .fold(0.0f32, |max, value| max.max(value.abs()));
        let logs_snapshot = logs.lock().unwrap().clone();
        println!(
            "[live:{name}] chunks={} total_frames={} ({:.0} ms audio) bad_len={} peak={:.5} stop_ms={} logs={:?}",
            snapshot.len(),
            total_frames,
            total_frames as f64 / 48.0,
            bad_len,
            peak,
            stop_ms,
            logs_snapshot
        );
        assert_eq!(bad_len, 0, "{name}: mọi khối phải có đúng 960 float");
        assert!(
            snapshot.len() >= min_chunks,
            "{name}: cần ≥ {min_chunks} khối trong {duration_ms} ms, chỉ nhận {}",
            snapshot.len()
        );
        assert!(
            snapshot.len() <= (duration_ms as usize / 10) + 15,
            "{name}: nhận quá nhiều khối ({}) so với thời gian {duration_ms} ms — xả dồn?",
            snapshot.len()
        );
        assert!(stop_ms <= 1_000, "{name}: stop() mất {stop_ms} ms (> 1 s)");
    }

    /// Live probe on real WASAPI: picker list (audio sessions + windowed apps), system loopback,
    /// process loopback of this process, and process loopback of running apps (Chrome / tiktokTP
    /// when present).
    #[test]
    #[ignore = "live WASAPI loopback probe (cần thiết bị âm thanh thật)"]
    fn live_loopback_probe() {
        let apps = list_audio_apps();
        println!("[live] list_audio_apps ({} mục):", apps.len());
        for app in &apps {
            println!(
                "[live]   pid={} exe={} label={}",
                app.pid, app.exe, app.label
            );
        }
        assert!(apps.iter().all(|app| app.pid != 0), "phải bỏ qua PID 0 (system sounds)");
        assert!(apps
            .iter()
            .all(|app| !app.exe.is_empty() && !app.label.is_empty()));
        assert!(
            apps.iter().all(|app| app.exe == app.exe.to_ascii_lowercase()),
            "exe phải là chữ thường"
        );
        let windowed = enumerate_visible_windows();
        println!(
            "[live] cửa sổ cấp cao nhất hiển thị có tiêu đề: {} ({} tiến trình khác nhau)",
            windowed.len(),
            {
                let mut pids: Vec<u32> = windowed.iter().map(|(pid, _)| *pid).collect();
                pids.sort_unstable();
                pids.dedup();
                pids.len()
            }
        );
        let mut sorted = apps.clone();
        sorted.sort_by(|a, b| {
            a.label
                .to_lowercase()
                .cmp(&b.label.to_lowercase())
                .then_with(|| a.exe.cmp(&b.exe))
        });
        assert_eq!(apps, sorted, "list_audio_apps phải được sắp xếp theo nhãn");
        let mut exes: Vec<&str> = apps.iter().map(|app| app.exe.as_str()).collect();
        let before_dedup = exes.len();
        exes.sort_unstable();
        exes.dedup();
        assert_eq!(before_dedup, exes.len(), "mỗi exe chỉ xuất hiện một lần");

        println!(
            "[live] find_pid_by_exe(\"chrome.exe\") = {:?}",
            find_pid_by_exe("chrome.exe")
        );
        println!(
            "[live] find_pid_by_exe(\"CHROME\") = {:?}",
            find_pid_by_exe("CHROME")
        );
        println!(
            "[live] find_pid_by_exe(\"tiktokTP\") = {:?}",
            find_pid_by_exe("tiktokTP")
        );
        println!(
            "[live] find_pid_by_exe(\"explorer\") = {:?}",
            find_pid_by_exe("explorer")
        );
        println!(
            "[live] find_pid_by_exe(\"Taskmgr.exe\") = {:?}",
            find_pid_by_exe("Taskmgr.exe")
        );
        println!(
            "[live] find_pid_by_exe(\"khong_ton_tai_xyz.exe\") = {:?}",
            find_pid_by_exe("khong_ton_tai_xyz.exe")
        );

        run_live_capture(CaptureTarget::System, 1_200, 80, "system");
        run_live_capture(CaptureTarget::Process(std::process::id()), 600, 30, "self");
        match find_pid_by_exe("chrome.exe") {
            Some(pid) => run_live_capture(CaptureTarget::Process(pid), 600, 30, "chrome"),
            None => println!("[live] chrome.exe không chạy — bỏ qua phần process loopback Chrome"),
        }
        match find_pid_by_exe("tiktokTP") {
            Some(pid) => run_live_capture(CaptureTarget::Process(pid), 600, 30, "tiktokTP"),
            None => println!("[live] tiktokTP không chạy — bỏ qua"),
        }
    }
}
