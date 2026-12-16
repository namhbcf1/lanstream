use crate::win_native::{list_lan_interfaces, LanInterface, NicKind};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const LAN_DISCOVERY_PORT: u16 = 48195;
pub const LAN_PAIR_PORT: u16 = 48196;
pub const DISCOVERY_PROTO: &str = "lanstream-v1";

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub host_id: String,
    pub host_name: String,
    pub ip: String,
    pub gpu_name: String,
    pub refresh_hz: u32,
    pub stream_port: u16,
    pub pair_port: u16,
    pub capture_method: String,
    pub encoder_method: String,
    pub view_only: bool,
    #[serde(default)]
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireInfo {
    ok: bool,
    proto: String,
    #[serde(rename = "type", default)]
    msg_type: String,
    #[serde(rename = "hostId")]
    host_id: String,
    #[serde(rename = "hostName")]
    host_name: String,
    #[serde(rename = "gpuName")]
    gpu_name: String,
    #[serde(rename = "refreshHz")]
    refresh_hz: u32,
    #[serde(rename = "streamPort")]
    stream_port: u16,
    #[serde(rename = "pairPort")]
    pair_port: u16,
    #[serde(rename = "captureMethod")]
    capture_method: String,
    #[serde(rename = "encoderMethod")]
    encoder_method: String,
    #[serde(rename = "viewOnly")]
    view_only: bool,
}

#[derive(Debug, Deserialize)]
struct AutoPairPayload {
    pin: String,
    #[serde(rename = "clientName", default)]
    client_name: String,
}

#[derive(Debug, Clone)]
pub struct SenderMetadata {
    pub host_id: String,
    pub host_name: String,
    pub gpu_name: String,
    pub refresh_hz: u32,
    pub stream_port: u16,
    pub capture_method: String,
    pub encoder_method: String,
    pub view_only: bool,
}

pub type PairCallback =
    Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync + 'static>;

pub struct SenderHub {
    #[allow(dead_code)]
    pub pair_port: u16,
    #[allow(dead_code)]
    pub discovery_port: u16,
    stop_flag: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl SenderHub {
    pub fn start(
        metadata: SenderMetadata,
        pair_port: u16,
        discovery_port: u16,
        on_pair: PairCallback,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("0.0.0.0", pair_port))
            .map_err(|e| format!("Không mở được cổng LAN /auto-pair {pair_port}: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking failed: {e}"))?;
        let actual_pair_port = listener
            .local_addr()
            .map_err(|e| format!("local_addr failed: {e}"))?
            .port();

        let udp = UdpSocket::bind(("0.0.0.0", discovery_port))
            .map_err(|e| format!("Không mở được cổng UDP dò LAN {discovery_port}: {e}"))?;
        let _ = udp.set_broadcast(true);
        let _ = udp.set_read_timeout(Some(Duration::from_millis(250)));
        let actual_discovery_port = udp
            .local_addr()
            .map_err(|e| format!("udp local_addr failed: {e}"))?
            .port();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let shared_meta = Arc::new(Mutex::new(metadata));

        let http_meta = Arc::clone(&shared_meta);
        let http_stop = Arc::clone(&stop_flag);
        let http_log = Arc::clone(&on_log);
        let http_thread = thread::spawn(move || {
            while !http_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, peer)) => {
                        let _ = stream.set_nonblocking(false);
                        let meta = http_meta.lock().map(|g| g.clone()).unwrap();
                        let pair_fn = Arc::clone(&on_pair);
                        let log_fn = Arc::clone(&http_log);
                        thread::spawn(move || {
                            handle_http_client(&mut stream, peer, &meta, actual_pair_port, pair_fn, log_fn);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(35));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(80));
                    }
                }
            }
        });

        let udp_meta = Arc::clone(&shared_meta);
        let udp_stop = Arc::clone(&stop_flag);
        let udp_thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut last_bcast = now_epoch_ms().saturating_sub(2000);
            while !udp_stop.load(Ordering::Relaxed) {
                let now = now_epoch_ms();
                if now.saturating_sub(last_bcast) >= 1400 {
                    last_bcast = now;
                    let meta = udp_meta.lock().map(|g| g.clone()).unwrap();
                    let packet = build_wire_json(&meta, actual_pair_port, "ANNOUNCE");
                    let mut targets: HashSet<Ipv4Addr> = HashSet::new();
                    targets.insert(Ipv4Addr::new(255, 255, 255, 255));
                    for nic in list_lan_interfaces() {
                        targets.insert(nic.broadcast);
                    }
                    for target in targets {
                        let _ = udp.send_to(packet.as_bytes(), SocketAddr::from((target, actual_discovery_port)));
                    }
                }

                if let Ok((n, src)) = udp.recv_from(&mut buf) {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&buf[..n]) {
                        let proto = val.get("proto").and_then(|v| v.as_str()).unwrap_or("");
                        let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if proto == DISCOVERY_PROTO && typ == "DISCOVER" {
                            let meta = udp_meta.lock().map(|g| g.clone()).unwrap();
                            let reply = build_wire_json(&meta, actual_pair_port, "ANNOUNCE");
                            let _ = udp.send_to(reply.as_bytes(), src);
                        }
                    }
                }
            }
        });

        Ok(Self {
            pair_port: actual_pair_port,
            discovery_port: actual_discovery_port,
            stop_flag,
            threads: vec![http_thread, udp_thread],
        })
    }

    pub fn stop(self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        for h in self.threads {
            let _ = h.join();
        }
    }
}

fn build_wire_json(meta: &SenderMetadata, pair_port: u16, msg_type: &str) -> String {
    serde_json::to_string(&WireInfo {
        ok: true,
        proto: DISCOVERY_PROTO.to_owned(),
        msg_type: msg_type.to_owned(),
        host_id: meta.host_id.clone(),
        host_name: meta.host_name.clone(),
        gpu_name: meta.gpu_name.clone(),
        refresh_hz: meta.refresh_hz,
        stream_port: meta.stream_port,
        pair_port,
        capture_method: meta.capture_method.clone(),
        encoder_method: meta.encoder_method.clone(),
        view_only: meta.view_only,
    })
    .unwrap_or_default()
}

fn write_http_json(stream: &mut TcpStream, status: u16, reason: &str, json_body: &str) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        json_body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(json_body.as_bytes());
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let mut raw = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    let mut header_end = None;

    while raw.len() < 16_384 {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
            break;
        }
    }

    let hdr_end = header_end?;
    let hdr_text = String::from_utf8_lossy(&raw[..hdr_end]);
    let mut lines = hdr_text.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let path = parts.next()?.split('?').next()?.to_owned();

    let content_len: usize = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
        .min(8192);

    while raw.len() < hdr_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
    }

    let body = String::from_utf8_lossy(&raw[hdr_end..raw.len().min(hdr_end + content_len)]).into_owned();
    Some((method, path, body))
}

fn handle_http_client(
    stream: &mut TcpStream,
    peer: SocketAddr,
    meta: &SenderMetadata,
    pair_port: u16,
    on_pair: PairCallback,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    let Some((method, path, body)) = read_http_request(stream) else {
        return;
    };

    if method == "GET" && path == "/info" {
        let info = build_wire_json(meta, pair_port, "INFO");
        write_http_json(stream, 200, "OK", &info);
        return;
    }

    if method == "POST" && path == "/auto-pair" {
        let Ok(payload) = serde_json::from_str::<AutoPairPayload>(&body) else {
            write_http_json(stream, 400, "Bad Request", r#"{"ok":false,"errorCode":"INVALID_JSON"}"#);
            return;
        };

        let pin = payload.pin.trim();
        if pin.len() != 4 || !pin.chars().all(|c| c.is_ascii_digit()) {
            write_http_json(stream, 400, "Bad Request", r#"{"ok":false,"errorCode":"INVALID_PIN"}"#);
            return;
        }

        let client_name = if payload.client_name.trim().is_empty() {
            peer.ip().to_string()
        } else {
            payload.client_name.trim().chars().take(64).collect()
        };

        match on_pair(pin, &client_name, &peer.ip().to_string()) {
            Ok(()) => {
                on_log(format!("Đã ghép nối tự động với Máy 2: {client_name} ({})", peer.ip()));
                let ok_body = format!(r#"{{"ok":true,"streamPort":{}}}"#, meta.stream_port);
                write_http_json(stream, 200, "OK", &ok_body);
            }
            Err(err) => {
                let is_pending = err.contains("Chưa thấy yêu cầu ghép nối đang chờ");
                if !is_pending {
                    on_log(format!("Ghép nối {} chưa khớp: {err}", peer.ip()));
                }
                let (status_code, reason, code) = if is_pending {
                    (409, "Conflict", "PAIR_PENDING")
                } else {
                    (502, "Bad Gateway", "PAIR_FAILED")
                };
                let msg = serde_json::to_string(&serde_json::json!({
                    "ok": false,
                    "errorCode": code,
                    "message": err
                }))
                .unwrap_or_default();
                write_http_json(stream, status_code, reason, &msg);
            }
        }
        return;
    }

    write_http_json(stream, 404, "Not Found", r#"{"ok":false,"errorCode":"NOT_FOUND"}"#);
}

fn parse_seed_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let host = raw.trim().split(':').next()?.trim();
    if host.is_empty() {
        return None;
    }
    let ip: Ipv4Addr = host.parse().ok()?;
    (!ip.is_unspecified()).then_some(ip)
}

pub struct ReceiverScanner {
    hosts: Arc<Mutex<HashMap<String, DiscoveredHost>>>,
    seed_ips: Arc<Mutex<HashSet<Ipv4Addr>>>,
    stop_flag: Arc<AtomicBool>,
    scan_now_flag: Arc<AtomicBool>,
    deep_sweep_flag: Arc<AtomicBool>,
    thread_handle: Option<thread::JoinHandle<()>>,
}

impl ReceiverScanner {
    pub fn start(discovery_port: u16, pair_port: u16) -> Result<Self, String> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .map_err(|e| format!("Không mở được UDP scanner: {e}"))?;
        let _ = socket.set_broadcast(true);
        let _ = socket.set_read_timeout(Some(Duration::from_millis(180)));

        let hosts = Arc::new(Mutex::new(HashMap::<String, DiscoveredHost>::new()));
        let seed_ips = Arc::new(Mutex::new(HashSet::<Ipv4Addr>::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let scan_now_flag = Arc::new(AtomicBool::new(true));
        let deep_sweep_flag = Arc::new(AtomicBool::new(false));

        let th_hosts = Arc::clone(&hosts);
        let th_seeds = Arc::clone(&seed_ips);
        let th_stop = Arc::clone(&stop_flag);
        let th_scan = Arc::clone(&scan_now_flag);
        let th_sweep = Arc::clone(&deep_sweep_flag);

        let handle = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut last_probe = 0u64;
            let started_at = now_epoch_ms();
            let mut last_sweep_ms = 0u64;

            while !th_stop.load(Ordering::Relaxed) {
                let now = now_epoch_ms();
                if th_scan.swap(false, Ordering::Relaxed) || now.saturating_sub(last_probe) >= 1400 {
                    last_probe = now;
                    let discover_pkt =
                        format!(r#"{{"proto":"{DISCOVERY_PROTO}","type":"DISCOVER","ts":{now}}}"#);
                    let mut targets: HashSet<SocketAddr> = HashSet::new();
                    targets.insert(SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), discovery_port)));
                    targets.insert(SocketAddr::from((Ipv4Addr::new(255, 255, 255, 255), discovery_port)));
                    for nic in list_lan_interfaces() {
                        targets.insert(SocketAddr::from((nic.broadcast, discovery_port)));
                    }

                    let seed_list: Vec<Ipv4Addr> = th_seeds
                        .lock()
                        .map(|s| s.iter().copied().collect())
                        .unwrap_or_default();
                    for ip in &seed_list {
                        targets.insert(SocketAddr::from((*ip, discovery_port)));
                    }

                    let mut stale_checks: Vec<(Ipv4Addr, u16)> = Vec::new();
                    let mut known_ips: HashSet<Ipv4Addr> = HashSet::new();
                    if let Ok(map) = th_hosts.lock() {
                        for h in map.values() {
                            if let Ok(ip) = h.ip.trim().parse::<Ipv4Addr>() {
                                known_ips.insert(ip);
                                targets.insert(SocketAddr::from((ip, discovery_port)));
                                if now.saturating_sub(h.last_seen_ms) > 7500 {
                                    stale_checks.push((ip, if h.pair_port > 0 { h.pair_port } else { pair_port }));
                                }
                            }
                        }
                    }

                    for addr in targets {
                        let _ = socket.send_to(discover_pkt.as_bytes(), addr);
                    }

                    let mut tcp_refreshed: Vec<DiscoveredHost> = Vec::new();
                    for (ip, pport) in stale_checks {
                        if let Ok(h) = probe_host_info_tcp(ip, pport, Duration::from_millis(500)) {
                            tcp_refreshed.push(h);
                        }
                    }
                    for seed_ip in seed_list {
                        if !known_ips.contains(&seed_ip) {
                            if let Ok(h) = probe_host_info_tcp(seed_ip, pair_port, Duration::from_millis(450)) {
                                tcp_refreshed.push(h);
                            }
                        }
                    }

                    let nics = list_lan_interfaces();
                    let after_now = now_epoch_ms();
                    if let Ok(mut map) = th_hosts.lock() {
                        for h in tcp_refreshed {
                            upsert_discovered_host(&mut map, h, &nics, after_now);
                        }
                        map.retain(|_, h| after_now.saturating_sub(h.last_seen_ms) <= 18_000);
                    }
                }

                // Drain all pending UDP replies cleanly.
                while let Ok((n, src)) = socket.recv_from(&mut buf) {
                    if let Ok(wire) = serde_json::from_slice::<WireInfo>(&buf[..n]) {
                        if wire.ok && wire.proto == DISCOVERY_PROTO && !wire.host_id.is_empty() {
                            insert_discovered_host(&th_hosts, src.ip().to_string(), wire);
                        }
                    }
                }

                // Auto fallback: if UDP broadcast is isolated between Wi-Fi and LAN AP, sweep /24 subnets.
                let host_count = th_hosts.lock().map(|m| m.len()).unwrap_or(0);
                let auto_due = host_count == 0
                    && ((last_sweep_ms == 0 && now.saturating_sub(started_at) >= 1800)
                        || (last_sweep_ms > 0 && now.saturating_sub(last_sweep_ms) >= 12_000));
                if auto_due {
                    th_sweep.store(true, Ordering::Relaxed);
                }

                if th_sweep.swap(false, Ordering::Relaxed) {
                    last_sweep_ms = now_epoch_ms();
                    let found = sweep_lan_subnets(pair_port);
                    let nics = list_lan_interfaces();
                    let sweep_now = now_epoch_ms();
                    if let Ok(mut map) = th_hosts.lock() {
                        for host in found {
                            upsert_discovered_host(&mut map, host, &nics, sweep_now);
                        }
                    }
                }
            }
        });

        Ok(Self {
            hosts,
            seed_ips,
            stop_flag,
            scan_now_flag,
            deep_sweep_flag,
            thread_handle: Some(handle),
        })
    }

    pub fn scan_now(&self) {
        self.scan_now_flag.store(true, Ordering::Relaxed);
        self.deep_sweep_flag.store(true, Ordering::Relaxed);
    }

    pub fn add_seed_ip(&self, raw: &str) {
        if let Some(ip) = parse_seed_ipv4(raw) {
            if let Ok(mut set) = self.seed_ips.lock() {
                if set.insert(ip) {
                    self.scan_now_flag.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn trigger_deep_sweep(&self) {
        self.deep_sweep_flag.store(true, Ordering::Relaxed);
    }

    pub fn upsert_manual(&self, host: DiscoveredHost) {
        if let Ok(mut map) = self.hosts.lock() {
            map.insert(host.host_id.clone(), host);
        }
    }

    pub fn hosts(&self) -> Vec<DiscoveredHost> {
        let Ok(map) = self.hosts.lock() else {
            return Vec::new();
        };
        let mut list: Vec<DiscoveredHost> = map.values().cloned().collect();
        list.sort_by(|a, b| a.host_name.cmp(&b.host_name));
        list
    }

    pub fn find_by_host_id(&self, host_id: &str) -> Option<DiscoveredHost> {
        self.hosts.lock().ok()?.get(host_id).cloned()
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread_handle.take() {
            let _ = h.join();
        }
    }
}

pub const LAN_NAS_PORT: u16 = 48197;
pub const LAN_NAS_DISCOVERY_PORT: u16 = 48198;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredNas {
    pub host_id: String,
    pub host_name: String,
    pub ip: String,
    pub nas_port: u16,
    pub free_gb: u64,
    pub total_gb: u64,
    pub file_count: u32,
    #[serde(skip)]
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct NasWireInfo {
    ok: bool,
    proto: String,
    #[serde(rename = "type")]
    msg_type: String,
    host_id: String,
    host_name: String,
    nas_port: u16,
    free_gb: u64,
    total_gb: u64,
    file_count: u32,
}

fn upsert_discovered_nas(
    map: &mut HashMap<String, DiscoveredNas>,
    mut incoming: DiscoveredNas,
    nics: &[LanInterface],
    now_ms: u64,
) {
    let (chosen_ip, chosen_seen_ms) = match map.get(&incoming.host_id) {
        Some(prev) if incoming.ip == "127.0.0.1" && prev.ip != "127.0.0.1" => {
            (prev.ip.clone(), now_ms)
        }
        Some(prev)
            if now_ms.saturating_sub(prev.last_seen_ms) < 5000
                && matches!(
                    classify_ip_nic_kind(&prev.ip, nics),
                    Some(NicKind::Ethernet | NicKind::DirectCable)
                )
                && matches!(classify_ip_nic_kind(&incoming.ip, nics), Some(NicKind::Wifi)) =>
        {
            (prev.ip.clone(), prev.last_seen_ms)
        }
        _ => (incoming.ip.clone(), now_ms),
    };
    incoming.ip = chosen_ip;
    incoming.last_seen_ms = chosen_seen_ms;
    map.insert(incoming.host_id.clone(), incoming);
}

fn ping_nas_tcp(ip: Ipv4Addr, port: u16, connect_timeout: Duration) -> Result<DiscoveredNas, String> {
    let addr = SocketAddr::from((ip, port));
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("Kết nối tới Kho NAS {ip}:{port} thất bại: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
    stream
        .write_all(b"PING\n")
        .map_err(|e| format!("Gửi lệnh kiểm tra Kho NAS lỗi: {e}"))?;

    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 512];
    while raw.len() < 4096 {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&tmp[..n]);
                if raw.contains(&b'\n') {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let line = String::from_utf8_lossy(&raw);
    let first_line = line.lines().next().unwrap_or("").trim();
    let wire: NasWireInfo = serde_json::from_str(first_line)
        .map_err(|e| format!("Phản hồi Kho NAS tại {ip}:{port} không hợp lệ: {e}"))?;
    if !wire.ok || wire.proto != DISCOVERY_PROTO || wire.msg_type != "NAS_HERE" {
        return Err("Thiết bị phản hồi không phải Kho Lưu Trữ LANStream NAS.".to_owned());
    }
    Ok(DiscoveredNas {
        host_id: wire.host_id,
        host_name: wire.host_name,
        ip: ip.to_string(),
        nas_port: if wire.nas_port > 0 { wire.nas_port } else { port },
        free_gb: wire.free_gb,
        total_gb: wire.total_gb,
        file_count: wire.file_count,
        last_seen_ms: now_epoch_ms(),
    })
}

pub fn probe_manual_nas_ip(ip_str: &str, default_port: u16) -> Result<DiscoveredNas, String> {
    let (ip, resolved_port) = crate::transport::resolve_host_and_port(ip_str, default_port)?;
    ping_nas_tcp(ip, resolved_port, Duration::from_millis(800))
}

fn sweep_nas_subnets(nas_port: u16) -> Vec<DiscoveredNas> {
    let nics = list_lan_interfaces();
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for nic in nics {
        if nic.kind == NicKind::DirectCable {
            continue;
        }
        let o = nic.address.octets();
        for host_octet in 1u8..=254 {
            let candidate = Ipv4Addr::new(o[0], o[1], o[2], host_octet);
            if candidate != nic.address && seen.insert(candidate) {
                candidates.push(candidate);
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    let queue = Arc::new(Mutex::new(candidates));
    let found = Arc::new(Mutex::new(Vec::<DiscoveredNas>::new()));
    let mut workers = Vec::with_capacity(64);
    for _ in 0..64 {
        let q = Arc::clone(&queue);
        let out = Arc::clone(&found);
        workers.push(thread::spawn(move || loop {
            let next_ip = q.lock().ok().and_then(|mut g| g.pop());
            let Some(ip) = next_ip else { break };
            if let Ok(nas) = ping_nas_tcp(ip, nas_port, Duration::from_millis(260)) {
                if let Ok(mut list) = out.lock() {
                    list.push(nas);
                }
            }
        }));
    }
    for w in workers {
        let _ = w.join();
    }
    found.lock().map(|g| g.clone()).unwrap_or_default()
}

pub struct NasScanner {
    nodes: Arc<Mutex<HashMap<String, DiscoveredNas>>>,
    seed_ips: Arc<Mutex<HashSet<Ipv4Addr>>>,
    stop_flag: Arc<AtomicBool>,
    scan_now_flag: Arc<AtomicBool>,
    deep_sweep_flag: Arc<AtomicBool>,
    thread_handle: Option<thread::JoinHandle<()>>,
}

impl NasScanner {
    pub fn start(discovery_port: u16, nas_port: u16) -> Result<Self, String> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .map_err(|e| format!("Không mở được UDP dò Kho NAS: {e}"))?;
        let _ = socket.set_broadcast(true);
        let _ = socket.set_read_timeout(Some(Duration::from_millis(180)));

        let nodes = Arc::new(Mutex::new(HashMap::<String, DiscoveredNas>::new()));
        let seed_ips = Arc::new(Mutex::new(HashSet::<Ipv4Addr>::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let scan_now_flag = Arc::new(AtomicBool::new(true));
        let deep_sweep_flag = Arc::new(AtomicBool::new(false));

        let th_nodes = Arc::clone(&nodes);
        let th_seeds = Arc::clone(&seed_ips);
        let th_stop = Arc::clone(&stop_flag);
        let th_scan = Arc::clone(&scan_now_flag);
        let th_sweep = Arc::clone(&deep_sweep_flag);

        let handle = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut last_probe = 0u64;
            let started_at = now_epoch_ms();
            let mut last_sweep_ms = 0u64;

            while !th_stop.load(Ordering::Relaxed) {
                let now = now_epoch_ms();
                if th_scan.swap(false, Ordering::Relaxed) || now.saturating_sub(last_probe) >= 1500 {
                    last_probe = now;
                    let pkt = format!(
                        r#"{{"proto":"{DISCOVERY_PROTO}","type":"NAS_DISCOVER","ts":{now}}}"#
                    );
                    let mut targets: HashSet<SocketAddr> = HashSet::new();
                    targets.insert(SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), discovery_port)));
                    targets.insert(SocketAddr::from((Ipv4Addr::new(255, 255, 255, 255), discovery_port)));
                    for nic in list_lan_interfaces() {
                        targets.insert(SocketAddr::from((nic.broadcast, discovery_port)));
                    }

                    let seed_list: Vec<Ipv4Addr> = th_seeds
                        .lock()
                        .map(|s| s.iter().copied().collect())
                        .unwrap_or_default();
                    for ip in &seed_list {
                        targets.insert(SocketAddr::from((*ip, discovery_port)));
                    }

                    let mut stale_checks: Vec<(Ipv4Addr, u16)> = Vec::new();
                    let mut known_ips: HashSet<Ipv4Addr> = HashSet::new();
                    if let Ok(map) = th_nodes.lock() {
                        for n in map.values() {
                            if let Ok(ip) = n.ip.trim().parse::<Ipv4Addr>() {
                                known_ips.insert(ip);
                                targets.insert(SocketAddr::from((ip, discovery_port)));
                                if now.saturating_sub(n.last_seen_ms) > 8000 {
                                    stale_checks.push((ip, if n.nas_port > 0 { n.nas_port } else { nas_port }));
                                }
                            }
                        }
                    }

                    for addr in targets {
                        let _ = socket.send_to(pkt.as_bytes(), addr);
                    }

                    let mut tcp_refreshed: Vec<DiscoveredNas> = Vec::new();
                    for (ip, nport) in stale_checks {
                        if let Ok(nas) = ping_nas_tcp(ip, nport, Duration::from_millis(500)) {
                            tcp_refreshed.push(nas);
                        }
                    }
                    for seed_ip in seed_list {
                        if !known_ips.contains(&seed_ip) {
                            if let Ok(nas) = ping_nas_tcp(seed_ip, nas_port, Duration::from_millis(450)) {
                                tcp_refreshed.push(nas);
                            }
                        }
                    }

                    let nics = list_lan_interfaces();
                    let after_now = now_epoch_ms();
                    if let Ok(mut map) = th_nodes.lock() {
                        for nas in tcp_refreshed {
                            upsert_discovered_nas(&mut map, nas, &nics, after_now);
                        }
                        map.retain(|_, n| after_now.saturating_sub(n.last_seen_ms) <= 20_000);
                    }
                }

                while let Ok((n, src)) = socket.recv_from(&mut buf) {
                    if let Ok(wire) = serde_json::from_slice::<NasWireInfo>(&buf[..n]) {
                        if wire.ok
                            && wire.proto == DISCOVERY_PROTO
                            && wire.msg_type == "NAS_HERE"
                            && !wire.host_id.is_empty()
                        {
                            let nics = list_lan_interfaces();
                            let incoming = DiscoveredNas {
                                host_id: wire.host_id,
                                host_name: wire.host_name,
                                ip: src.ip().to_string(),
                                nas_port: if wire.nas_port > 0 { wire.nas_port } else { nas_port },
                                free_gb: wire.free_gb,
                                total_gb: wire.total_gb,
                                file_count: wire.file_count,
                                last_seen_ms: now_epoch_ms(),
                            };
                            if let Ok(mut map) = th_nodes.lock() {
                                upsert_discovered_nas(&mut map, incoming, &nics, now_epoch_ms());
                            }
                        }
                    }
                }

                let count = th_nodes.lock().map(|m| m.len()).unwrap_or(0);
                let auto_due = count == 0
                    && ((last_sweep_ms == 0 && now.saturating_sub(started_at) >= 2000)
                        || (last_sweep_ms > 0 && now.saturating_sub(last_sweep_ms) >= 15_000));
                if auto_due {
                    th_sweep.store(true, Ordering::Relaxed);
                }

                if th_sweep.swap(false, Ordering::Relaxed) {
                    last_sweep_ms = now_epoch_ms();
                    let found = sweep_nas_subnets(nas_port);
                    let nics = list_lan_interfaces();
                    let sweep_now = now_epoch_ms();
                    if let Ok(mut map) = th_nodes.lock() {
                        for nas in found {
                            upsert_discovered_nas(&mut map, nas, &nics, sweep_now);
                        }
                    }
                }
            }
        });

        Ok(Self {
            nodes,
            seed_ips,
            stop_flag,
            scan_now_flag,
            deep_sweep_flag,
            thread_handle: Some(handle),
        })
    }

    pub fn scan_now(&self) {
        self.scan_now_flag.store(true, Ordering::Relaxed);
        self.deep_sweep_flag.store(true, Ordering::Relaxed);
    }

    pub fn add_seed_ip(&self, raw: &str) {
        if let Some(ip) = parse_seed_ipv4(raw) {
            if let Ok(mut set) = self.seed_ips.lock() {
                if set.insert(ip) {
                    self.scan_now_flag.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn upsert_manual(&self, nas: DiscoveredNas) {
        if let Ok(mut map) = self.nodes.lock() {
            map.insert(nas.host_id.clone(), nas);
        }
    }

    pub fn nodes(&self) -> Vec<DiscoveredNas> {
        let Ok(map) = self.nodes.lock() else {
            return Vec::new();
        };
        let mut list: Vec<DiscoveredNas> = map.values().cloned().collect();
        list.sort_by(|a, b| a.host_name.cmp(&b.host_name));
        list
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread_handle.take() {
            let _ = h.join();
        }
    }
}

fn classify_ip_nic_kind(ip_str: &str, nics: &[LanInterface]) -> Option<NicKind> {
    let ip: Ipv4Addr = ip_str.trim().parse().ok()?;
    let ip_u = u32::from(ip);
    nics.iter()
        .filter(|nic| {
            let mask_u = u32::from(nic.netmask);
            mask_u != 0 && (ip_u & mask_u) == (u32::from(nic.address) & mask_u)
        })
        .map(|nic| nic.kind)
        .min()
}

fn upsert_discovered_host(
    map: &mut HashMap<String, DiscoveredHost>,
    mut incoming: DiscoveredHost,
    nics: &[LanInterface],
    now_ms: u64,
) {
    let (chosen_ip, chosen_seen_ms) = match map.get(&incoming.host_id) {
        Some(prev) if incoming.ip == "127.0.0.1" && prev.ip != "127.0.0.1" => {
            (prev.ip.clone(), now_ms)
        }
        Some(prev)
            if now_ms.saturating_sub(prev.last_seen_ms) < 5000
                && matches!(
                    classify_ip_nic_kind(&prev.ip, nics),
                    Some(NicKind::Ethernet | NicKind::DirectCable)
                )
                && matches!(classify_ip_nic_kind(&incoming.ip, nics), Some(NicKind::Wifi)) =>
        {
            (prev.ip.clone(), prev.last_seen_ms)
        }
        _ => (incoming.ip.clone(), now_ms),
    };
    incoming.ip = chosen_ip;
    incoming.last_seen_ms = chosen_seen_ms;
    map.insert(incoming.host_id.clone(), incoming);
}

fn insert_discovered_host_with_nics(
    hosts: &Arc<Mutex<HashMap<String, DiscoveredHost>>>,
    sender_ip: String,
    wire: WireInfo,
    nics: &[LanInterface],
    now_ms: u64,
) {
    let Ok(mut map) = hosts.lock() else {
        return;
    };
    let incoming = DiscoveredHost {
        host_id: wire.host_id,
        host_name: wire.host_name,
        ip: sender_ip,
        gpu_name: wire.gpu_name,
        refresh_hz: wire.refresh_hz,
        stream_port: wire.stream_port,
        pair_port: wire.pair_port,
        capture_method: wire.capture_method,
        encoder_method: wire.encoder_method,
        view_only: wire.view_only,
        last_seen_ms: now_ms,
    };
    upsert_discovered_host(&mut map, incoming, nics, now_ms);
}

fn insert_discovered_host(
    hosts: &Arc<Mutex<HashMap<String, DiscoveredHost>>>,
    sender_ip: String,
    wire: WireInfo,
) {
    let nics = list_lan_interfaces();
    insert_discovered_host_with_nics(hosts, sender_ip, wire, &nics, now_epoch_ms());
}

fn http_exchange_tcp(
    ip: Ipv4Addr,
    port: u16,
    request_str: &str,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<(u16, String), String> {
    let addr = SocketAddr::from((ip, port));
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("Kết nối tới {ip}:{port} thất bại: {e}"))?;
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
    stream
        .write_all(request_str.as_bytes())
        .map_err(|e| format!("Gửi dữ liệu HTTP lỗi: {e}"))?;

    let mut resp = Vec::with_capacity(2048);
    let _ = stream.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp);
    let (hdr, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, body.to_owned()))
}

fn probe_host_info_tcp(
    ip: Ipv4Addr,
    resolved_port: u16,
    connect_timeout: Duration,
) -> Result<DiscoveredHost, String> {
    let req = format!("GET /info HTTP/1.1\r\nHost: {ip}:{resolved_port}\r\nConnection: close\r\n\r\n");
    let (status, body) = http_exchange_tcp(
        ip,
        resolved_port,
        &req,
        connect_timeout,
        Duration::from_millis(1500),
    )?;
    if status != 200 {
        return Err(format!(
            "Không thấy LANStream đang phát tại {ip}:{resolved_port} (HTTP {status})."
        ));
    }
    let wire: WireInfo =
        serde_json::from_str(&body).map_err(|e| format!("Phản hồi /info không hợp lệ: {e}"))?;
    if !wire.ok || wire.proto != DISCOVERY_PROTO {
        return Err("Thiết bị phản hồi không phải LANStream.".to_owned());
    }
    let effective_pair_port = if wire.pair_port > 0 {
        wire.pair_port
    } else {
        resolved_port
    };
    Ok(DiscoveredHost {
        host_id: wire.host_id,
        host_name: wire.host_name,
        ip: ip.to_string(),
        gpu_name: wire.gpu_name,
        refresh_hz: wire.refresh_hz,
        stream_port: wire.stream_port,
        pair_port: effective_pair_port,
        capture_method: wire.capture_method,
        encoder_method: wire.encoder_method,
        view_only: wire.view_only,
        last_seen_ms: now_epoch_ms(),
    })
}

pub fn probe_manual_ip(ip_str: &str, pair_port: u16) -> Result<DiscoveredHost, String> {
    let (ip, resolved_port) = crate::transport::resolve_host_and_port(ip_str, pair_port)?;
    let mut host = probe_host_info_tcp(ip, resolved_port, Duration::from_millis(1200))?;
    if resolved_port != pair_port {
        host.pair_port = resolved_port;
    }
    Ok(host)
}

pub fn post_auto_pair(
    ip_str: &str,
    pair_port: u16,
    pin: &str,
    client_name: &str,
) -> Result<(), String> {
    let (ip, resolved_port) = crate::transport::resolve_host_and_port(ip_str, pair_port)?;
    let json_body = serde_json::to_string(&serde_json::json!({
        "pin": pin,
        "clientName": client_name,
    }))
    .unwrap_or_default();
    let req = format!(
        "POST /auto-pair HTTP/1.1\r\nHost: {ip}:{resolved_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
        json_body.len()
    );
    let (status, body) = http_exchange_tcp(
        ip,
        resolved_port,
        &req,
        Duration::from_millis(1500),
        Duration::from_millis(10_000),
    )?;
    if status == 200 {
        return Ok(());
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return Err(msg.to_owned());
        }
    }
    Err(format!("Ghép nối thất bại (HTTP {status})."))
}

/// Scans all /24 subnets of active non-virtual physical NICs in parallel (< 1.5s) to beat AP client broadcast isolation.
pub fn sweep_lan_subnets(pair_port: u16) -> Vec<DiscoveredHost> {
    let nics = list_lan_interfaces();
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    for nic in nics {
        if nic.kind == NicKind::DirectCable {
            continue;
        }
        let o = nic.address.octets();
        for host_octet in 1u8..=254 {
            let candidate = Ipv4Addr::new(o[0], o[1], o[2], host_octet);
            if candidate != nic.address && seen.insert(candidate) {
                candidates.push(candidate);
            }
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    let queue = Arc::new(Mutex::new(candidates));
    let found = Arc::new(Mutex::new(Vec::<DiscoveredHost>::new()));
    let worker_count = 64;
    let mut workers = Vec::with_capacity(worker_count);

    for _ in 0..worker_count {
        let q = Arc::clone(&queue);
        let out = Arc::clone(&found);
        workers.push(thread::spawn(move || loop {
            let next_ip = match q.lock() {
                Ok(mut guard) => guard.pop(),
                Err(_) => None,
            };
            let Some(ip) = next_ip else { break };
            if let Ok(host) = probe_host_info_tcp(ip, pair_port, Duration::from_millis(260)) {
                if let Ok(mut list) = out.lock() {
                    list.push(host);
                }
            }
        }));
    }

    for w in workers {
        let _ = w.join();
    }

    found.lock().map(|g| g.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_completes_udp_probe_and_zero_auth_autopair() {
        let paired = Arc::new(Mutex::new(None::<(String, String)>));
        let paired_cb = Arc::clone(&paired);

        let meta = SenderMetadata {
            host_id: "rust-pc1-420".to_owned(),
            host_name: "PC1-VALORANT".to_owned(),
            gpu_name: "NVIDIA GeForce RTX 2070".to_owned(),
            refresh_hz: 420,
            stream_port: 47989,
            capture_method: "ddx".to_owned(),
            encoder_method: "nvenc".to_owned(),
            view_only: true,
        };

        let hub = SenderHub::start(
            meta,
            0,
            0,
            Arc::new(move |pin, client, _ip| {
                *paired_cb.lock().unwrap() = Some((pin.to_owned(), client.to_owned()));
                Ok(())
            }),
            Arc::new(|_| {}),
        )
        .expect("SenderHub should bind ephemeral ports");

        let scanner = ReceiverScanner::start(hub.discovery_port, hub.pair_port)
            .expect("ReceiverScanner should start");

        let mut found = None;
        for _ in 0..25 {
            if let Some(h) = scanner.find_by_host_id("rust-pc1-420") {
                found = Some(h);
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }

        let host = found.expect("Scanner should discover SenderHub via loopback/LAN UDP");
        assert_eq!(host.refresh_hz, 420);

        let probed = probe_manual_ip("127.0.0.1", hub.pair_port).expect("probe_manual_ip should work");
        assert_eq!(probed.gpu_name, "NVIDIA GeForce RTX 2070");

        let host_port_str = format!("localhost:{}", hub.pair_port);
        let probed_host_port =
            probe_manual_ip(&host_port_str, 48196).expect("probe_manual_ip should accept host:port");
        assert_eq!(probed_host_port.pair_port, hub.pair_port);

        let bad_pin = post_auto_pair("127.0.0.1", hub.pair_port, "bad", "PC2");
        assert!(bad_pin.is_err());

        post_auto_pair(&host_port_str, 48196, "1357", "PC2-OBS")
            .expect("post_auto_pair with host:port should succeed");

        assert_eq!(
            *paired.lock().unwrap(),
            Some(("1357".to_owned(), "PC2-OBS".to_owned()))
        );

        scanner.scan_now();
        assert!(scanner.scan_now_flag.load(Ordering::Relaxed) || scanner.deep_sweep_flag.load(Ordering::Relaxed) || scanner.find_by_host_id("rust-pc1-420").is_some());

        scanner.stop();
        hub.stop();
    }

    #[test]
    fn wired_subnet_priority_beats_recent_wifi_broadcast() {
        let hosts = Arc::new(Mutex::new(HashMap::<String, DiscoveredHost>::new()));
        let nics = vec![
            LanInterface {
                name: "Ethernet".to_owned(),
                address: Ipv4Addr::new(192, 168, 10, 2),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                broadcast: Ipv4Addr::new(192, 168, 10, 255),
                kind: NicKind::Ethernet,
            },
            LanInterface {
                name: "Direct".to_owned(),
                address: Ipv4Addr::new(169, 254, 12, 2),
                netmask: Ipv4Addr::new(255, 255, 0, 0),
                broadcast: Ipv4Addr::new(169, 254, 255, 255),
                kind: NicKind::DirectCable,
            },
            LanInterface {
                name: "Wi-Fi".to_owned(),
                address: Ipv4Addr::new(192, 168, 1, 20),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                broadcast: Ipv4Addr::new(192, 168, 1, 255),
                kind: NicKind::Wifi,
            },
        ];

        let wire = || WireInfo {
            ok: true,
            proto: DISCOVERY_PROTO.to_owned(),
            msg_type: "ANNOUNCE".to_owned(),
            host_id: "pc1-dual-nic".to_owned(),
            host_name: "PC1".to_owned(),
            gpu_name: "RTX 4080".to_owned(),
            refresh_hz: 420,
            stream_port: 47989,
            pair_port: 48196,
            capture_method: "ddx".to_owned(),
            encoder_method: "nvenc".to_owned(),
            view_only: true,
        };

        // 1. Ethernet arrives at t=10_000, Wi-Fi arrives at t=12_500 (<5000ms): Ethernet must win.
        insert_discovered_host_with_nics(&hosts, "192.168.10.50".to_owned(), wire(), &nics, 10_000);
        insert_discovered_host_with_nics(&hosts, "192.168.1.50".to_owned(), wire(), &nics, 12_500);
        {
            let guard = hosts.lock().unwrap();
            let h = guard.get("pc1-dual-nic").unwrap();
            assert_eq!(h.ip, "192.168.10.50");
            assert_eq!(h.last_seen_ms, 10_000);
        }

        // 2. If wired link goes silent for >= 5000ms, Wi-Fi takes over cleanly.
        insert_discovered_host_with_nics(&hosts, "192.168.1.50".to_owned(), wire(), &nics, 15_100);
        {
            let guard = hosts.lock().unwrap();
            assert_eq!(guard.get("pc1-dual-nic").unwrap().ip, "192.168.1.50");
        }

        // 3. DirectCable (169.254.x.x) upgrades Wi-Fi and stays protected against Wi-Fi within 5000ms.
        insert_discovered_host_with_nics(&hosts, "169.254.12.99".to_owned(), wire(), &nics, 16_000);
        insert_discovered_host_with_nics(&hosts, "192.168.1.50".to_owned(), wire(), &nics, 18_000);
        {
            let guard = hosts.lock().unwrap();
            assert_eq!(guard.get("pc1-dual-nic").unwrap().ip, "169.254.12.99");
        }
    }

    #[test]
    fn seed_ip_discovers_and_keeps_host_alive_without_udp_broadcast() {
        let dummy_udp = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let blocked_disc_port = dummy_udp.local_addr().unwrap().port();
        drop(dummy_udp);

        let meta = SenderMetadata {
            host_id: "seed-pc1-test".to_owned(),
            host_name: "SEED-PC1".to_owned(),
            gpu_name: "NVIDIA GeForce RTX 3070".to_owned(),
            refresh_hz: 330,
            stream_port: 47989,
            capture_method: "ddx".to_owned(),
            encoder_method: "nvenc".to_owned(),
            view_only: true,
        };

        let hub = SenderHub::start(
            meta,
            0,
            0,
            Arc::new(|_, _, _| Ok(())),
            Arc::new(|_| {}),
        )
        .expect("SenderHub should bind ephemeral ports");

        // Point ReceiverScanner at a non-matching UDP port so broadcast discovery never succeeds.
        let scanner = ReceiverScanner::start(blocked_disc_port, hub.pair_port)
            .expect("ReceiverScanner should start");
        scanner.add_seed_ip("127.0.0.1");

        let mut found = None;
        for _ in 0..25 {
            if let Some(h) = scanner.find_by_host_id("seed-pc1-test") {
                found = Some(h);
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }

        let host = found.expect("ReceiverScanner must discover host via TCP /info seed fallback");
        assert_eq!(host.ip, "127.0.0.1");
        assert_eq!(host.pair_port, hub.pair_port);

        scanner.stop();
        hub.stop();
    }
}
