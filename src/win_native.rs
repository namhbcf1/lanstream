#![allow(non_snake_case, non_camel_case_types, dead_code)]

use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::net::Ipv4Addr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct OSVERSIONINFOW {
    dwOSVersionInfoSize: u32,
    dwMajorVersion: u32,
    dwMinorVersion: u32,
    dwBuildNumber: u32,
    dwPlatformId: u32,
    szCSDVersion: [u16; 128],
}

#[repr(C)]
struct DxgiAdapterDesc1 {
    Description: [u16; 128],
    VendorId: u32,
    DeviceId: u32,
    SubSysId: u32,
    Revision: u32,
    DedicatedVideoMemory: usize,
    DedicatedSystemMemory: usize,
    SharedSystemMemory: usize,
    AdapterLuidLow: u32,
    AdapterLuidHigh: i32,
    Flags: u32,
}

#[repr(C)]
struct DisplayDeviceW {
    cb: u32,
    DeviceName: [u16; 32],
    DeviceString: [u16; 128],
    StateFlags: u32,
    DeviceID: [u16; 128],
    DeviceKey: [u16; 128],
}

#[repr(C)]
struct DevModeW {
    dmDeviceName: [u16; 32],
    dmSpecVersion: u16,
    dmDriverVersion: u16,
    dmSize: u16,
    dmDriverExtra: u16,
    dmFields: u32,
    dmPositionX: i32,
    dmPositionY: i32,
    dmDisplayOrientation: u32,
    dmDisplayFixedOutput: u32,
    dmColor: i16,
    dmDuplex: i16,
    dmYResolution: i16,
    dmTTOption: i16,
    dmCollate: i16,
    dmFormName: [u16; 32],
    dmLogPixels: u16,
    dmBitsPerPel: u32,
    dmPelsWidth: u32,
    dmPelsHeight: u32,
    dmDisplayFlags: u32,
    dmDisplayFrequency: u32,
    dmICMMethod: u32,
    dmICMIntent: u32,
    dmMediaType: u32,
    dmDitherType: u32,
    dmReserved1: u32,
    dmReserved2: u32,
    dmPanningWidth: u32,
    dmPanningHeight: u32,
}

#[repr(C)]
struct JobObjectBasicLimitInformation {
    PerProcessUserTimeLimit: i64,
    PerJobUserTimeLimit: i64,
    LimitFlags: u32,
    MinimumWorkingSetSize: usize,
    MaximumWorkingSetSize: usize,
    ActiveProcessLimit: u32,
    Affinity: usize,
    PriorityClass: u32,
    SchedulingClass: u32,
}

#[repr(C)]
struct JobObjectExtendedLimitInformation {
    BasicLimitInformation: JobObjectBasicLimitInformation,
    IoInfo: [u64; 6],
    ProcessMemoryLimit: usize,
    JobMemoryLimit: usize,
    PeakProcessMemoryUsed: usize,
    PeakJobMemoryUsed: usize,
}

#[repr(C)]
struct SockAddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: u32,
    sin_zero: [u8; 8],
}

#[repr(C)]
struct SocketAddress {
    lpSockaddr: *const SockAddrIn,
    iSockaddrLength: i32,
}

#[repr(C)]
struct IpAdapterUnicastAddress {
    Length: u32,
    Flags: u32,
    Next: *const IpAdapterUnicastAddress,
    Address: SocketAddress,
    PrefixOrigin: u32,
    SuffixOrigin: u32,
    DadState: u32,
    ValidLifetime: u32,
    PreferredLifetime: u32,
    LeaseLifetime: u32,
    OnLinkPrefixLength: u8,
}

#[repr(C)]
struct IpAdapterAddresses {
    Length: u32,
    IfIndex: u32,
    Next: *const IpAdapterAddresses,
    AdapterName: *const u8,
    FirstUnicastAddress: *const IpAdapterUnicastAddress,
    FirstAnycastAddress: *const c_void,
    FirstMulticastAddress: *const c_void,
    FirstDnsServerAddress: *const c_void,
    DnsSuffix: *const u16,
    Description: *const u16,
    FriendlyName: *const u16,
    PhysicalAddress: [u8; 8],
    PhysicalAddressLength: u32,
    Flags: u32,
    Mtu: u32,
    IfType: u32,
    OperStatus: u32,
}

#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

#[repr(C)]
struct PropVariant {
    vt: u16,
    wReserved1: u16,
    wReserved2: u16,
    wReserved3: u16,
    val1: usize,
    val2: usize,
}

#[repr(C)]
struct ShellExecuteInfoW {
    cbSize: u32,
    fMask: u32,
    hwnd: *mut c_void,
    lpVerb: *const u16,
    lpFile: *const u16,
    lpParameters: *const u16,
    lpDirectory: *const u16,
    nShow: i32,
    hInstApp: *mut c_void,
    lpIDList: *mut c_void,
    lpClass: *const u16,
    hkeyClass: *mut c_void,
    dwHotKey: u32,
    hMonitor: *mut c_void,
    hProcess: *mut c_void,
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlGetVersion(lpVersionInformation: *mut OSVERSIONINFOW) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CloseHandle(hObject: *mut c_void) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn GetLastError() -> u32;
    fn CreateMutexW(lpMutexAttributes: *const c_void, bInitialOwner: i32, lpName: *const u16) -> *mut c_void;
    fn CreateJobObjectW(lpJobAttributes: *const c_void, lpName: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        hJob: *mut c_void,
        JobObjectInformationClass: u32,
        lpJobObjectInformation: *const c_void,
        cbJobObjectInformationLength: u32,
    ) -> i32;
    fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut c_void;
    fn AssignProcessToJobObject(hJob: *mut c_void, hProcess: *mut c_void) -> i32;
    fn WaitForSingleObject(hHandle: *mut c_void, dwMilliseconds: u32) -> u32;
    fn GetExitCodeProcess(hProcess: *mut c_void, lpExitCode: *mut u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(ProcessHandle: *mut c_void, DesiredAccess: u32, TokenHandle: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        TokenHandle: *mut c_void,
        TokenInformationClass: u32,
        TokenInformation: *mut c_void,
        TokenInformationLength: u32,
        ReturnLength: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(
        hKey: isize,
        lpSubKey: *const u16,
        ulOptions: u32,
        samDesired: u32,
        phkResult: *mut isize,
    ) -> i32;
    fn RegQueryValueExW(
        hKey: isize,
        lpValueName: *const u16,
        lpReserved: *mut u32,
        lpType: *mut u32,
        lpData: *mut u8,
        lpcbData: *mut u32,
    ) -> i32;
    fn RegCloseKey(hKey: isize) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn EnumDisplayDevicesW(
        lpDevice: *const u16,
        iDevNum: u32,
        lpDisplayDevice: *mut DisplayDeviceW,
        dwFlags: u32,
    ) -> i32;
    fn EnumDisplaySettingsW(lpszDeviceName: *const u16, iModeNum: u32, lpDevMode: *mut DevModeW) -> i32;
    fn EnumWindows(lpEnumFunc: extern "system" fn(*mut c_void, isize) -> i32, lParam: isize) -> i32;
    fn GetWindowThreadProcessId(hWnd: *mut c_void, lpdwProcessId: *mut u32) -> u32;
    fn IsWindowVisible(hWnd: *mut c_void) -> i32;
    fn IsIconic(hWnd: *mut c_void) -> i32;
    fn ShowWindow(hWnd: *mut c_void, nCmdShow: i32) -> i32;
    fn SetForegroundWindow(hWnd: *mut c_void) -> i32;
    fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> *mut c_void;
    fn SetWindowTextW(hWnd: *mut c_void, lpString: *const u16) -> i32;
    fn GetWindowTextW(hWnd: *mut c_void, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn GetWindowLongPtrW(hWnd: *mut c_void, nIndex: i32) -> isize;
    fn SetWindowLongPtrW(hWnd: *mut c_void, nIndex: i32, dwNewLong: isize) -> isize;
    fn SetLayeredWindowAttributes(hwnd: *mut c_void, crKey: u32, bAlpha: u8, dwFlags: u32) -> i32;
    fn SetWindowPos(
        hWnd: *mut c_void,
        hWndInsertAfter: isize,
        X: i32,
        Y: i32,
        cx: i32,
        cy: i32,
        uFlags: u32,
    ) -> i32;
}

#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(riid: *const GUID, ppFactory: *mut *mut c_void) -> i32;
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetAdaptersAddresses(
        Family: u32,
        Flags: u32,
        Reserved: *const c_void,
        AdapterAddresses: *mut IpAdapterAddresses,
        SizePointer: *mut u32,
    ) -> u32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pvReserved: *const c_void, dwCoInit: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const GUID,
        pUnkOuter: *const c_void,
        dwClsContext: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn PropVariantClear(pvar: *mut PropVariant) -> i32;
}

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        pszAgentW: *const u16,
        dwAccessType: u32,
        pszProxyW: *const u16,
        pszProxyBypassW: *const u16,
        dwFlags: u32,
    ) -> *mut c_void;
    fn WinHttpSetTimeouts(
        hInternet: *mut c_void,
        nResolveTimeout: i32,
        nConnectTimeout: i32,
        nSendTimeout: i32,
        nReceiveTimeout: i32,
    ) -> i32;
    fn WinHttpConnect(hSession: *mut c_void, pswzServerName: *const u16, nServerPort: u16, dwReserved: u32)
        -> *mut c_void;
    fn WinHttpOpenRequest(
        hConnect: *mut c_void,
        pwszVerb: *const u16,
        pwszObjectName: *const u16,
        pwszVersion: *const u16,
        pwszReferrer: *const u16,
        ppwszAcceptTypes: *const *const u16,
        dwFlags: u32,
    ) -> *mut c_void;
    fn WinHttpSetOption(
        hInternet: *mut c_void,
        dwOption: u32,
        lpBuffer: *const c_void,
        dwBufferLength: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        hRequest: *mut c_void,
        lpszHeaders: *const u16,
        dwHeadersLength: u32,
        lpOptional: *const c_void,
        dwOptionalLength: u32,
        dwTotalLength: u32,
        dwContext: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(hRequest: *mut c_void, lpReserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        hRequest: *mut c_void,
        dwInfoLevel: u32,
        pwszName: *const u16,
        lpBuffer: *mut c_void,
        lpdwBufferLength: *mut u32,
        lpdwIndex: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(hRequest: *mut c_void, lpdwNumberOfBytesAvailable: *mut u32) -> i32;
    fn WinHttpReadData(
        hRequest: *mut c_void,
        lpBuffer: *mut c_void,
        dwNumberOfBytesToRead: u32,
        lpdwNumberOfBytesRead: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(hInternet: *mut c_void) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(pExecInfo: *mut ShellExecuteInfoW) -> i32;
    fn SHChangeNotify(wEventId: i32, uFlags: u32, dwItem1: *const c_void, dwItem2: *const c_void);
}

const SHCNE_UPDATEDIR: i32 = 0x0000_1000;
const SHCNF_PATHW: u32 = 0x0005;
const SHCNF_FLUSHNOWAIT: u32 = 0x2000;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn from_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 && len < 1024 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)).trim().to_owned()
}

fn from_wide_fixed(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

unsafe fn com_release(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    let vtable = *(obj as *const *const *const c_void);
    let release_fn: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtable.add(2));
    release_fn(obj);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub device_name: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub vendor_id: u32,
    pub vram_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuDisplayReport {
    pub gpus: Vec<GpuInfo>,
    pub primary_gpu: String,
    pub has_nvidia: bool,
    pub has_intel: bool,
    pub has_amd: bool,
    pub displays: Vec<DisplayInfo>,
    pub max_refresh_hz: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NicKind {
    Ethernet,
    DirectCable,
    Wifi,
    Other,
}

impl NicKind {
    pub fn label_vi(&self) -> &'static str {
        match self {
            NicKind::Ethernet => "LAN Dây",
            NicKind::DirectCable => "Nối thẳng",
            NicKind::Wifi => "Wi-Fi",
            NicKind::Other => "Mạng",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanInterface {
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub kind: NicKind,
}

pub fn compute_broadcast_ip(ip: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    let ip_u = u32::from(ip);
    let mask_u = u32::from(netmask);
    Ipv4Addr::from(ip_u | !mask_u)
}

pub fn get_windows_build_number() -> u32 {
    unsafe {
        let mut info: OSVERSIONINFOW = zeroed();
        info.dwOSVersionInfoSize = size_of::<OSVERSIONINFOW>() as u32;
        if RtlGetVersion(&mut info) == 0 {
            return info.dwBuildNumber;
        }
    }
    0
}

pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token: *mut c_void = null_mut();
        if OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) == 0 {
            return false;
        }
        let mut elevated: u32 = 0;
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            20, // TokenElevation
            &mut elevated as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevated != 0
    }
}

pub struct SingleInstanceGuard {
    handle: *mut c_void,
}

impl SingleInstanceGuard {
    pub fn try_acquire() -> Option<Self> {
        let mutex_name = to_wide("Local\\LANStream_SingleInstance_v1");
        unsafe {
            let handle = CreateMutexW(null(), 0, mutex_name.as_ptr());
            if handle.is_null() {
                return Some(Self { handle });
            }
            if GetLastError() == 183 {
                CloseHandle(handle);
                let title = to_wide("LANStream");
                let hwnd = FindWindowW(null(), title.as_ptr());
                if !hwnd.is_null() {
                    ShowWindow(hwnd, 9); // SW_RESTORE
                    SetForegroundWindow(hwnd);
                }
                return None;
            }
            Some(Self { handle })
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Kernel Job Object ensuring child processes (`sunshine.exe`, `Moonlight.exe`) die immediately if `LANStream` exits or crashes.
pub struct JobGuard {
    handle: *mut c_void,
}

unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl JobGuard {
    pub fn new() -> Option<Self> {
        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return None;
            }
            let mut info: JobObjectExtendedLimitInformation = zeroed();
            info.BasicLimitInformation.LimitFlags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            let ok = SetInformationJobObject(
                job,
                9, // JobObjectExtendedLimitInformation
                &info as *const _ as *const c_void,
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { handle: job })
        }
    }

    pub fn assign_pid(&self, pid: u32) {
        if self.handle.is_null() || pid == 0 {
            return;
        }
        unsafe {
            let proc_handle = OpenProcess(0x0100 | 0x0001, 0, pid); // PROCESS_SET_QUOTA | PROCESS_TERMINATE
            if !proc_handle.is_null() {
                AssignProcessToJobObject(self.handle, proc_handle);
                CloseHandle(proc_handle);
            }
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

pub fn detect_gpus_and_displays() -> GpuDisplayReport {
    let mut gpus = Vec::new();

    unsafe {
        let iid_factory1 = GUID {
            data1: 0x770aae78,
            data2: 0xf26f,
            data3: 0x4dba,
            data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
        };
        let mut factory: *mut c_void = null_mut();
        if CreateDXGIFactory1(&iid_factory1, &mut factory) >= 0 && !factory.is_null() {
            let f_vtable = *(factory as *const *const *const c_void);
            let enum_adapters1: extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                std::mem::transmute(*f_vtable.add(12));

            let mut idx = 0u32;
            loop {
                let mut adapter: *mut c_void = null_mut();
                let hr = enum_adapters1(factory, idx, &mut adapter);
                if hr < 0 || adapter.is_null() {
                    break;
                }
                let a_vtable = *(adapter as *const *const *const c_void);
                let get_desc1: extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> i32 =
                    std::mem::transmute(*a_vtable.add(10));
                let mut desc: DxgiAdapterDesc1 = zeroed();
                if get_desc1(adapter, &mut desc) >= 0 && (desc.Flags & 2) == 0 {
                    let name = from_wide_fixed(&desc.Description);
                    if !name.is_empty() && !name.eq_ignore_ascii_case("Microsoft Basic Render Driver") {
                        gpus.push(GpuInfo {
                            name,
                            vendor_id: desc.VendorId,
                            vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
                        });
                    }
                }
                com_release(adapter);
                idx += 1;
            }
            com_release(factory);
        }
    }

    let mut displays = Vec::new();
    unsafe {
        let mut idx = 0u32;
        loop {
            let mut dd: DisplayDeviceW = zeroed();
            dd.cb = size_of::<DisplayDeviceW>() as u32;
            if EnumDisplayDevicesW(null(), idx, &mut dd, 0) == 0 {
                break;
            }
            if (dd.StateFlags & 0x1) != 0 {
                let mut dm: DevModeW = zeroed();
                dm.dmSize = size_of::<DevModeW>() as u16;
                if EnumDisplaySettingsW(dd.DeviceName.as_ptr(), 0xFFFF_FFFF, &mut dm) != 0 {
                    let dev_name = from_wide_fixed(&dd.DeviceName);
                    let is_primary = (dd.StateFlags & 0x4) != 0;
                    let hz = dm.dmDisplayFrequency.max(60);
                    let label = format!(
                        "{} ({}x{} @ {}Hz{})",
                        dev_name,
                        dm.dmPelsWidth,
                        dm.dmPelsHeight,
                        hz,
                        if is_primary { " - Chính" } else { "" }
                    );
                    displays.push(DisplayInfo {
                        device_name: dev_name,
                        label,
                        width: dm.dmPelsWidth,
                        height: dm.dmPelsHeight,
                        refresh_hz: hz,
                        is_primary,
                    });
                }
            }
            idx += 1;
        }
    }

    let has_nvidia = gpus.iter().any(|g| g.vendor_id == 0x10DE);
    let has_intel = gpus.iter().any(|g| g.vendor_id == 0x8086);
    let has_amd = gpus.iter().any(|g| g.vendor_id == 0x1002);

    let primary_gpu = gpus
        .iter()
        .find(|g| g.vendor_id == 0x10DE || g.vendor_id == 0x1002)
        .or_else(|| gpus.first())
        .map(|g| g.name.clone())
        .unwrap_or_else(|| "--".to_owned());

    let max_refresh_hz = displays
        .iter()
        .filter(|d| d.is_primary)
        .map(|d| d.refresh_hz)
        .chain(displays.iter().map(|d| d.refresh_hz))
        .max()
        .unwrap_or(60);

    GpuDisplayReport {
        gpus,
        primary_gpu,
        has_nvidia,
        has_intel,
        has_amd,
        displays,
        max_refresh_hz,
    }
}

fn is_virtual_adapter(name: &str, desc: &str) -> bool {
    let joined = format!("{name} {desc}").to_ascii_lowercase();
    const VIRTUAL_MARKERS: [&str; 14] = [
        "wsl",
        "hyper-v",
        "vethernet",
        "vmware",
        "virtualbox",
        "tap-",
        "wintun",
        "wireguard",
        "zerotier",
        "tailscale",
        "radmin",
        "hamachi",
        "cloudflare warp",
        "loopback",
    ];
    VIRTUAL_MARKERS.iter().any(|m| joined.contains(m))
}

fn prefix_len_to_mask(prefix: u8) -> Ipv4Addr {
    if prefix == 0 {
        return Ipv4Addr::new(0, 0, 0, 0);
    }
    let shift = 32u32.saturating_sub(prefix as u32);
    Ipv4Addr::from((u32::MAX.checked_shl(shift)).unwrap_or(0))
}

pub fn list_lan_interfaces() -> Vec<LanInterface> {
    let mut out = Vec::new();
    unsafe {
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u8> = vec![0; size as usize];
        let mut ret = GetAdaptersAddresses(
            2,    // AF_INET
            0x10, // GAA_FLAG_INCLUDE_PREFIX
            null(),
            buf.as_mut_ptr() as *mut IpAdapterAddresses,
            &mut size,
        );
        if ret == 111 {
            buf.resize(size as usize, 0);
            ret = GetAdaptersAddresses(
                2,
                0x10,
                null(),
                buf.as_mut_ptr() as *mut IpAdapterAddresses,
                &mut size,
            );
        }
        if ret != 0 {
            return out;
        }

        let mut cur = buf.as_ptr() as *const IpAdapterAddresses;
        while !cur.is_null() {
            let adapter = &*cur;
            if adapter.OperStatus == 1 && adapter.IfType != 24 {
                let friendly = from_wide_ptr(adapter.FriendlyName);
                let desc = from_wide_ptr(adapter.Description);
                if !is_virtual_adapter(&friendly, &desc) {
                    let mut uni = adapter.FirstUnicastAddress;
                    while !uni.is_null() {
                        let u = &*uni;
                        if !u.Address.lpSockaddr.is_null() {
                            let sin = &*u.Address.lpSockaddr;
                            if sin.sin_family == 2 {
                                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr));
                                if !ip.is_loopback() {
                                    let oct = ip.octets();
                                    let netmask = prefix_len_to_mask(u.OnLinkPrefixLength);
                                    let broadcast = compute_broadcast_ip(ip, netmask);
                                    let kind = if oct[0] == 169 && oct[1] == 254 {
                                        NicKind::DirectCable
                                    } else if adapter.IfType == 71
                                        || friendly.to_ascii_lowercase().contains("wi-fi")
                                        || desc.to_ascii_lowercase().contains("wireless")
                                    {
                                        NicKind::Wifi
                                    } else if adapter.IfType == 6 {
                                        NicKind::Ethernet
                                    } else {
                                        NicKind::Other
                                    };
                                    out.push(LanInterface {
                                        name: if friendly.is_empty() { desc.clone() } else { friendly.clone() },
                                        address: ip,
                                        netmask,
                                        broadcast,
                                        kind,
                                    });
                                }
                            }
                        }
                        uni = u.Next;
                    }
                }
            }
            cur = adapter.Next;
        }
    }

    out.sort_by_key(|a| (a.kind, a.address));
    out
}

pub fn list_audio_render_endpoints() -> Vec<String> {
    let mut endpoints = Vec::new();
    unsafe {
        let co = CoInitializeEx(null(), 0x0); // COINIT_MULTITHREADED
        let need_uninit = co == 0 || co == 1;

        let clsid_enum = GUID {
            data1: 0xbcde0395,
            data2: 0xe52f,
            data3: 0x467c,
            data4: [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e],
        };
        let iid_enum = GUID {
            data1: 0xa95664d2,
            data2: 0x9614,
            data3: 0x4f35,
            data4: [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
        };
        let pkey_friendly = PropertyKey {
            fmtid: GUID {
                data1: 0xa45c254e,
                data2: 0xdf1c,
                data3: 0x4efd,
                data4: [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0],
            },
            pid: 14,
        };

        let mut enumerator: *mut c_void = null_mut();
        if CoCreateInstance(&clsid_enum, null(), 0x17, &iid_enum, &mut enumerator) >= 0 && !enumerator.is_null() {
            let e_vt = *(enumerator as *const *const *const c_void);
            let enum_endpoints: extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
                std::mem::transmute(*e_vt.add(3));
            let mut collection: *mut c_void = null_mut();
            if enum_endpoints(enumerator, 0, 1, &mut collection) >= 0 && !collection.is_null() {
                let c_vt = *(collection as *const *const *const c_void);
                let get_count: extern "system" fn(*mut c_void, *mut u32) -> i32 =
                    std::mem::transmute(*c_vt.add(3));
                let item_fn: extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                    std::mem::transmute(*c_vt.add(4));
                let mut count = 0u32;
                if get_count(collection, &mut count) >= 0 {
                    for i in 0..count {
                        let mut dev: *mut c_void = null_mut();
                        if item_fn(collection, i, &mut dev) >= 0 && !dev.is_null() {
                            let d_vt = *(dev as *const *const *const c_void);
                            let open_props: extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                                std::mem::transmute(*d_vt.add(4));
                            let mut store: *mut c_void = null_mut();
                            if open_props(dev, 0, &mut store) >= 0 && !store.is_null() {
                                let s_vt = *(store as *const *const *const c_void);
                                let get_val: extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32 =
                                    std::mem::transmute(*s_vt.add(5));
                                let mut pv: PropVariant = zeroed();
                                if get_val(store, &pkey_friendly, &mut pv) >= 0 && pv.vt == 31 && pv.val1 != 0 {
                                    let name = from_wide_ptr(pv.val1 as *const u16);
                                    if !name.is_empty() && !endpoints.contains(&name) {
                                        endpoints.push(name);
                                    }
                                }
                                PropVariantClear(&mut pv);
                                com_release(store);
                            }
                            com_release(dev);
                        }
                    }
                }
                com_release(collection);
            }
            com_release(enumerator);
        }

        if need_uninit {
            CoUninitialize();
        }
    }
    endpoints
}

pub fn pick_preferred_vb_cable(endpoints: &[String]) -> Option<String> {
    endpoints
        .iter()
        .find(|n| n.eq_ignore_ascii_case("CABLE Input (VB-Audio Virtual Cable)"))
        .or_else(|| {
            endpoints.iter().find(|n| {
                let low = n.to_ascii_lowercase();
                low.contains("vb-audio") && low.contains("cable input")
            })
        })
        .cloned()
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn winhttp_local_https(
    port: u16,
    method: &str,
    req_path: &str,
    basic_auth: Option<(&str, &str)>,
    json_body: Option<&str>,
    timeout_ms: i32,
) -> Result<(u16, String), String> {
    unsafe {
        let agent = to_wide("LANStream/1.0");
        let h_session = WinHttpOpen(agent.as_ptr(), 1, null(), null(), 0);
        if h_session.is_null() {
            return Err("WinHttpOpen failed".to_owned());
        }
        WinHttpSetTimeouts(h_session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let host_w = to_wide("127.0.0.1");
        let h_conn = WinHttpConnect(h_session, host_w.as_ptr(), port, 0);
        if h_conn.is_null() {
            WinHttpCloseHandle(h_session);
            return Err("WinHttpConnect failed".to_owned());
        }

        let verb_w = to_wide(method);
        let path_w = to_wide(req_path);
        let h_req = WinHttpOpenRequest(
            h_conn,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            0x0080_0000, // WINHTTP_FLAG_SECURE
        );
        if h_req.is_null() {
            WinHttpCloseHandle(h_conn);
            WinHttpCloseHandle(h_session);
            return Err("WinHttpOpenRequest failed".to_owned());
        }

        let sec_flags: u32 = 0x3300; // SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS
        WinHttpSetOption(h_req, 31, &sec_flags as *const u32 as *const c_void, size_of::<u32>() as u32);

        let mut hdrs = String::new();
        if let Some((user, pass)) = basic_auth {
            let encoded = base64_encode(format!("{user}:{pass}").as_bytes());
            hdrs.push_str(&format!("Authorization: Basic {encoded}\r\n"));
        }
        if json_body.is_some() {
            hdrs.push_str("Content-Type: application/json\r\n");
        }

        let hdrs_w = if hdrs.is_empty() { None } else { Some(to_wide(&hdrs)) };
        let body_bytes = json_body.map(|s| s.as_bytes()).unwrap_or(&[]);
        let sent = WinHttpSendRequest(
            h_req,
            hdrs_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null()),
            hdrs_w.as_ref().map(|_| u32::MAX).unwrap_or(0),
            if body_bytes.is_empty() { null() } else { body_bytes.as_ptr() as *const c_void },
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        );

        let result = if sent == 0 || WinHttpReceiveResponse(h_req, null_mut()) == 0 {
            Err("WinHttp request to local Sunshine failed".to_owned())
        } else {
            let mut status: u32 = 0;
            let mut status_len = size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                h_req,
                19 | 0x2000_0000, // WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER
                null(),
                &mut status as *mut u32 as *mut c_void,
                &mut status_len,
                null_mut(),
            );

            let mut body_out = Vec::new();
            loop {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(h_req, &mut avail) == 0 || avail == 0 {
                    break;
                }
                let mut chunk = vec![0u8; avail as usize];
                let mut read_n: u32 = 0;
                if WinHttpReadData(h_req, chunk.as_mut_ptr() as *mut c_void, avail, &mut read_n) == 0 || read_n == 0 {
                    break;
                }
                body_out.extend_from_slice(&chunk[..read_n as usize]);
            }
            Ok((status as u16, String::from_utf8_lossy(&body_out).into_owned()))
        };

        WinHttpCloseHandle(h_req);
        WinHttpCloseHandle(h_conn);
        WinHttpCloseHandle(h_session);
        result
    }
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

pub fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let trimmed = url.trim();
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("URL cập nhật phải bắt đầu bằng https://".to_owned());
    };

    if rest.is_empty() || rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL cập nhật không hợp lệ.".to_owned());
    }

    let no_frag = rest.split('#').next().unwrap_or(rest);
    let split_idx = match (no_frag.find('/'), no_frag.find('?')) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => no_frag.len(),
    };

    let authority = &no_frag[..split_idx];
    let raw_path = &no_frag[split_idx..];
    if authority.is_empty() || authority.contains('@') {
        return Err("Tên miền trong URL cập nhật không hợp lệ.".to_owned());
    }

    let (host, port) = if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err("Máy chủ trong URL cập nhật không hợp lệ.".to_owned());
        }
        let port: u16 = p_str
            .parse()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| "Cổng trong URL cập nhật không hợp lệ.".to_owned())?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), if is_https { 443 } else { 80 })
    };

    if !is_https && host != "127.0.0.1" {
        return Err("Từ chối kết nối HTTP không mã hóa tới máy chủ ngoài.".to_owned());
    }

    let path = if raw_path.is_empty() {
        "/".to_owned()
    } else if raw_path.starts_with('?') {
        format!("/{raw_path}")
    } else {
        raw_path.to_owned()
    };

    Ok((is_https, host, port, path))
}

struct WinHttpResponse {
    req: WinHttpHandle,
    _conn: WinHttpHandle,
    _session: WinHttpHandle,
    status: u16,
}

fn winhttp_open_get(url: &str, accept_json: bool, timeout_ms: i32) -> Result<WinHttpResponse, String> {
    let (is_https, host, port, path) = parse_http_url(url)?;

    unsafe {
        let agent = to_wide("LANStream-Updater/1.0");
        let mut h_session_raw = WinHttpOpen(agent.as_ptr(), 4, null(), null(), 0); // WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        if h_session_raw.is_null() {
            h_session_raw = WinHttpOpen(agent.as_ptr(), 0, null(), null(), 0); // WINHTTP_ACCESS_TYPE_DEFAULT_PROXY
        }
        if h_session_raw.is_null() {
            return Err(format!("WinHttpOpen thất bại ({})", GetLastError()));
        }
        let session = WinHttpHandle(h_session_raw);
        WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let host_w = to_wide(&host);
        let h_conn_raw = WinHttpConnect(session.0, host_w.as_ptr(), port, 0);
        if h_conn_raw.is_null() {
            return Err(format!("WinHttpConnect thất bại ({})", GetLastError()));
        }
        let conn = WinHttpHandle(h_conn_raw);

        let verb_w = to_wide("GET");
        let path_w = to_wide(&path);
        let flags = if is_https { 0x0080_0000 } else { 0 }; // WINHTTP_FLAG_SECURE
        let h_req_raw = WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        );
        if h_req_raw.is_null() {
            return Err(format!("WinHttpOpenRequest thất bại ({})", GetLastError()));
        }
        let req = WinHttpHandle(h_req_raw);

        if is_https {
            let policy: u32 = 2; // WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP
            WinHttpSetOption(
                req.0,
                88, // WINHTTP_OPTION_REDIRECT_POLICY
                &policy as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let hdrs_w = if accept_json {
            Some(to_wide("Accept: application/json\r\n"))
        } else {
            None
        };
        let sent = WinHttpSendRequest(
            req.0,
            hdrs_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null()),
            hdrs_w.as_ref().map(|_| u32::MAX).unwrap_or(0),
            null(),
            0,
            0,
            0,
        );
        if sent == 0 || WinHttpReceiveResponse(req.0, null_mut()) == 0 {
            return Err(format!("Không kết nối được tới máy chủ ({})", GetLastError()));
        }

        let mut status: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            19 | 0x2000_0000, // WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER
            null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            null_mut(),
        );

        Ok(WinHttpResponse {
            req,
            _conn: conn,
            _session: session,
            status: status as u16,
        })
    }
}

pub fn winhttp_https_get(url: &str, timeout_ms: i32) -> Result<(u16, String), String> {
    const MAX_JSON_BYTES: usize = 256 * 1024;
    let resp = winhttp_open_get(url, true, timeout_ms)?;

    unsafe {
        let mut body_out = Vec::new();
        while body_out.len() < MAX_JSON_BYTES {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(resp.req.0, &mut avail) == 0 {
                return Err(format!("Lỗi đọc dữ liệu phản hồi ({})", GetLastError()));
            }
            if avail == 0 {
                break;
            }
            let remaining = MAX_JSON_BYTES - body_out.len();
            let to_read = (avail as usize).min(remaining).min(64 * 1024) as u32;
            let mut chunk = vec![0u8; to_read as usize];
            let mut read_n: u32 = 0;
            if WinHttpReadData(
                resp.req.0,
                chunk.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read_n,
            ) == 0
            {
                return Err(format!("WinHttpReadData thất bại ({})", GetLastError()));
            }
            if read_n == 0 {
                break;
            }
            body_out.extend_from_slice(&chunk[..read_n as usize]);
        }

        Ok((resp.status, String::from_utf8_lossy(&body_out).into_owned()))
    }
}

pub fn winhttp_https_post_json(
    url: &str,
    json_body: &str,
    timeout_ms: i32,
) -> Result<(u16, String), String> {
    const MAX_RESP_BYTES: usize = 64 * 1024;
    let (is_https, host, port, path) = parse_http_url(url)?;

    unsafe {
        let agent = to_wide("LANStream-Telemetry/1.2");
        let mut h_session_raw = WinHttpOpen(agent.as_ptr(), 4, null(), null(), 0);
        if h_session_raw.is_null() {
            h_session_raw = WinHttpOpen(agent.as_ptr(), 0, null(), null(), 0);
        }
        if h_session_raw.is_null() {
            return Err(format!("WinHttpOpen thất bại ({})", GetLastError()));
        }
        let session = WinHttpHandle(h_session_raw);
        WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let host_w = to_wide(&host);
        let h_conn_raw = WinHttpConnect(session.0, host_w.as_ptr(), port, 0);
        if h_conn_raw.is_null() {
            return Err(format!("WinHttpConnect thất bại ({})", GetLastError()));
        }
        let conn = WinHttpHandle(h_conn_raw);

        let verb_w = to_wide("POST");
        let path_w = to_wide(&path);
        let flags = if is_https { 0x0080_0000 } else { 0 };
        let h_req_raw = WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        );
        if h_req_raw.is_null() {
            return Err(format!("WinHttpOpenRequest thất bại ({})", GetLastError()));
        }
        let req = WinHttpHandle(h_req_raw);

        if is_https {
            let policy: u32 = 2;
            WinHttpSetOption(
                req.0,
                88,
                &policy as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let hdrs_w = to_wide("Content-Type: application/json; charset=utf-8\r\nAccept: application/json\r\n");
        let body_bytes = json_body.as_bytes();
        let body_ptr = if body_bytes.is_empty() {
            null()
        } else {
            body_bytes.as_ptr() as *const c_void
        };
        let body_len = body_bytes.len().min(u32::MAX as usize) as u32;
        let sent = WinHttpSendRequest(
            req.0,
            hdrs_w.as_ptr(),
            u32::MAX,
            body_ptr,
            body_len,
            body_len,
            0,
        );
        if sent == 0 || WinHttpReceiveResponse(req.0, null_mut()) == 0 {
            return Err(format!("Không gửi được dữ liệu lên máy chủ ({})", GetLastError()));
        }

        let mut status: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            19 | 0x2000_0000,
            null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            null_mut(),
        );

        let mut body_out = Vec::new();
        while body_out.len() < MAX_RESP_BYTES {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req.0, &mut avail) == 0 {
                break;
            }
            if avail == 0 {
                break;
            }
            let remaining = MAX_RESP_BYTES - body_out.len();
            let to_read = (avail as usize).min(remaining).min(16 * 1024) as u32;
            let mut chunk = vec![0u8; to_read as usize];
            let mut read_n: u32 = 0;
            if WinHttpReadData(
                req.0,
                chunk.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read_n,
            ) == 0
                || read_n == 0
            {
                break;
            }
            body_out.extend_from_slice(&chunk[..read_n as usize]);
        }

        Ok((status as u16, String::from_utf8_lossy(&body_out).into_owned()))
    }
}

pub fn winhttp_download_to_file(
    url: &str,
    dest: &Path,
    timeout_ms: i32,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<u64, String> {
    const CHUNK_BYTES: usize = 64 * 1024;
    let resp = winhttp_open_get(url, false, timeout_ms)?;
    if resp.status != 200 {
        return Err(format!("Máy chủ trả về HTTP {} khi tải bản cập nhật.", resp.status));
    }

    unsafe {
        let mut cl_buf = [0u16; 64];
        let mut cl_len = (cl_buf.len() * size_of::<u16>()) as u32;
        let total_bytes = if WinHttpQueryHeaders(
            resp.req.0,
            5, // WINHTTP_QUERY_CONTENT_LENGTH
            null(),
            cl_buf.as_mut_ptr() as *mut c_void,
            &mut cl_len,
            null_mut(),
        ) != 0
        {
            from_wide_fixed(&cl_buf).parse::<u64>().ok()
        } else {
            None
        };

        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;
            }
        }

        let part_path = dest.with_extension("part");
        let mut file = std::fs::File::create(&part_path)
            .map_err(|e| format!("Không tạo được tệp tạm {}: {e}", part_path.display()))?;

        let mut downloaded: u64 = 0;
        let mut buf = vec![0u8; CHUNK_BYTES];
        on_progress(0, total_bytes);

        let stream_res: Result<(), String> = (|| {
            loop {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(resp.req.0, &mut avail) == 0 {
                    return Err(format!("Mất kết nối khi tải xuống ({})", GetLastError()));
                }
                if avail == 0 {
                    break;
                }
                let mut remaining_avail = avail as usize;
                while remaining_avail > 0 {
                    let to_read = remaining_avail.min(CHUNK_BYTES) as u32;
                    let mut read_n: u32 = 0;
                    if WinHttpReadData(
                        resp.req.0,
                        buf.as_mut_ptr() as *mut c_void,
                        to_read,
                        &mut read_n,
                    ) == 0
                    {
                        return Err(format!("Lỗi đọc dữ liệu tải xuống ({})", GetLastError()));
                    }
                    if read_n == 0 {
                        break;
                    }
                    let n = read_n as usize;
                    file.write_all(&buf[..n])
                        .map_err(|e| format!("Lỗi ghi tệp tải xuống: {e}"))?;
                    downloaded += n as u64;
                    remaining_avail = remaining_avail.saturating_sub(n);
                    on_progress(downloaded, total_bytes);
                }
            }
            file.flush()
                .map_err(|e| format!("Lỗi lưu bộ đệm tệp tải xuống: {e}"))?;
            Ok(())
        })();

        drop(file);

        if let Err(err) = stream_res {
            let _ = std::fs::remove_file(&part_path);
            return Err(err);
        }

        if let Some(expected_len) = total_bytes {
            if downloaded != expected_len {
                let _ = std::fs::remove_file(&part_path);
                return Err(format!(
                    "Tải xuống bị thiếu dữ liệu ({downloaded}/{expected_len} bytes)."
                ));
            }
        }

        std::fs::rename(&part_path, dest).map_err(|e| {
            let _ = std::fs::remove_file(&part_path);
            format!("Không đổi tên được tệp cài đặt tạm: {e}")
        })?;

        Ok(downloaded)
    }
}

pub fn spawn_pair_window_mask(pid: u32, stop_flag: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    struct MaskCtx {
        target_pid: u32,
    }
    extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
        unsafe {
            let ctx = &*(lparam as *const MaskCtx);
            let mut wpid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.target_pid {
                let ex = GetWindowLongPtrW(hwnd, -20);
                let next = ex | 0x0008_0000 | 0x0000_0080; // WS_EX_LAYERED | WS_EX_TOOLWINDOW
                if next != ex {
                    SetWindowLongPtrW(hwnd, -20, next);
                }
                SetLayeredWindowAttributes(hwnd, 0, 0, 0x2);
            }
            1
        }
    }

    thread::spawn(move || {
        let ctx = MaskCtx { target_pid: pid };
        while !stop_flag.load(Ordering::Relaxed) {
            unsafe {
                EnumWindows(enum_cb, &ctx as *const MaskCtx as isize);
            }
            thread::sleep(Duration::from_millis(50));
        }
    })
}

pub fn spawn_receiver_window_guard(
    pid: u32,
    feed_title: String,
    prevent_minimize_freeze: bool,
    stop_flag: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    struct GuardCtx {
        target_pid: u32,
        title_w: Vec<u16>,
        title_str: String,
        anti_freeze: bool,
    }
    extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
        unsafe {
            let ctx = &*(lparam as *const GuardCtx);
            let mut wpid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.target_pid && IsWindowVisible(hwnd) != 0 {
                let ex = GetWindowLongPtrW(hwnd, -20);
                if (ex & 0x0000_0080) == 0 {
                    let mut buf = [0u16; 256];
                    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                    let cur = if n > 0 {
                        String::from_utf16_lossy(&buf[..n as usize])
                    } else {
                        String::new()
                    };
                    if cur != ctx.title_str {
                        SetWindowTextW(hwnd, ctx.title_w.as_ptr());
                    }
                    if ctx.anti_freeze && IsIconic(hwnd) != 0 {
                        ShowWindow(hwnd, 4); // SW_SHOWNOACTIVATE
                        SetWindowPos(hwnd, 1, 0, 0, 0, 0, 0x0002 | 0x0001 | 0x0010); // HWND_BOTTOM | NOMOVE | NOSIZE | NOACTIVATE
                    }
                }
            }
            1
        }
    }

    thread::spawn(move || {
        let ctx = GuardCtx {
            target_pid: pid,
            title_w: to_wide(&feed_title),
            title_str: feed_title,
            anti_freeze: prevent_minimize_freeze,
        };
        while !stop_flag.load(Ordering::Relaxed) {
            unsafe {
                EnumWindows(enum_cb, &ctx as *const GuardCtx as isize);
            }
            thread::sleep(Duration::from_millis(400));
        }
    })
}

pub fn spawn_headless_window_cloak(pid: u32, stop_flag: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    struct CloakCtx {
        target_pid: u32,
    }
    extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
        unsafe {
            let ctx = &*(lparam as *const CloakCtx);
            let mut wpid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.target_pid {
                let style = GetWindowLongPtrW(hwnd, -16);
                if (style & 0x4000_0000) == 0 {
                    let ex = GetWindowLongPtrW(hwnd, -20);
                    let desired = ex | 0x0008_0000 | 0x0000_0080 | 0x0000_0020 | 0x0800_0000;
                    if desired != ex {
                        SetWindowLongPtrW(hwnd, -20, desired);
                    }
                    SetLayeredWindowAttributes(hwnd, 0, 0, 0x2);
                    if IsIconic(hwnd) != 0 {
                        ShowWindow(hwnd, 4); // SW_SHOWNOACTIVATE
                    }
                    SetWindowPos(hwnd, 1, 0, 0, 0, 0, 0x0002 | 0x0001 | 0x0010);
                }
            }
            1
        }
    }

    thread::spawn(move || {
        let ctx = CloakCtx { target_pid: pid };
        while !stop_flag.load(Ordering::Relaxed) {
            unsafe {
                EnumWindows(enum_cb, &ctx as *const CloakCtx as isize);
            }
            thread::sleep(Duration::from_millis(20));
        }
    })
}

pub fn inspect_process_windows_cloaked(pid: u32) -> bool {
    struct CheckCtx {
        target_pid: u32,
        all_cloaked: bool,
    }
    extern "system" fn enum_cb(hwnd: *mut c_void, lparam: isize) -> i32 {
        unsafe {
            let ctx = &mut *(lparam as *mut CheckCtx);
            let mut wpid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.target_pid && IsWindowVisible(hwnd) != 0 {
                let style = GetWindowLongPtrW(hwnd, -16);
                if (style & 0x4000_0000) == 0 {
                    let ex = GetWindowLongPtrW(hwnd, -20);
                    let has_cloak = (ex & (0x0008_0000 | 0x0000_0080)) == (0x0008_0000 | 0x0000_0080);
                    if !has_cloak || IsIconic(hwnd) != 0 {
                        ctx.all_cloaked = false;
                        return 0;
                    }
                }
            }
            1
        }
    }

    let mut ctx = CheckCtx {
        target_pid: pid,
        all_cloaked: true,
    };
    unsafe {
        EnumWindows(enum_cb, &mut ctx as *mut CheckCtx as isize);
    }
    ctx.all_cloaked
}

unsafe fn read_hklm_reg_sz(subkey: &str, value_name: Option<&str>) -> Option<String> {
    const HKEY_LOCAL_MACHINE: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;

    let subkey_w = to_wide(subkey);
    let mut h_key = 0isize;
    if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey_w.as_ptr(), 0, KEY_READ, &mut h_key) != 0 {
        return None;
    }
    let val_w = value_name.map(to_wide);
    let mut buf = [0u16; 1024];
    let mut bytes = (buf.len() * size_of::<u16>()) as u32;
    let mut val_type = 0u32;
    let rc = RegQueryValueExW(
        h_key,
        val_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null()),
        null_mut(),
        &mut val_type,
        buf.as_mut_ptr() as *mut u8,
        &mut bytes,
    );
    RegCloseKey(h_key);
    if rc != 0 || (val_type != 1 && val_type != 2) {
        return None;
    }
    let s = from_wide_fixed(&buf);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn check_vcam_registered() -> bool {
    const HKEY_LOCAL_MACHINE: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;

    unsafe {
        let Some(vid_dll) = read_hklm_reg_sz(
            r"SOFTWARE\Classes\CLSID\{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}\InprocServer32",
            None,
        ) else {
            return false;
        };
        if !Path::new(&vid_dll).exists() {
            return false;
        }

        let Some(aud_dll) = read_hklm_reg_sz(
            r"SOFTWARE\Classes\CLSID\{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}\InprocServer32",
            None,
        ) else {
            return false;
        };
        if !Path::new(&aud_dll).exists() {
            return false;
        }

        let vid_cat_subkey = to_wide(
            r"SOFTWARE\Classes\CLSID\{860BB310-5D01-11d0-BD3B-00A0C911CE86}\Instance\{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}",
        );
        let mut h_cat = 0isize;
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            vid_cat_subkey.as_ptr(),
            0,
            KEY_READ,
            &mut h_cat,
        ) != 0
        {
            return false;
        }
        RegCloseKey(h_cat);

        match read_hklm_reg_sz(
            r"SOFTWARE\Classes\CLSID\{33D9A762-90C8-11d0-BD43-00A0C911CE86}\Instance\{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}",
            Some("FriendlyName"),
        ) {
            Some(name) if name == "LANStream Capture Card" => true,
            _ => false,
        }
    }
}

pub fn register_vcam_dll(dll_path: &Path, elevated: bool) -> Result<bool, String> {
    if !dll_path.exists() {
        return Err(format!(
            "Không tìm thấy driver Capture Card: {}",
            dll_path.display()
        ));
    }
    let dll_str = dll_path.display().to_string();
    if elevated {
        let status = Command::new("regsvr32.exe")
            .args(["/s", &dll_str])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Chạy regsvr32 thất bại: {e}"))?;
        if !status.success() {
            return Err("Không thể đăng ký driver Capture Card với Windows.".to_owned());
        }
    } else {
        let verb = to_wide("runas");
        let file = to_wide("regsvr32.exe");
        let params = to_wide(&format!("/s \"{dll_str}\""));
        unsafe {
            let mut sei: ShellExecuteInfoW = zeroed();
            sei.cbSize = size_of::<ShellExecuteInfoW>() as u32;
            sei.fMask = 0x0000_0040;
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.lpParameters = params.as_ptr();
            sei.nShow = 0;
            if ShellExecuteExW(&mut sei) == 0 || sei.hProcess.is_null() {
                return Err("Đã hủy cấp quyền Admin cài đặt Capture Card ảo.".to_owned());
            }
            WaitForSingleObject(sei.hProcess, 15_000);
            CloseHandle(sei.hProcess);
        }
    }
    Ok(check_vcam_registered())
}

pub fn check_firewall_ready() -> bool {
    let out = Command::new("netsh")
        .args(["advfirewall", "firewall", "show", "rule", "name=LANStream Engine"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(o) => {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .to_ascii_lowercase()
                    .contains("lanstream engine")
        }
        Err(_) => false,
    }
}

pub fn install_firewall_rules(
    app_exe: &Path,
    sunshine_exe: &Path,
    moonlight_exe: &Path,
    elevated: bool,
) -> Result<bool, String> {
    let mut cmds = Vec::new();
    let add_program_rule = |cmds: &mut Vec<String>, name: &str, exe: &Path| {
        cmds.push(format!("netsh advfirewall firewall delete rule name=\"{name}\" >nul 2>&1"));
        if exe.exists() {
            cmds.push(format!(
                "netsh advfirewall firewall add rule name=\"{name}\" dir=in action=allow program=\"{}\" enable=yes profile=any",
                exe.display()
            ));
        }
    };

    add_program_rule(&mut cmds, "LANStream App", app_exe);
    add_program_rule(&mut cmds, "LANStream Engine", sunshine_exe);
    add_program_rule(&mut cmds, "LANStream Client", moonlight_exe);
    cmds.push("netsh advfirewall firewall delete rule name=\"LANStream UDP\" >nul 2>&1".to_owned());
    cmds.push("netsh advfirewall firewall add rule name=\"LANStream UDP\" dir=in action=allow protocol=UDP localport=48195,47998-48010,48198-48210 enable=yes profile=any".to_owned());
    cmds.push("netsh advfirewall firewall delete rule name=\"LANStream TCP\" >nul 2>&1".to_owned());
    cmds.push("netsh advfirewall firewall add rule name=\"LANStream TCP\" dir=in action=allow protocol=TCP localport=48196,48197,47984,47989,47990,48010,48184,48189,48190,48210 enable=yes profile=any".to_owned());

    let joined = cmds.join(" & ");
    if elevated {
        let status = Command::new("cmd.exe")
            .args(["/C", &joined])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("cmd.exe failed: {e}"))?;
        if !status.success() {
            return Err("Không thể áp dụng quy tắc netsh.".to_owned());
        }
    } else {
        let verb = to_wide("runas");
        let file = to_wide("cmd.exe");
        let params = to_wide(&format!("/C {joined}"));
        unsafe {
            let mut sei: ShellExecuteInfoW = zeroed();
            sei.cbSize = size_of::<ShellExecuteInfoW>() as u32;
            sei.fMask = 0x0000_0040; // SEE_MASK_NOCLOSEPROCESS
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.lpParameters = params.as_ptr();
            sei.nShow = 0; // SW_HIDE
            if ShellExecuteExW(&mut sei) == 0 || sei.hProcess.is_null() {
                return Err("Đã hủy cấp quyền Admin mở Tường lửa LAN.".to_owned());
            }
            WaitForSingleObject(sei.hProcess, 20_000);
            let mut exit_code = 1u32;
            GetExitCodeProcess(sei.hProcess, &mut exit_code);
            CloseHandle(sei.hProcess);
        }
    }

    Ok(check_firewall_ready())
}

pub fn query_disk_space(path: &Path) -> Option<(u64, u64)> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    for candidate in path.ancestors() {
        let s = candidate.as_os_str().to_string_lossy();
        if s.is_empty() {
            continue;
        }
        let mut normalized = s.into_owned();
        // UNC roots (\\server\share) need a trailing backslash for GetDiskFreeSpaceExW.
        if normalized.starts_with(r"\\") && !normalized.ends_with('\\') {
            normalized.push('\\');
        }
        let wide = to_wide(&normalized);
        let mut free_avail = 0u64;
        let mut total_bytes = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total_bytes),
                None,
            )
            .is_ok()
        };
        if ok && total_bytes > 0 {
            return Some((free_avail, total_bytes));
        }
    }
    None
}

fn extract_smb_share_root(path_str: &str) -> Option<String> {
    let trimmed = path_str.trim();
    if !trimmed.starts_with(r"\\") {
        return None;
    }
    let rest = trimmed.trim_start_matches('\\');
    let mut parts = rest.split('\\').filter(|p| !p.is_empty());
    let server = parts.next()?;
    let share = parts.next()?;
    Some(format!(r"\\{server}\{share}"))
}

pub fn connect_smb_share_if_needed(path_str: &str, user: &str, pass: &str) -> Result<(), String> {
    let Some(share_root) = extract_smb_share_root(path_str) else {
        return Ok(());
    };

    // Fast path: already connected/accessible without prompt when credentials are omitted.
    if user.trim().is_empty() && pass.trim().is_empty() {
        if Path::new(&share_root).exists() || query_disk_space(Path::new(&share_root)).is_some() {
            return Ok(());
        }
    }

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::NetworkManagement::WNet::{
        WNetAddConnection2W, NETRESOURCEW, NET_CONNECT_FLAGS, RESOURCETYPE_DISK,
    };

    let mut remote_w = to_wide(&share_root);
    let user_w = (!user.trim().is_empty()).then(|| to_wide(user.trim()));
    let pass_w = (!pass.is_empty()).then(|| to_wide(pass));

    let nr = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: PWSTR(remote_w.as_mut_ptr()),
        ..unsafe { std::mem::zeroed() }
    };

    let pass_ptr = pass_w
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());
    let user_ptr = user_w
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let err = unsafe { WNetAddConnection2W(&nr, pass_ptr, user_ptr, NET_CONNECT_FLAGS(0)) };
    // 0 = NO_ERROR, 85 = ERROR_ALREADY_ASSIGNED, 1219 = ERROR_SESSION_CREDENTIAL_CONFLICT (already connected)
    if err.0 == 0 || err.0 == 85 || err.0 == 1219 {
        return Ok(());
    }

    let detail = match err.0 {
        5 | 1326 => "Sai tài khoản/mật khẩu hoặc NAS từ chối truy cập (Access Denied).".to_owned(),
        53 | 67 | 1203 => "Không tìm thấy máy chủ SMB hoặc sai tên thư mục chia sẻ (\\IP\\Share).".to_owned(),
        121 => "Quá thời gian kết nối SMB tới NAS.".to_owned(),
        code => format!("Mã lỗi Windows SMB #{code}."),
    };
    Err(format!("Không kết nối được SMB {share_root}: {detail}"))
}

pub fn pick_folder_dialog(title: &str, initial: Option<&Path>) -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
        FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    unsafe {
        let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let co_inited = co_hr.is_ok();

        let result: Option<PathBuf> = (|| {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dlg.GetOptions().ok()?;
            let _ = dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR);
            let title_w = to_wide(title);
            let _ = dlg.SetTitle(PCWSTR(title_w.as_ptr()));

            if let Some(init_dir) = initial {
                if init_dir.exists() {
                    let init_w = to_wide(&init_dir.to_string_lossy());
                    if let Ok(item) = SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                        PCWSTR(init_w.as_ptr()),
                        None,
                    ) {
                        let _ = dlg.SetFolder(&item);
                    }
                }
            }

            if dlg.Show(None).is_err() {
                return None;
            }
            let item: IShellItem = dlg.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let selected = pwstr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            selected
        })();

        if co_inited {
            CoUninitialize();
        }
        result
    }
}

/// Invalidates Windows SMB redirector directory listing cache and notifies File Explorer shells.
pub fn notify_explorer_dir_updated(dir: &Path) {
    if !dir.exists() {
        return;
    }
    if let Ok(mut rd) = std::fs::read_dir(dir) {
        let _ = rd.next();
    }
    let dir_str = dir.to_string_lossy();
    let trimmed = dir_str.trim();
    if trimmed.is_empty() {
        return;
    }
    let wide = to_wide(trimmed);
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEDIR,
            SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
            wide.as_ptr() as *const c_void,
            null(),
        );
    }
}

/// Refreshes File Explorer views for the target recording directory and known mapped NAS paths.
pub fn refresh_known_nas_explorer_dirs(extra_dir: Option<&Path>) {
    let mut refreshed: Vec<PathBuf> = Vec::new();
    let mut try_refresh = |p: &Path| {
        if !p.exists() || refreshed.iter().any(|prev| prev.as_os_str().eq_ignore_ascii_case(p.as_os_str())) {
            return;
        }
        notify_explorer_dir_updated(p);
        refreshed.push(p.to_path_buf());
    };
    if let Some(extra) = extra_dir {
        try_refresh(extra);
    }
    try_refresh(Path::new(r"Z:\LANStream"));
    try_refresh(Path::new(r"Z:\Media\LANStream"));
}

/// Returns the newest non-empty `LANStream_*.mp4` recording inside `dir`.
pub fn newest_lanstream_mp4_in_dir(dir: &Path) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("LANStream_") || !name_str.ends_with(".mp4") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let replace = best
            .as_ref()
            .map(|(best_t, best_p)| (mtime, entry.path()) > (*best_t, best_p.clone()))
            .unwrap_or(true);
        if replace {
            best = Some((mtime, entry.path()));
        }
    }
    best.map(|(_, path)| path)
}

fn is_tailscale_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

fn detect_lan_route_hijacked_by_tailscale() -> bool {
    for nic in list_lan_interfaces() {
        if !matches!(nic.kind, NicKind::Ethernet | NicKind::Wifi) {
            continue;
        }
        let o = nic.address.octets();
        let peer_last = if o[3] == 1 { 2 } else { 1 };
        let peer = Ipv4Addr::new(o[0], o[1], o[2], peer_last);
        if let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
            if sock.connect((peer, 48195)).is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    if is_tailscale_cgnat(*v4.ip()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn prefs_indicate_exit_node_blocking_lan(json_bytes: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(json_bytes) else {
        return false;
    };
    let exit_id = val
        .get("ExitNodeID")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let allow_lan = val
        .get("ExitNodeAllowLANAccess")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    !exit_id.is_empty() && !allow_lan
}

fn tailscale_exit_node_blocks_lan(ts_exe: &Path) -> bool {
    let Ok(out) = Command::new(ts_exe)
        .args(["debug", "prefs"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    out.status.success() && prefs_indicate_exit_node_blocking_lan(&out.stdout)
}

/// Ensures Tailscale Exit Node / accepted subnet routes never hijack local physical LAN traffic.
pub fn ensure_tailscale_lan_access() -> Option<String> {
    let candidates = [
        Path::new(r"C:\Program Files\Tailscale\tailscale.exe"),
        Path::new(r"C:\Program Files (x86)\Tailscale\tailscale.exe"),
    ];
    let ts_exe = candidates.into_iter().find(|p| p.exists())?;

    let hijacked = detect_lan_route_hijacked_by_tailscale();
    let wfp_blocked = tailscale_exit_node_blocks_lan(ts_exe);
    if !hijacked && !wfp_blocked {
        return None;
    }

    let _ = Command::new(ts_exe)
        .args(["set", "--exit-node-allow-lan-access=true", "--accept-routes=false"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    thread::sleep(Duration::from_millis(250));
    if detect_lan_route_hijacked_by_tailscale() {
        let _ = Command::new(ts_exe)
            .args(["set", "--exit-node="])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    Some(
        "Phát hiện Tailscale chiếm đường mạng nội bộ; đã tự chuyển lưu lượng LAN đi thẳng không vòng qua VPN."
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_struct_sizes_and_live_hardware_detection() {
        assert_eq!(size_of::<JobObjectExtendedLimitInformation>(), 144);
        assert_eq!(size_of::<DxgiAdapterDesc1>(), 312);
        assert_eq!(size_of::<DisplayDeviceW>(), 840);
        assert_eq!(size_of::<DevModeW>(), 220);

        let build = get_windows_build_number();
        assert!(build >= 10240, "Expected Windows build >= 10240, got {build}");

        let hw = detect_gpus_and_displays();
        let nics = list_lan_interfaces();
        let audio = list_audio_render_endpoints();

        let synthetic_audio = vec![
            "Speakers (Realtek)".to_owned(),
            "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
        ];
        assert_eq!(
            pick_preferred_vb_cable(&synthetic_audio).as_deref(),
            Some("CABLE Input (VB-Audio Virtual Cable)")
        );

        if std::env::var_os("CI").is_none() {
            assert!(!hw.gpus.is_empty(), "Expected DXGI to detect at least 1 GPU");
            assert!(
                !hw.displays.is_empty(),
                "Expected EnumDisplayDevicesW to detect at least 1 active display"
            );
            assert!(!nics.is_empty(), "Expected at least 1 active non-virtual IPv4 NIC");
            assert!(
                !audio.is_empty(),
                "Expected at least 1 active WASAPI audio playback endpoint"
            );
        }

        assert_eq!(
            compute_broadcast_ip(Ipv4Addr::new(192, 168, 1, 25), Ipv4Addr::new(255, 255, 255, 0)),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert_eq!(
            compute_broadcast_ip(Ipv4Addr::new(169, 254, 12, 34), Ipv4Addr::new(255, 255, 0, 0)),
            Ipv4Addr::new(169, 254, 255, 255)
        );
    }

    #[test]
    fn parse_http_url_allows_https_and_loopback_only() {
        assert_eq!(
            parse_http_url("https://github.com/namhbcf1/lanstream/releases/latest/download/latest.json").unwrap(),
            (
                true,
                "github.com".to_owned(),
                443,
                "/namhbcf1/lanstream/releases/latest/download/latest.json".to_owned(),
            )
        );
        assert_eq!(
            parse_http_url("https://example.com:8443?tag=v1.0.1#frag").unwrap(),
            (true, "example.com".to_owned(), 8443, "/?tag=v1.0.1".to_owned())
        );
        assert_eq!(
            parse_http_url("http://127.0.0.1:50123/LANStream-Setup.exe").unwrap(),
            (
                false,
                "127.0.0.1".to_owned(),
                50123,
                "/LANStream-Setup.exe".to_owned(),
            )
        );
        assert!(parse_http_url("http://github.com/namhbcf1/lanstream").is_err());
        assert!(parse_http_url("http://192.168.1.50/setup.exe").is_err());
        assert!(parse_http_url("ftp://github.com/file.exe").is_err());
    }

    #[test]
    fn query_disk_space_returns_valid_capacity_for_existing_and_nested_paths() {
        let base = std::env::temp_dir();
        let (free_b, total_b) =
            query_disk_space(&base).expect("temp_dir must report valid NTFS/ReFS capacity");
        assert!(total_b > 0);
        assert!(free_b <= total_b);

        let non_existent_child = base
            .join("lanstream_nonexistent_dir_v130")
            .join("nested_child");
        let (child_free, child_total) = query_disk_space(&non_existent_child)
            .expect("ancestor walk should resolve parent volume capacity");
        assert_eq!(child_total, total_b);
        assert!(child_free > 0);
        assert!(extract_smb_share_root(r"\\192.168.1.99\LANStream\2026").as_deref() == Some(r"\\192.168.1.99\LANStream"));
        assert!(extract_smb_share_root(r"D:\Recordings").is_none());

        let probe_dir = base.join(format!("lanstream_newest_mp4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&probe_dir);
        std::fs::create_dir_all(&probe_dir).unwrap();
        assert!(newest_lanstream_mp4_in_dir(&probe_dir).is_none());
        let empty_f = probe_dir.join("LANStream_empty.mp4");
        let older_f = probe_dir.join("LANStream_2026_older.mp4");
        let newer_f = probe_dir.join("LANStream_2026_newer.mp4");
        let other_f = probe_dir.join("unrelated.mp4");
        std::fs::write(&empty_f, b"").unwrap();
        std::fs::write(&older_f, b"old").unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(&newer_f, b"new").unwrap();
        std::fs::write(&other_f, b"other").unwrap();
        assert_eq!(newest_lanstream_mp4_in_dir(&probe_dir), Some(newer_f));
        notify_explorer_dir_updated(&probe_dir);
        let _ = std::fs::remove_dir_all(&probe_dir);

        assert!(is_tailscale_cgnat(Ipv4Addr::new(100, 69, 168, 63)));
        assert!(!is_tailscale_cgnat(Ipv4Addr::new(192, 168, 1, 51)));
        assert!(prefs_indicate_exit_node_blocking_lan(
            br#"{"ExitNodeID":"nTXtsL8nV121CNTRL","ExitNodeAllowLANAccess":false}"#
        ));
        assert!(!prefs_indicate_exit_node_blocking_lan(
            br#"{"ExitNodeID":"nTXtsL8nV121CNTRL","ExitNodeAllowLANAccess":true}"#
        ));
        assert!(!prefs_indicate_exit_node_blocking_lan(
            br#"{"ExitNodeID":"","ExitNodeAllowLANAccess":false}"#
        ));
    }
}
