use crate::discovery::DiscoveredHost;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};

/// TCP port of the LANStream certificate-free direct video channel (sender server, receiver client).
pub const DIRECT_STREAM_PORT: u16 = 48300;

/// Flow-control windows (frames) for the LANStream direct stream channel.
#[allow(dead_code)]
pub const DIRECT_STREAM_WINDOW: u32 = 16;
/// Default connection-id used by the direct stream handshake.
#[allow(dead_code)]
pub const DIRECT_DEFAULT_CONN_ID: u16 = 0x4C53;

/// Application-level framed message kinds carried over TCP for the receiver -> sender
/// screen/audio link.  The receiver never authenticates certificates: the sender simply
/// streams to whoever completes the plain handshake on the LAN (LAN-only, opt-in by design).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DirectMsg {
    Hello = 1,
    HelloAck = 2,
    RequestKeyframe = 3,
    VideoFrame = 4,
    AudioPcm = 5,
    Ping = 6,
    Pong = 7,
    Quit = 8,
    Nack = 9,
    TransportSwitch = 10,
    RemoteConfig = 11,
    SenderState = 12,
    RemoteInput = 13,
}

impl DirectMsg {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::RequestKeyframe,
            4 => Self::VideoFrame,
            5 => Self::AudioPcm,
            6 => Self::Ping,
            7 => Self::Pong,
            8 => Self::Quit,
            9 => Self::Nack,
            10 => Self::TransportSwitch,
            11 => Self::RemoteConfig,
            12 => Self::SenderState,
            13 => Self::RemoteInput,
            _ => return None,
        })
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectFrame {
    pub kind: DirectMsg,
    pub payload: Vec<u8>,
}

/// Encodes a direct-stream frame: `[u32 len_be][kind][payload]`.
pub fn encode_direct_frame(kind: DirectMsg, payload: &[u8]) -> Vec<u8> {
    let total = (4usize + 1 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.push(kind.to_u8());
    out.extend_from_slice(payload);
    out
}

/// Reads a single direct-stream frame from a byte slice.  Returns `(frame, consumed)` on
/// success or `Ok(None)` when more bytes are needed.
pub fn decode_direct_frame(buf: &[u8]) -> Result<Option<(DirectFrame, usize)>, String> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let total = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if !(5..=64 * 1024 * 1024).contains(&total) {
        return Err(format!("direct frame size không hợp lệ: {total}"));
    }
    if buf.len() < total {
        return Ok(None);
    }
    let kind = DirectMsg::from_u8(buf[4]).ok_or_else(|| format!("direct frame kind lạ: {}", buf[4]))?;
    Ok(Some((
        DirectFrame {
            kind,
            payload: buf[5..total].to_vec(),
        },
        total,
    )))
}

/// Sender-side acceptance policy for the direct channel.  Security is deliberately
/// certificate-free (trusting the local LAN): any client on the LAN may connect and
/// request video/audio, because this is a closed LAN bridge between Máy 1 and Máy 2.
/// `controls_input` stays false: the link is view-only.
pub struct DirectSessionPolicy {
    pub accept_anyone: bool,
    pub controls_input: bool,
}

impl Default for DirectSessionPolicy {
    fn default() -> Self {
        Self {
            accept_anyone: true,
            controls_input: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportMode {
    LocalLan,
    OnlineDirect { endpoint: String },
}

impl Default for TransportMode {
    fn default() -> Self {
        Self::LocalLan
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTarget {
    pub host_id: String,
    pub host_name: String,
    pub ip: String,
    pub stream_port: u16,
    pub pair_port: u16,
    pub mode: TransportMode,
}

impl From<&DiscoveredHost> for StreamTarget {
    fn from(host: &DiscoveredHost) -> Self {
        Self {
            host_id: host.host_id.clone(),
            host_name: host.host_name.clone(),
            ip: host.ip.clone(),
            stream_port: host.stream_port,
            pair_port: host.pair_port,
            mode: TransportMode::LocalLan,
        }
    }
}

impl From<DiscoveredHost> for StreamTarget {
    fn from(host: DiscoveredHost) -> Self {
        Self::from(&host)
    }
}

pub fn resolve_host_and_port(input: &str, default_port: u16) -> Result<(Ipv4Addr, u16), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Chưa nhập địa chỉ IP hoặc tên máy Máy 1.".to_owned());
    }
    if trimmed.starts_with('[') {
        return Err("Chỉ hỗ trợ địa chỉ IPv4 hoặc tên miền phân giải ra IPv4.".to_owned());
    }

    let (host, port) = if let Some((h, p_str)) = trimmed.rsplit_once(':') {
        if h.contains(':') {
            return Err("Địa chỉ không hợp lệ (chứa nhiều dấu ':').".to_owned());
        }
        let h_clean = h.trim();
        let p_clean = p_str.trim();
        let parsed_port: u16 = p_clean
            .parse()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("Cổng không hợp lệ trong '{trimmed}'."))?;
        (h_clean, parsed_port)
    } else {
        (trimmed, default_port)
    };

    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Địa chỉ Máy 1 không hợp lệ.".to_owned());
    }
    if port == 0 {
        return Err("Cổng kết nối phải lớn hơn 0.".to_owned());
    }

    if let Ok(ipv4) = host.parse::<Ipv4Addr>() {
        return Ok((ipv4, port));
    }

    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("Không phân giải được địa chỉ '{host}': {e}"))?;

    for addr in addrs {
        if let SocketAddr::V4(v4) = addr {
            return Ok((*v4.ip(), port));
        }
    }

    Err(format!("Không tìm thấy địa chỉ IPv4 cho '{host}'."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_mode_serde_roundtrip_and_stream_target_conversion() {
        let local_json = serde_json::to_string(&TransportMode::default()).unwrap();
        assert_eq!(local_json, r#"{"kind":"local_lan"}"#);

        let direct = TransportMode::OnlineDirect {
            endpoint: "play.example.com:48196".to_owned(),
        };
        let direct_json = serde_json::to_string(&direct).unwrap();
        let parsed: TransportMode = serde_json::from_str(&direct_json).unwrap();
        assert_eq!(parsed, direct);

        let host = DiscoveredHost {
            wifi: None,
            host_id: "pc1-id".to_owned(),
            host_name: "PC1".to_owned(),
            ip: "192.168.1.50".to_owned(),
            gpu_name: "RTX 4070".to_owned(),
            refresh_hz: 240,
            stream_port: 47989,
            pair_port: 48196,
            capture_method: "ddx".to_owned(),
            encoder_method: "nvenc".to_owned(),
            view_only: true,
            last_seen_ms: 1000,
            direct_port: 48300,
        };
        let target = StreamTarget::from(&host);
        assert_eq!(target.host_id, "pc1-id");
        assert_eq!(target.ip, "192.168.1.50");
        assert_eq!(target.stream_port, 47989);
        assert_eq!(target.pair_port, 48196);
        assert_eq!(target.mode, TransportMode::LocalLan);
    }

    #[test]
    fn resolve_host_and_port_supports_ip_port_and_hostname_without_ip_gates() {
        assert_eq!(
            resolve_host_and_port("192.168.1.50", 48196).unwrap(),
            (Ipv4Addr::new(192, 168, 1, 50), 48196)
        );
        assert_eq!(
            resolve_host_and_port("  203.0.113.42:49100 ", 48196).unwrap(),
            (Ipv4Addr::new(203, 0, 113, 42), 49100)
        );
        assert_eq!(
            resolve_host_and_port("localhost", 48196).unwrap(),
            (Ipv4Addr::new(127, 0, 0, 1), 48196)
        );
        assert_eq!(
            resolve_host_and_port("localhost:49222", 48196).unwrap(),
            (Ipv4Addr::new(127, 0, 0, 1), 49222)
        );

        assert!(resolve_host_and_port("", 48196).is_err());
        assert!(resolve_host_and_port("192.168.1.50:0", 48196).is_err());
        assert!(resolve_host_and_port("192.168.1.50:99999", 48196).is_err());
        assert!(resolve_host_and_port("192.168.1.50:abc", 48196).is_err());
    }

    #[test]
    fn direct_frame_roundtrip_and_length_prefix() {
        let frame = encode_direct_frame(DirectMsg::Hello, b"m2-live-pc-01");
        assert_eq!(u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize, frame.len());
        assert_eq!(frame[4], DirectMsg::Hello.to_u8());
        let (decoded, used) = decode_direct_frame(&frame).unwrap().unwrap();
        assert_eq!(used, frame.len());
        assert_eq!(decoded.kind, DirectMsg::Hello);
        assert_eq!(decoded.payload, b"m2-live-pc-01");
        assert!(decode_direct_frame(&frame[..2]).unwrap().is_none());
        assert!(decode_direct_frame(&[0, 0, 0, 1, 9]).is_err());
    }

    #[test]
    fn direct_policy_is_certificate_free_and_view_only() {
        let policy = DirectSessionPolicy::default();
        assert!(policy.accept_anyone);
        assert!(!policy.controls_input);
    }
}
