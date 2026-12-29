// Measurements use only the selected LANStream peer. UDP loss here is probe
// loss, not a count of missing encoded video packets.
use crate::discovery::{DiscoveredHost, LAN_DISCOVERY_PORT};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const SIZE: usize = 512 * 1024;
pub static QHD: AtomicBool = AtomicBool::new(false);

// A separate probe keeps 16/24-byte ABR replies compatible with older receivers.
fn supports_qhd(socket: &UdpSocket) -> bool {
    let mut request = [0u8; 16];
    request[..8].copy_from_slice(b"LS6-PING");
    request[12..].copy_from_slice(b"QHD?");
    for _ in 0..2 {
        let mut response = [0u8; 32];
        if socket.send(&request).is_ok()
            && socket.recv(&mut response).ok() == Some(16)
            && response[..12] == request[..12]
            && &response[12..16] == b"QHD!"
        {
            return true;
        }
    }
    false
}

fn local(ip: IpAddr) -> bool {
    matches!(ip,IpAddr::V4(v) if v.is_private() || v.is_loopback() || v.is_link_local())
}
pub fn reply(stream: &mut TcpStream, peer: SocketAddr) {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    if !local(peer.ip()) {
        return;
    }
    {
        let Ok(mut last) = LAST.lock() else { return };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let _ = stream.set_write_timeout(Some(Duration::from_millis(350)));
    let _ = stream.set_nodelay(true);
    if write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        SIZE
    )
    .is_ok()
    {
        let _ = stream.write_all(&[0u8; SIZE]);
    }
}
// Reports are emitted by the local encoder after processing a frame.
// Only disclose a peer's own recent session, never a stale or ambiguous one.
type Rates = std::collections::HashMap<(IpAddr, u32), (Instant, u32, u32)>;
static RATES: std::sync::LazyLock<std::sync::Mutex<Rates>> =
    std::sync::LazyLock::new(Default::default);
pub fn encoder_report(line: &str) {
    let mut words = line.split_whitespace();
    let Some(ip) = words
        .next()
        .and_then(|v| v.parse::<IpAddr>().ok())
        .filter(|v| local(*v))
    else {
        return;
    };
    let mut numbers = words.map(|v| v.parse::<u32>().ok());
    let (Some(Some(total)), Some(Some(video)), Some(Some(id))) =
        (numbers.next(), numbers.next(), numbers.next())
    else {
        return;
    };
    if !(17990..=60010).contains(&total) || !(10000..=48000).contains(&video) {
        return;
    }
    if let Ok(mut map) = RATES.lock() {
        map.retain(|_, v| v.0.elapsed() < Duration::from_secs(4));
        map.insert((ip, id), (Instant::now(), total, video));
    }
}
pub(crate) fn current(ip: IpAddr) -> Option<(u32, u32)> {
    let map = RATES.lock().ok()?;
    let mut live = map
        .iter()
        .filter(|((peer, _), v)| *peer == ip && v.0.elapsed() < Duration::from_secs(4));
    let (_, (_, total, video)) = live.next()?;
    if live.next().is_some() {
        return None;
    }
    Some((*total, *video))
}
pub fn echo(udp: &UdpSocket, peer: SocketAddr, data: &[u8]) -> bool {
    if data.len() != 16 || !data.starts_with(b"LS6-PING") {
        return false;
    }
    if local(peer.ip()) {
        if data.ends_with(b"QHD?") && QHD.load(Ordering::Acquire) {
            let mut reply = [0u8; 16];
            reply[..12].copy_from_slice(&data[..12]);
            reply[12..].copy_from_slice(b"QHD!");
            let _ = udp.send_to(&reply, peer);
            return true;
        }
        if data.ends_with(b"ABR1") {
            if let Some((budget, video)) = current(peer.ip()) {
                let mut response = [0u8; 24];
                response[..16].copy_from_slice(data);
                response[16..20].copy_from_slice(&budget.to_le_bytes());
                response[20..].copy_from_slice(&video.to_le_bytes());
                let _ = udp.send_to(&response[..], peer);
                return true;
            }
        }
        let _ = udp.send_to(data, peer);
    }
    true
}
fn capacity(addr: SocketAddr) -> Option<f64> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(350)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(400))).ok()?;
    s.set_write_timeout(Some(Duration::from_millis(200))).ok()?;
    s.write_all(b"GET /link-sample HTTP/1.0\r\n\r\n").ok()?;
    let mut buf = [0u8; 16384];
    let n = s.read(&mut buf).ok()?;
    let start = Instant::now();
    if !buf[..n].starts_with(b"HTTP/1.1 200") {
        return None;
    }
    let mut total = n;
    while total < SIZE && start.elapsed() < Duration::from_millis(600) {
        let n = s.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total += n;
    }
    if total < SIZE {
        return None;
    }
    Some((SIZE as f64 * 8.0 / start.elapsed().as_secs_f64().max(0.001) / 1e6).min(2500.0))
}
fn sample(sock: &UdpSocket, id: u64) -> Option<f64> {
    probe(sock, id).map(|v| v.0)
}
fn probe(sock: &UdpSocket, id: u64) -> Option<(f64, Option<(u32, u32)>)> {
    let mut data = [0u8; 16];
    data[..8].copy_from_slice(b"LS6-PING");
    data[8..].copy_from_slice(&id.to_le_bytes());
    data[12..].copy_from_slice(b"ABR1");
    let now = Instant::now();
    sock.send(&data).ok()?;
    let mut reply = [0u8; 32];
    while now.elapsed() < Duration::from_millis(80) {
        let n = sock.recv(&mut reply).ok()?;
        if matches!(n, 16 | 24) && reply[..16] == data {
            let rates = if n == 24 {
                let total = u32::from_le_bytes(reply[16..20].try_into().ok()?);
                let video = u32::from_le_bytes(reply[20..24].try_into().ok()?);
                ((17990..=60010).contains(&total) && (10000..=48000).contains(&video))
                    .then_some((total, video))
            } else {
                None
            };
            return Some((now.elapsed().as_secs_f64() * 1000.0, rates));
        }
    }
    None
}
fn stats(samples: &VecDeque<Option<f64>>) -> (Option<f64>, Option<f64>, Option<f64>) {
    let a: Vec<f64> = samples.iter().flatten().copied().collect();
    if a.is_empty() {
        return (None, None, None);
    }
    let avg = a.iter().sum::<f64>() / a.len() as f64;
    let jitter = a.windows(2).map(|w| (w[0] - w[1]).abs()).sum::<f64>()
        / a.len().saturating_sub(1).max(1) as f64;
    (
        Some(avg),
        Some(jitter),
        Some(100.0 * (samples.len() - a.len()) as f64 / samples.len() as f64),
    )
}
fn choose(base: u32, cap: Option<f64>, s: (Option<f64>, Option<f64>, Option<f64>)) -> u32 {
    let (ping, jitter, loss) = (
        s.0.unwrap_or_default(),
        s.1.unwrap_or_default(),
        s.2.unwrap_or_default(),
    );
    let budget = cap.map_or(base, |v| (v * 0.65) as u32).min(base);
    let ceiling = if loss >= 10. || jitter > 20. || ping > 75. {
        24
    } else if loss >= 3. || jitter > 8. || ping > 35. {
        36
    } else {
        60
    };
    budget.min(ceiling).clamp(18, 60)
}
pub fn publish(name: &str, value: serde_json::Value) {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(base).join("TPHealth");
    let _ = std::fs::create_dir_all(&dir);
    let dest = dir.join(format!(
        "{name}{}.json",
        crate::profile::active_slot().max(1)
    ));
    let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, value.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, dest);
    }
}
fn eligible(
    cap: Option<f64>,
    stats: (Option<f64>, Option<f64>, Option<f64>),
    samples: usize,
) -> bool {
    samples >= 12
        && cap.is_some_and(|c| c >= 95.)
        && stats.0.is_some_and(|v| v < 32.)
        && stats.1.is_some_and(|v| v <= 6.)
        && stats.2 == Some(0.)
}
#[test]
fn qhd_requires_stable_measured_link() {
    let ok = (Some(4.), Some(2.), Some(0.));
    assert!(eligible(Some(180.), ok, 12));
    assert!(!eligible(Some(180.), ok, 2));
    assert!(!eligible(None, ok, 12));
    assert!(!eligible(Some(40.), ok, 12));
    assert!(!eligible(Some(180.), (Some(4.), Some(8.), Some(0.)), 12));
    assert!(!eligible(Some(180.), (Some(4.), Some(2.), Some(2.)), 12));
}
#[test]
fn qhd_handshake_with_old_and_new_sender() {
    for enabled in [false, true] {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        a.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        b.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        QHD.store(enabled, Ordering::Release);
        let thread = thread::spawn(move || {
            for _ in 0..if enabled { 1 } else { 2 } {
                let mut data = [0; 16];
                let (n, peer) = b.recv_from(&mut data).unwrap();
                assert!(echo(&b, peer, &data[..n]));
            }
        });
        assert_eq!(supports_qhd(&a), enabled);
        thread.join().unwrap();
    }
    QHD.store(false, Ordering::Release);
}
pub fn headroom() -> bool {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return true;
    };
    let dir = std::path::PathBuf::from(base).join("TPHealth");
    for i in 1..=3 {
        let p = dir.join(format!("tp{i}.json"));
        if !p
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok()?.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(5))
        {
            continue;
        }
        if let Some(t) = std::fs::read(p)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        {
            if t["live"] == true && t["hot"] == true {
                return false;
            }
        }
    }
    true
}
pub struct Monitor {
    stop: Arc<AtomicBool>,
    pub kbps: u32,
    pub qhd: bool,
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
impl Monitor {
    pub fn start(host: &DiscoveredHost, base: u32) -> Self {
        let mut monitor = Self {
            stop: Arc::new(AtomicBool::new(false)),
            kbps: base,
            qhd: false,
        };
        let Ok(ip) = host.ip.parse::<IpAddr>() else {
            return monitor;
        };
        if !local(ip) {
            return monitor;
        }
        let Ok(socket) = UdpSocket::bind(("0.0.0.0", 0)) else {
            return monitor;
        };
        if socket.connect((ip, LAN_DISCOVERY_PORT)).is_err()
            || socket
                .set_read_timeout(Some(Duration::from_millis(80)))
                .is_err()
        {
            return monitor;
        }
        let cap = capacity(SocketAddr::new(ip, host.pair_port));
        let mut samples = VecDeque::new();
        for i in 0..12 {
            samples.push_back(sample(&socket, i));
            if i == 2 && samples.iter().all(Option::is_none) {
                samples.clear();
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }
        let link_stats = stats(&samples);
        let capable =
            eligible(cap, link_stats, samples.len()) && headroom() && supports_qhd(&socket);
        let mbps = choose(if capable { 60 } else { base / 1000 }, cap, link_stats);
        monitor.kbps = mbps * 1000;
        monitor.qhd = capable && mbps >= 45;
        let stop = monitor.stop.clone();
        thread::spawn(move || {
            let mut i = 12;
            let mut last = None;
            let mut seen = !samples.is_empty();
            while !stop.load(Ordering::Acquire) {
                let measured = probe(&socket, i);
                if let Some((_, Some(rates))) = measured {
                    last = Some((Instant::now(), rates));
                }
                let result = measured.map(|v| v.0);
                seen |= result.is_some();
                samples.push_back(result);
                if samples.len() > 40 {
                    samples.pop_front();
                }
                if i % 4 == 0 && !stop.load(Ordering::Acquire) {
                    let mut s = stats(&samples);
                    if seen && s.0.is_none() {
                        s.2 = Some(100.0);
                    }
                    let active = last
                        .filter(|v| v.0.elapsed() < Duration::from_secs(3))
                        .map(|v| v.1);
                    publish(
                        "net",
                        serde_json::json!({"ping":s.0,"jitter":s.1,"loss":s.2,
                    "capacity":cap,"mbps":active.map(|v|v.0 as f64/1000.).unwrap_or(mbps as f64),
                    "videoKbps":active.map(|v|v.1),"startMbps":mbps,"suggested":choose(base/1000,cap,s)}),
                    );
                }
                i += 1;
                thread::sleep(Duration::from_millis(230));
            }
        });
        monitor
    }
}
#[test]
fn rate_tracks_capacity_and_probe_loss() {
    assert_eq!(choose(60, Some(170.), (Some(3.), Some(1.), Some(0.))), 60);
    assert_eq!(choose(60, Some(50.), (None, None, None)), 32);
    assert_eq!(choose(60, None, (None, None, None)), 60);
    let measured = stats(&VecDeque::from([Some(4.), None, Some(6.), Some(8.)]));
    assert_eq!(measured, (Some(6.), Some(2.), Some(25.)));
    assert_eq!(choose(60, Some(150.), measured), 24);
    assert_eq!(choose(60, Some(2.), measured), 18);
}
#[test]
fn application_link_sample_transfers_over_loopback() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let t = thread::spawn(move || {
        let (mut s, peer) = l.accept().unwrap();
        let mut b = [0; 64];
        s.read(&mut b).unwrap();
        reply(&mut s, peer);
    });
    assert!(capacity(addr).unwrap() > 0.0);
    t.join().unwrap();
}

#[test]
fn probe_echo_detects_round_trip_and_expired_packets() {
    let a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").unwrap();
    a.connect(b.local_addr().unwrap()).unwrap();
    a.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
    b.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let server = thread::spawn(move || {
        let mut buf = [0; 32];
        let (n, peer) = b.recv_from(&mut buf).unwrap();
        assert!(echo(&b, peer, &buf[..n]));
        let _ = b.recv_from(&mut buf);
    });
    assert!(sample(&a, 11).is_some());
    assert!(sample(&a, 12).is_none());
    server.join().unwrap();
}

#[test]
fn live_report_is_scoped_to_its_stream() {
    let ip = "127.0.0.42".parse().unwrap();
    encoder_report("127.0.0.42 60000 47308 11");
    assert_eq!(current(ip), Some((60000, 47308)));
    encoder_report("127.0.0.42 36000 28108 11");
    assert_eq!(current(ip), Some((36000, 28108)));
    encoder_report("127.0.0.42 70000 27240 11");
    assert_eq!(current(ip), Some((36000, 28108)));
    encoder_report("127.0.0.42 24000 18508 22");
    assert!(current(ip).is_none());
}
