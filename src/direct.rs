//! LANStream direct stream (certificate-free LAN bridge).
//!
//! Supports two coordinated transports on port 48300 (TCP + UDP):
//!   - **Primary (low-latency UDP + XOR FEC + NACK)**: eliminates TCP head-of-line blocking
//!     on Wi-Fi/congested LAN. Single lost shards inside a group recover in 0 RTT via XOR
//!     parity; multi-shard loss triggers selective NACK retransmission from a 32-AU server
//!     shard cache.
//!   - **Automatic TCP fallback**: always active as the control channel (`Hello`,
//!     `RequestKeyframe`, `Nack`, `Ping`, `TransportSwitch`, `Quit`) and carries video
//!     seamlessly whenever UDP is blocked or silent >900 ms.
//!
//! TCP video frame layout (big-endian, 23-byte header):
//!   conn_id u16 | seq u32 | flags u8 | pts_ms u64 | w u16 | h u16 | au_len u32 | au bytes
//!   flags bit 0      = keyframe (1 = IDR, 0 = delta)
//!   flags bits 1..=2 = codec (1 = H.264, 2 = HEVC; 0 treated as H.264 for legacy compat)
//!   flags bit 7      = TCP Pong (`au_len == 0`, `pts_ms == echoed client timestamp`)
//!
//! UDP datagram layouts (big-endian):
//!   Data/FEC (`LSDT`, 26-byte header):
//!     magic[4] | seq u32 | flags u8 | shard_idx u16 | data_shards u16 | fec_group u8
//!     | pts_ms u64 | w u16 | h u16 | payload bytes
//!     flags bit 3 (`0x08`) = FEC parity shard (payload = `[xor_len u16 BE][xor_bytes...]`)
//!   Punch (`LSUP`, 8 bytes):  magic[4] | token u32
//!   Pong  (`LSPG`, 12 bytes): magic[4] | ts_ms u64

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::transport::{decode_direct_frame, encode_direct_frame, DirectMsg, DIRECT_STREAM_PORT};

const MAX_AU_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIENT_QUEUE: usize = 8;
const MAX_CTRL_BUF_BYTES: usize = 64 * 1024;
const HEADER_LEN: usize = 2 + 4 + 1 + 8 + 2 + 2 + 4;

pub const CODEC_H264: u8 = 1;
pub const CODEC_HEVC: u8 = 2;

pub const UDP_DATA_MAGIC: [u8; 4] = *b"LSDT";
pub const UDP_PUNCH_MAGIC: [u8; 4] = *b"LSUP";
pub const UDP_PONG_MAGIC: [u8; 4] = *b"LSPG";
pub const UDP_DATA_HEADER_LEN: usize = 26;
pub const UDP_SHARD_PAYLOAD_MAX: usize = 1356;
pub const UDP_FLAG_FEC: u8 = 0x08;
pub const TCP_FLAG_SENDER_STATE: u8 = 0x40;
pub const TCP_FLAG_PONG: u8 = 0x80;
const MAX_SENDER_STATE_BYTES: usize = 256 * 1024;

const FEC_GROUP_KEYFRAME: u8 = 4;
const FEC_GROUP_DELTA: u8 = 8;
const SHARD_CACHE_MAX_AUS: usize = 32;
const NACK_DELAY_MS: u64 = 8;
const REASSEMBLE_EXPIRE_MS: u64 = 35;
const UDP_FALLBACK_TIMEOUT_MS: u64 = 900;
const MAX_INFLIGHT_AUS: usize = 16;

static NEXT_TOKEN: AtomicU32 = AtomicU32::new(0x1357_2468);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn next_udp_token() -> u32 {
    let t = NEXT_TOKEN.fetch_add(0x9E37_79B9, Ordering::Relaxed);
    let mix = t ^ (std::process::id().wrapping_mul(2654435761)) ^ (now_unix_ms() as u32);
    if mix == 0 {
        1
    } else {
        mix
    }
}

/// An encoded video access unit ready for the wire (Annex-B).
#[derive(Clone, Debug)]
pub struct VideoAu {
    pub seq: u32,
    pub keyframe: bool,
    pub pts_ms: u64,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
    /// `1` = H.264, `2` = HEVC (`0` treated as H.264).
    pub codec: u8,
}

impl VideoAu {
    pub fn normalized_codec(&self) -> u8 {
        match self.codec {
            CODEC_HEVC => CODEC_HEVC,
            _ => CODEC_H264,
        }
    }

    pub fn codec_str(&self) -> &'static str {
        match self.codec {
            CODEC_HEVC => "hevc",
            _ => "h264",
        }
    }
}

/// Compact remote mouse & keyboard input event sent from Máy 2 / TP Controller -> Máy 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteInputEvent {
    MouseMoveAbs { x_norm: u16, y_norm: u16 },
    MouseMoveRel { dx: i16, dy: i16 },
    /// `button`: 0=Left, 1=Right, 2=Middle, 3=X1, 4=X2.
    MouseButton { button: u8, down: bool },
    MouseWheel { delta_y: i16, delta_x: i16 },
    Key { vk: u16, scan: u16, down: bool, extended: bool },
    UnicodeChar { ch: u16, down: bool },
    KeyCombo { vks: Vec<u16> },
}

pub fn key_name_to_vk(name: &str) -> Option<u16> {
    let lower = name.trim().to_ascii_lowercase();
    let vk = match lower.as_str() {
        "ctrl" | "control" => 0x11,
        "alt" | "menu" => 0x12,
        "shift" => 0x10,
        "win" | "meta" | "super" => 0x5B,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_lowercase() {
                (b - b'a' + b'A') as u16
            } else if b.is_ascii_digit() {
                b as u16
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(vk)
}

impl RemoteInputEvent {
    /// Parses a JSON command object (from TP Controller / mailbox) into one or more events.
    pub fn from_json(val: &serde_json::Value) -> Vec<Self> {
        let mut out = Vec::new();
        let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "move_abs" => {
                if let (Some(x), Some(y)) = (
                    val.get("x").and_then(|v| v.as_f64()),
                    val.get("y").and_then(|v| v.as_f64()),
                ) {
                    out.push(Self::MouseMoveAbs {
                        x_norm: (x.clamp(0.0, 1.0) * 65535.0).round() as u16,
                        y_norm: (y.clamp(0.0, 1.0) * 65535.0).round() as u16,
                    });
                }
            }
            "move_rel" => {
                let dx = val.get("dx").and_then(|v| v.as_i64()).unwrap_or(0).clamp(-32768, 32767) as i16;
                let dy = val.get("dy").and_then(|v| v.as_i64()).unwrap_or(0).clamp(-32768, 32767) as i16;
                if dx != 0 || dy != 0 {
                    out.push(Self::MouseMoveRel { dx, dy });
                }
            }
            "click" => {
                if let (Some(x), Some(y)) = (
                    val.get("x").and_then(|v| v.as_f64()),
                    val.get("y").and_then(|v| v.as_f64()),
                ) {
                    out.push(Self::MouseMoveAbs {
                        x_norm: (x.clamp(0.0, 1.0) * 65535.0).round() as u16,
                        y_norm: (y.clamp(0.0, 1.0) * 65535.0).round() as u16,
                    });
                }
                let button = match val.get("button").and_then(|v| v.as_str()).unwrap_or("left") {
                    "right" => 1,
                    "middle" => 2,
                    "x1" => 3,
                    "x2" => 4,
                    _ => 0,
                };
                out.push(Self::MouseButton { button, down: true });
                out.push(Self::MouseButton { button, down: false });
            }
            "mouse_btn" => {
                let button = val.get("button").and_then(|v| v.as_u64()).unwrap_or(0).min(4) as u8;
                let down = val.get("down").and_then(|v| v.as_bool()).unwrap_or(false);
                out.push(Self::MouseButton { button, down });
            }
            "wheel" => {
                let delta_y = val.get("dy").and_then(|v| v.as_i64()).unwrap_or(0).clamp(-32768, 32767) as i16;
                let delta_x = val.get("dx").and_then(|v| v.as_i64()).unwrap_or(0).clamp(-32768, 32767) as i16;
                if delta_y != 0 || delta_x != 0 {
                    out.push(Self::MouseWheel { delta_y, delta_x });
                }
            }
            "key" => {
                let vk = val
                    .get("vk")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.min(0xFF) as u16)
                    .or_else(|| val.get("key").and_then(|v| v.as_str()).and_then(key_name_to_vk));
                if let Some(vk) = vk {
                    let scan = val.get("scan").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                    let extended = val.get("extended").and_then(|v| v.as_bool()).unwrap_or(false);
                    match val.get("down").and_then(|v| v.as_bool()) {
                        Some(down) => out.push(Self::Key { vk, scan, down, extended }),
                        None => {
                            out.push(Self::Key { vk, scan, down: true, extended });
                            out.push(Self::Key { vk, scan, down: false, extended });
                        }
                    }
                }
            }
            "combo" => {
                let mut vks: Vec<u16> = Vec::new();
                if let Some(arr) = val.get("vks").and_then(|v| v.as_array()) {
                    for v in arr.iter().take(6) {
                        if let Some(n) = v.as_u64() {
                            vks.push(n.min(0xFF) as u16);
                        }
                    }
                } else if let Some(arr) = val.get("keys").and_then(|v| v.as_array()) {
                    for v in arr.iter().take(6) {
                        if let Some(name) = v.as_str() {
                            if let Some(vk) = key_name_to_vk(name) {
                                vks.push(vk);
                            }
                        }
                    }
                }
                if !vks.is_empty() {
                    out.push(Self::KeyCombo { vks });
                }
            }
            "text" => {
                if let Some(text) = val.get("text").and_then(|v| v.as_str()) {
                    for ch in text.encode_utf16().take(128) {
                        out.push(Self::UnicodeChar { ch, down: true });
                        out.push(Self::UnicodeChar { ch, down: false });
                    }
                }
            }
            _ => {}
        }
        out
    }
}

pub fn encode_remote_input(ev: &RemoteInputEvent) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    match ev {
        RemoteInputEvent::MouseMoveAbs { x_norm, y_norm } => {
            out.push(1);
            out.extend_from_slice(&x_norm.to_be_bytes());
            out.extend_from_slice(&y_norm.to_be_bytes());
        }
        RemoteInputEvent::MouseMoveRel { dx, dy } => {
            out.push(2);
            out.extend_from_slice(&dx.to_be_bytes());
            out.extend_from_slice(&dy.to_be_bytes());
        }
        RemoteInputEvent::MouseButton { button, down } => {
            out.push(3);
            out.push(*button);
            out.push(u8::from(*down));
        }
        RemoteInputEvent::MouseWheel { delta_y, delta_x } => {
            out.push(4);
            out.extend_from_slice(&delta_y.to_be_bytes());
            out.extend_from_slice(&delta_x.to_be_bytes());
        }
        RemoteInputEvent::Key {
            vk,
            scan,
            down,
            extended,
        } => {
            out.push(5);
            out.extend_from_slice(&vk.to_be_bytes());
            out.extend_from_slice(&scan.to_be_bytes());
            out.push((u8::from(*down)) | (u8::from(*extended) << 1));
        }
        RemoteInputEvent::UnicodeChar { ch, down } => {
            out.push(6);
            out.extend_from_slice(&ch.to_be_bytes());
            out.push(u8::from(*down));
        }
        RemoteInputEvent::KeyCombo { vks } => {
            out.push(7);
            let n = vks.len().min(6);
            out.push(n as u8);
            for &vk in &vks[..n] {
                out.extend_from_slice(&vk.to_be_bytes());
            }
        }
    }
    out
}

pub fn decode_remote_input(buf: &[u8]) -> Option<RemoteInputEvent> {
    let tag = *buf.first()?;
    match tag {
        1 if buf.len() >= 5 => Some(RemoteInputEvent::MouseMoveAbs {
            x_norm: u16::from_be_bytes([buf[1], buf[2]]),
            y_norm: u16::from_be_bytes([buf[3], buf[4]]),
        }),
        2 if buf.len() >= 5 => Some(RemoteInputEvent::MouseMoveRel {
            dx: i16::from_be_bytes([buf[1], buf[2]]),
            dy: i16::from_be_bytes([buf[3], buf[4]]),
        }),
        3 if buf.len() >= 3 => Some(RemoteInputEvent::MouseButton {
            button: buf[1],
            down: buf[2] != 0,
        }),
        4 if buf.len() >= 5 => Some(RemoteInputEvent::MouseWheel {
            delta_y: i16::from_be_bytes([buf[1], buf[2]]),
            delta_x: i16::from_be_bytes([buf[3], buf[4]]),
        }),
        5 if buf.len() >= 6 => Some(RemoteInputEvent::Key {
            vk: u16::from_be_bytes([buf[1], buf[2]]),
            scan: u16::from_be_bytes([buf[3], buf[4]]),
            down: (buf[5] & 1) != 0,
            extended: (buf[5] & 2) != 0,
        }),
        6 if buf.len() >= 4 => Some(RemoteInputEvent::UnicodeChar {
            ch: u16::from_be_bytes([buf[1], buf[2]]),
            down: buf[3] != 0,
        }),
        7 if buf.len() >= 2 => {
            let n = (buf[1] as usize).min(6);
            if buf.len() < 2 + n * 2 {
                return None;
            }
            let mut vks = Vec::with_capacity(n);
            for i in 0..n {
                vks.push(u16::from_be_bytes([buf[2 + i * 2], buf[3 + i * 2]]));
            }
            Some(RemoteInputEvent::KeyCombo { vks })
        }
        _ => None,
    }
}

pub fn encode_flags(keyframe: bool, codec: u8) -> u8 {
    let c = match codec {
        CODEC_HEVC => CODEC_HEVC,
        _ => CODEC_H264,
    };
    (if keyframe { 0x01 } else { 0x00 }) | ((c & 0x03) << 1)
}

pub fn decode_flags(flags: u8) -> (bool, u8) {
    let keyframe = (flags & 0x01) != 0;
    let codec = match (flags >> 1) & 0x03 {
        CODEC_HEVC => CODEC_HEVC,
        _ => CODEC_H264,
    };
    (keyframe, codec)
}

pub fn encode_video_frame(au: &VideoAu) -> Vec<u8> {
    let total = HEADER_LEN + au.data.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&DIRECT_STREAM_PORT.to_be_bytes());
    out.extend_from_slice(&au.seq.to_be_bytes());
    out.push(encode_flags(au.keyframe, au.normalized_codec()));
    out.extend_from_slice(&au.pts_ms.to_be_bytes());
    out.extend_from_slice(&au.width.to_be_bytes());
    out.extend_from_slice(&au.height.to_be_bytes());
    out.extend_from_slice(&(au.data.len() as u32).to_be_bytes());
    out.extend_from_slice(&au.data);
    out
}

fn encode_tcp_pong(ts_ms: u64) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    out[0..2].copy_from_slice(&DIRECT_STREAM_PORT.to_be_bytes());
    out[6] = TCP_FLAG_PONG;
    out[7..15].copy_from_slice(&ts_ms.to_be_bytes());
    out
}

fn encode_udp_pong(ts_ms: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0..4].copy_from_slice(&UDP_PONG_MAGIC);
    out[4..12].copy_from_slice(&ts_ms.to_be_bytes());
    out
}

fn encode_udp_punch(token: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&UDP_PUNCH_MAGIC);
    out[4..8].copy_from_slice(&token.to_be_bytes());
    out
}

#[allow(clippy::too_many_arguments)]
fn write_udp_header(
    out: &mut Vec<u8>,
    seq: u32,
    flags: u8,
    shard_idx: u16,
    data_shards: u16,
    fec_group: u8,
    pts_ms: u64,
    width: u16,
    height: u16,
) {
    out.extend_from_slice(&UDP_DATA_MAGIC);
    out.extend_from_slice(&seq.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(&shard_idx.to_be_bytes());
    out.extend_from_slice(&data_shards.to_be_bytes());
    out.push(fec_group);
    out.extend_from_slice(&pts_ms.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
}

/// Splits an AU into MTU-safe UDP datagrams plus XOR parity shards per group.
/// Each group of `fec_group_size` data shards (minimum 2 shards in a group) produces
/// 1 parity shard enabling 0-RTT recovery of any single lost shard in that group.
pub fn fragment_and_fec(au: &VideoAu, fec_group_size: u8) -> Vec<Vec<u8>> {
    let total_len = au.data.len();
    let num_data = if total_len == 0 {
        1
    } else {
        (total_len + UDP_SHARD_PAYLOAD_MAX - 1) / UDP_SHARD_PAYLOAD_MAX
    };
    if num_data > u16::MAX as usize {
        return Vec::new();
    }
    let data_shards = num_data as u16;
    let base_flags = encode_flags(au.keyframe, au.normalized_codec());
    let group_sz = if fec_group_size >= 2 {
        fec_group_size
    } else {
        0
    };
    let fec_count = if group_sz >= 2 {
        (num_data + group_sz as usize - 1) / group_sz as usize
    } else {
        0
    };
    let mut out = Vec::with_capacity(num_data + fec_count);

    for i in 0..num_data {
        let start = i * UDP_SHARD_PAYLOAD_MAX;
        let end = (start + UDP_SHARD_PAYLOAD_MAX).min(total_len);
        let chunk = if total_len == 0 {
            &[][..]
        } else {
            &au.data[start..end]
        };
        let mut pkt = Vec::with_capacity(UDP_DATA_HEADER_LEN + chunk.len());
        write_udp_header(
            &mut pkt,
            au.seq,
            base_flags,
            i as u16,
            data_shards,
            group_sz,
            au.pts_ms,
            au.width,
            au.height,
        );
        pkt.extend_from_slice(chunk);
        out.push(pkt);
    }

    if group_sz >= 2 {
        let gsz = group_sz as usize;
        for g in 0..fec_count {
            let start = g * gsz;
            let end = (start + gsz).min(num_data);
            if end - start < 2 {
                continue;
            }
            let mut xor_len = 0u16;
            let mut max_len = 0usize;
            for idx in start..end {
                let s = idx * UDP_SHARD_PAYLOAD_MAX;
                let e = (s + UDP_SHARD_PAYLOAD_MAX).min(total_len);
                let l = e - s;
                xor_len ^= l as u16;
                if l > max_len {
                    max_len = l;
                }
            }
            let mut xor_data = vec![0u8; max_len];
            for idx in start..end {
                let s = idx * UDP_SHARD_PAYLOAD_MAX;
                let e = (s + UDP_SHARD_PAYLOAD_MAX).min(total_len);
                let chunk = &au.data[s..e];
                for (b, &v) in xor_data.iter_mut().zip(chunk.iter()) {
                    *b ^= v;
                }
            }
            let mut pkt = Vec::with_capacity(UDP_DATA_HEADER_LEN + 2 + max_len);
            write_udp_header(
                &mut pkt,
                au.seq,
                base_flags | UDP_FLAG_FEC,
                g as u16,
                data_shards,
                group_sz,
                au.pts_ms,
                au.width,
                au.height,
            );
            pkt.extend_from_slice(&xor_len.to_be_bytes());
            pkt.extend_from_slice(&xor_data);
            out.push(pkt);
        }
    }

    out
}

fn encode_nack_payload(seq: u32, missing: &[u16]) -> Vec<u8> {
    let count = missing.len().min(u16::MAX as usize) as u16;
    let mut out = Vec::with_capacity(6 + (count as usize) * 2);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    for &idx in &missing[..count as usize] {
        out.extend_from_slice(&idx.to_be_bytes());
    }
    out
}

#[cfg(any(feature = "sender", test))]
fn decode_nack_payload(payload: &[u8]) -> Option<(u32, Vec<u16>)> {
    if payload.len() < 6 {
        return None;
    }
    let seq = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let count = u16::from_be_bytes([payload[4], payload[5]]) as usize;
    if count == 0 || payload.len() < 6 + count * 2 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = 6 + i * 2;
        out.push(u16::from_be_bytes([payload[off], payload[off + 1]]));
    }
    Some((seq, out))
}

// ---------- Receiver-side UDP Reassembler + XOR FEC Recovery ----------

struct PendingAu {
    seq: u32,
    keyframe: bool,
    codec: u8,
    pts_ms: u64,
    width: u16,
    height: u16,
    data_shards: usize,
    fec_group: u8,
    shards: Vec<Option<Vec<u8>>>,
    parity: BTreeMap<usize, (u16, Vec<u8>)>,
    present_count: usize,
    created_at: Instant,
    nacked: bool,
}

impl PendingAu {
    fn try_fec_recover(&mut self) -> u64 {
        if self.fec_group < 2 {
            return 0;
        }
        let gsz = self.fec_group as usize;
        let mut recovered = 0u64;
        let parity_keys: Vec<usize> = self.parity.keys().copied().collect();
        for g in parity_keys {
            let start = g * gsz;
            if start >= self.data_shards {
                continue;
            }
            let end = (start + gsz).min(self.data_shards);
            let mut missing_idx: Option<usize> = None;
            let mut missing_count = 0usize;
            for idx in start..end {
                if self.shards[idx].is_none() {
                    missing_idx = Some(idx);
                    missing_count += 1;
                    if missing_count > 1 {
                        break;
                    }
                }
            }
            if missing_count != 1 {
                continue;
            }
            let Some(miss) = missing_idx else {
                continue;
            };
            let Some((xor_len, xor_data)) = self.parity.get(&g) else {
                continue;
            };
            let mut orig_len = *xor_len as usize;
            let mut rec = xor_data.clone();
            for idx in start..end {
                if idx == miss {
                    continue;
                }
                if let Some(ref chunk) = self.shards[idx] {
                    orig_len ^= chunk.len();
                    if rec.len() < chunk.len() {
                        rec.resize(chunk.len(), 0);
                    }
                    for (dst, &src) in rec.iter_mut().zip(chunk.iter()) {
                        *dst ^= src;
                    }
                }
            }
            if orig_len <= UDP_SHARD_PAYLOAD_MAX && orig_len <= rec.len() {
                rec.truncate(orig_len);
                self.shards[miss] = Some(rec);
                self.present_count += 1;
                recovered += 1;
            }
        }
        recovered
    }

    fn is_complete(&self) -> bool {
        self.present_count == self.data_shards
    }

    fn assemble(self) -> VideoAu {
        let total_len: usize = self
            .shards
            .iter()
            .filter_map(|s| s.as_ref().map(|v| v.len()))
            .sum();
        let mut data = Vec::with_capacity(total_len);
        for chunk in self.shards.into_iter().flatten() {
            data.extend_from_slice(&chunk);
        }
        VideoAu {
            seq: self.seq,
            keyframe: self.keyframe,
            pts_ms: self.pts_ms,
            width: self.width,
            height: self.height,
            data,
            codec: self.codec,
        }
    }
}

pub struct UdpReassembler {
    pending: BTreeMap<u32, PendingAu>,
    completed: VecDeque<u32>,
    fec_recovered: u64,
    newest_seq: Option<u32>,
}

impl Default for UdpReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl UdpReassembler {
    pub fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
            completed: VecDeque::with_capacity(64),
            fec_recovered: 0,
            newest_seq: None,
        }
    }

    pub fn fec_recovered(&self) -> u64 {
        self.fec_recovered
    }

    fn mark_completed(&mut self, seq: u32) {
        if self.completed.len() >= 64 {
            self.completed.pop_front();
        }
        self.completed.push_back(seq);
    }

    fn seq_is_newer(a: u32, b: u32) -> bool {
        (a.wrapping_sub(b) as i32) > 0
    }

    pub fn ingest(&mut self, datagram: &[u8], now: Instant) -> Option<VideoAu> {
        if datagram.len() < UDP_DATA_HEADER_LEN || datagram[0..4] != UDP_DATA_MAGIC {
            return None;
        }
        let seq = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let flags = datagram[8];
        let shard_idx = u16::from_be_bytes([datagram[9], datagram[10]]) as usize;
        let data_shards = u16::from_be_bytes([datagram[11], datagram[12]]) as usize;
        let fec_group = datagram[13];
        let pts_ms = u64::from_be_bytes([
            datagram[14],
            datagram[15],
            datagram[16],
            datagram[17],
            datagram[18],
            datagram[19],
            datagram[20],
            datagram[21],
        ]);
        let width = u16::from_be_bytes([datagram[22], datagram[23]]);
        let height = u16::from_be_bytes([datagram[24], datagram[25]]);
        let is_fec = (flags & UDP_FLAG_FEC) != 0;
        let (keyframe, codec) = decode_flags(flags);

        if data_shards == 0 || data_shards > 16_384 {
            return None;
        }
        if self.completed.contains(&seq) {
            return None;
        }

        if self
            .newest_seq
            .map_or(true, |cur| Self::seq_is_newer(seq, cur))
        {
            self.newest_seq = Some(seq);
        }

        if !self.pending.contains_key(&seq) && self.pending.len() >= MAX_INFLIGHT_AUS {
            // Evict oldest incomplete AU to stay strictly bounded.
            if let Some(oldest_key) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.created_at)
                .map(|(k, _)| *k)
            {
                self.pending.remove(&oldest_key);
            }
        }

        let pending = self.pending.entry(seq).or_insert_with(|| PendingAu {
            seq,
            keyframe,
            codec,
            pts_ms,
            width,
            height,
            data_shards,
            fec_group,
            shards: vec![None; data_shards],
            parity: BTreeMap::new(),
            present_count: 0,
            created_at: now,
            nacked: false,
        });
        if pending.data_shards != data_shards {
            return None;
        }

        let body = &datagram[UDP_DATA_HEADER_LEN..];
        if is_fec {
            if body.len() < 2 {
                return None;
            }
            let xor_len = u16::from_be_bytes([body[0], body[1]]);
            let xor_data = body[2..].to_vec();
            pending.parity.entry(shard_idx).or_insert((xor_len, xor_data));
        } else {
            if shard_idx >= pending.data_shards {
                return None;
            }
            if pending.shards[shard_idx].is_none() {
                pending.shards[shard_idx] = Some(body.to_vec());
                pending.present_count += 1;
            }
        }

        self.fec_recovered += pending.try_fec_recover();
        if pending.is_complete() {
            let done = self.pending.remove(&seq)?;
            self.mark_completed(seq);
            return Some(done.assemble());
        }
        None
    }

    pub fn collect_nacks(&mut self, now: Instant) -> Vec<(u32, Vec<u16>)> {
        let newest = self.newest_seq;
        let mut out = Vec::new();
        for p in self.pending.values_mut() {
            if p.nacked {
                continue;
            }
            let aged = now.duration_since(p.created_at) >= Duration::from_millis(NACK_DELAY_MS);
            let superseded = newest.is_some_and(|n| Self::seq_is_newer(n, p.seq));
            if !aged && !superseded {
                continue;
            }
            let missing: Vec<u16> = p
                .shards
                .iter()
                .enumerate()
                .filter_map(|(idx, s)| if s.is_none() { Some(idx as u16) } else { None })
                .collect();
            if (1..=16).contains(&missing.len()) {
                p.nacked = true;
                out.push((p.seq, missing));
            }
        }
        out
    }

    pub fn expire_stale(&mut self, now: Instant) -> bool {
        let before = self.pending.len();
        self.pending
            .retain(|_, p| now.duration_since(p.created_at) < Duration::from_millis(REASSEMBLE_EXPIRE_MS));
        self.pending.len() < before
    }
}

// ---------- Sender-side DirectServer (TCP + UDP + FEC + NACK Cache + Pong) ----------

#[cfg(any(feature = "sender", test))]
struct ClientQueue {
    items: VecDeque<Arc<VideoAu>>,
    waiting_for_keyframe: bool,
}

#[cfg(any(feature = "sender", test))]
struct ClientSlot {
    queue: Mutex<ClientQueue>,
    cv: Condvar,
    closed: AtomicBool,
    token: AtomicU32,
    udp_peer: Mutex<Option<SocketAddr>>,
    tcp_writer: Mutex<Option<TcpStream>>,
}

#[cfg(any(feature = "sender", test))]
impl ClientSlot {
    fn new(tcp_writer: Option<TcpStream>) -> Self {
        Self {
            queue: Mutex::new(ClientQueue {
                items: VecDeque::with_capacity(MAX_CLIENT_QUEUE),
                waiting_for_keyframe: true,
            }),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
            token: AtomicU32::new(0),
            udp_peer: Mutex::new(None),
            tcp_writer: Mutex::new(tcp_writer),
        }
    }

    fn set_udp_peer(&self, peer: Option<SocketAddr>) {
        if let Ok(mut g) = self.udp_peer.lock() {
            *g = peer;
        }
    }

    fn udp_peer(&self) -> Option<SocketAddr> {
        self.udp_peer.lock().ok().and_then(|g| *g)
    }

    fn write_tcp(&self, bytes: &[u8]) -> bool {
        let mut g = match self.tcp_writer.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(ref mut stream) = *g else {
            return false;
        };
        stream.write_all(bytes).is_ok()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.set_udp_peer(None);
        if let Ok(mut g) = self.tcp_writer.lock() {
            g.take();
        }
        self.cv.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Enqueues an AU with keyframe-safe overflow handling.
    /// Returns `true` if the server should ask the encoder for an immediate IDR.
    fn push(&self, au: &Arc<VideoAu>) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut q = match self.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if q.waiting_for_keyframe {
            if au.keyframe {
                q.items.push_back(Arc::clone(au));
                q.waiting_for_keyframe = false;
                drop(q);
                self.cv.notify_one();
                return false;
            }
            return false;
        }
        if q.items.len() >= MAX_CLIENT_QUEUE {
            q.items.clear();
            if au.keyframe {
                q.items.push_back(Arc::clone(au));
                q.waiting_for_keyframe = false;
                drop(q);
                self.cv.notify_one();
                return false;
            } else {
                q.waiting_for_keyframe = true;
                return true;
            }
        }
        q.items.push_back(Arc::clone(au));
        drop(q);
        self.cv.notify_one();
        false
    }

    fn pop(&self, stop: &AtomicBool) -> Option<Arc<VideoAu>> {
        let mut q = match self.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        loop {
            if stop.load(Ordering::Acquire) || self.is_closed() {
                return None;
            }
            if let Some(au) = q.items.pop_front() {
                return Some(au);
            }
            let (g, _) = match self.cv.wait_timeout(q, Duration::from_millis(120)) {
                Ok(v) => v,
                Err(p) => p.into_inner(),
            };
            q = g;
        }
    }
}

#[cfg(any(feature = "sender", test))]
struct ShardCache {
    entries: VecDeque<(u32, Arc<Vec<Vec<u8>>>)>,
}

#[cfg(any(feature = "sender", test))]
impl ShardCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(SHARD_CACHE_MAX_AUS),
        }
    }

    fn insert(&mut self, seq: u32, shards: Arc<Vec<Vec<u8>>>) {
        if self.entries.len() >= SHARD_CACHE_MAX_AUS {
            self.entries.pop_front();
        }
        self.entries.push_back((seq, shards));
    }

    fn get(&self, seq: u32) -> Option<Arc<Vec<Vec<u8>>>> {
        self.entries
            .iter()
            .rev()
            .find(|(s, _)| *s == seq)
            .map(|(_, v)| Arc::clone(v))
    }
}

#[cfg(any(feature = "sender", test))]
struct ServerShared {
    stop: AtomicBool,
    clients_list: Mutex<Vec<Arc<ClientSlot>>>,
    pending_punches: Mutex<VecDeque<(u32, SocketAddr, Instant)>>,
    last_sender_state: Mutex<Option<Vec<u8>>>,
    shard_cache: Mutex<ShardCache>,
    udp_sock: Option<Arc<UdpSocket>>,
    on_keyframe: Arc<dyn Fn() + Send + Sync>,
    on_remote_config: Arc<dyn Fn(serde_json::Value) + Send + Sync>,
    on_remote_input: Arc<dyn Fn(RemoteInputEvent) + Send + Sync>,
    clients_accepted: AtomicU64,
    frames: AtomicU64,
    dropped_overflows: AtomicU64,
    congestion_events: Arc<AtomicU64>,
    fec_packets_sent: AtomicU64,
    nacks_served: AtomicU64,
    last_nack_ms: AtomicU64,
}

#[cfg(any(feature = "sender", test))]
impl ServerShared {
    fn publish(&self, au: VideoAu) {
        let au = Arc::new(au);
        let mut need_kf = false;
        let mut list = match self.clients_list.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        list.retain(|slot| {
            if slot.is_closed() {
                return false;
            }
            if slot.push(&au) {
                need_kf = true;
                self.dropped_overflows.fetch_add(1, Ordering::Relaxed);
                self.congestion_events.fetch_add(1, Ordering::Relaxed);
            }
            true
        });
        drop(list);
        if need_kf {
            (self.on_keyframe)();
        }
    }

    fn active_clients(&self) -> usize {
        let list = match self.clients_list.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        list.iter().filter(|s| !s.is_closed()).count()
    }

    fn get_or_build_shards(&self, au: &VideoAu) -> Arc<Vec<Vec<u8>>> {
        if let Ok(cache) = self.shard_cache.lock() {
            if let Some(existing) = cache.get(au.seq) {
                return existing;
            }
        }
        let last_nack = self.last_nack_ms.load(Ordering::Relaxed);
        let lossy = last_nack != 0 && now_unix_ms().saturating_sub(last_nack) < 10_000;
        let gsz = match (au.keyframe, lossy) {
            (true, true) => 2,
            (true, false) => FEC_GROUP_KEYFRAME,
            (false, true) => 4,
            (false, false) => FEC_GROUP_DELTA,
        };
        let built = Arc::new(fragment_and_fec(au, gsz));
        let fec_cnt = built
            .iter()
            .filter(|pkt| pkt.len() >= UDP_DATA_HEADER_LEN && (pkt[8] & UDP_FLAG_FEC) != 0)
            .count() as u64;
        if fec_cnt > 0 {
            self.fec_packets_sent.fetch_add(fec_cnt, Ordering::Relaxed);
        }
        if let Ok(mut cache) = self.shard_cache.lock() {
            cache.insert(au.seq, Arc::clone(&built));
        }
        built
    }
}

/// Handle that lets the encoder publish without owning the server.
#[cfg(any(feature = "sender", test))]
#[derive(Clone)]
pub struct DirectPublisher {
    shared: Arc<ServerShared>,
}

#[cfg(any(feature = "sender", test))]
impl DirectPublisher {
    pub fn publish(&self, au: VideoAu) {
        self.shared.publish(au);
    }

    #[allow(dead_code)]
    pub fn active_clients(&self) -> usize {
        self.shared.active_clients()
    }
}

#[cfg(any(feature = "sender", test))]
fn bind_tcp_retry(port: u16) -> Result<TcpListener, String> {
    let mut last_err = None;
    let max_attempts = if port == 0 { 1 } else { 6 };
    for attempt in 0..max_attempts {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => return Ok(l),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt + 1 < max_attempts => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    Err(format!(
        "Không mở được cổng video trực tiếp {port}: {}",
        last_err.unwrap()
    ))
}

#[cfg(any(feature = "sender", test))]
fn bind_udp_retry(port: u16) -> Option<UdpSocket> {
    let max_attempts = if port == 0 { 1 } else { 6 };
    for attempt in 0..max_attempts {
        match UdpSocket::bind(("0.0.0.0", port)) {
            Ok(s) => return Some(s),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt + 1 < max_attempts => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
    None
}

/// Sender-side broadcast server (TCP + UDP + XOR FEC + NACK). One instance per sender session.
#[cfg(any(feature = "sender", test))]
pub struct DirectServer {
    shared: Arc<ServerShared>,
    tcp_join: Mutex<Option<JoinHandle<()>>>,
    udp_join: Mutex<Option<JoinHandle<()>>>,
    port: u16,
}

#[cfg(any(feature = "sender", test))]
impl DirectServer {
    #[allow(dead_code)]
    pub fn start(port: u16, on_log: Arc<dyn Fn(String) + Send + Sync>) -> Result<Self, String> {
        Self::start_with_keyframe_cb(port, Arc::new(|| {}), on_log)
    }

    pub fn start_with_keyframe_cb(
        port: u16,
        on_keyframe_request: Arc<dyn Fn() + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_callbacks(port, on_keyframe_request, Arc::new(|_| {}), on_log)
    }

    pub fn start_with_callbacks(
        port: u16,
        on_keyframe_request: Arc<dyn Fn() + Send + Sync>,
        on_remote_config: Arc<dyn Fn(serde_json::Value) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_full_callbacks(
            port,
            on_keyframe_request,
            on_remote_config,
            Arc::new(|_| {}),
            on_log,
        )
    }

    pub fn start_with_full_callbacks(
        port: u16,
        on_keyframe_request: Arc<dyn Fn() + Send + Sync>,
        on_remote_config: Arc<dyn Fn(serde_json::Value) + Send + Sync>,
        on_remote_input: Arc<dyn Fn(RemoteInputEvent) + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let listener = bind_tcp_retry(port)?;
        let actual_port = listener
            .local_addr()
            .map_err(|e| format!("Không đọc được cổng video trực tiếp: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Không đặt được nonblocking cho cổng {actual_port}: {e}"))?;

        let udp_sock = bind_udp_retry(actual_port).map(|s| {
            let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
            let _ = s.set_write_timeout(Some(Duration::from_millis(100)));
            Arc::new(s)
        });

        let shared = Arc::new(ServerShared {
            stop: AtomicBool::new(false),
            clients_list: Mutex::new(Vec::new()),
            pending_punches: Mutex::new(VecDeque::new()),
            last_sender_state: Mutex::new(None),
            shard_cache: Mutex::new(ShardCache::new()),
            udp_sock: udp_sock.clone(),
            on_keyframe: on_keyframe_request,
            on_remote_config,
            on_remote_input,
            clients_accepted: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            dropped_overflows: AtomicU64::new(0),
            congestion_events: Arc::new(AtomicU64::new(0)),
            fec_packets_sent: AtomicU64::new(0),
            nacks_served: AtomicU64::new(0),
            last_nack_ms: AtomicU64::new(0),
        });

        let thread_shared = Arc::clone(&shared);
        let tcp_join = thread::Builder::new()
            .name("lanstream-direct-video".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    accept_loop(listener, thread_shared, on_log);
                }));
            })
            .map_err(|e| format!("Không tạo được luồng video trực tiếp: {e}"))?;

        let udp_join = if let Some(sock) = udp_sock {
            let u_shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("lanstream-direct-udp-punch".to_owned())
                .spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        udp_punch_loop(sock, u_shared);
                    }));
                })
                .ok()
        } else {
            None
        };

        Ok(Self {
            shared,
            tcp_join: Mutex::new(Some(tcp_join)),
            udp_join: Mutex::new(udp_join),
            port: actual_port,
        })
    }

    /// Cloneable publisher handle for the encoder thread.
    pub fn publisher(&self) -> DirectPublisher {
        DirectPublisher {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Shared congestion counter (NACKs + TCP queue overflows) consumed by encoder ABR.
    pub fn congestion_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.congestion_events)
    }

    pub fn local_port(&self) -> u16 {
        self.port
    }

    #[allow(dead_code)]
    pub fn port(&self) -> u16 {
        self.port
    }

    #[allow(dead_code)]
    pub fn client_count(&self) -> u64 {
        self.shared.clients_accepted.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn frames_sent(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn dropped_overflows(&self) -> u64 {
        self.shared.dropped_overflows.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn fec_packets_sent(&self) -> u64 {
        self.shared.fec_packets_sent.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn nacks_served(&self) -> u64 {
        self.shared.nacks_served.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn active_clients(&self) -> usize {
        self.shared.active_clients()
    }

    #[allow(dead_code)]
    pub fn udp_clients(&self) -> usize {
        let list = match self.shared.clients_list.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        list.iter()
            .filter(|s| !s.is_closed() && s.udp_peer().is_some())
            .count()
    }

    /// Broadcasts Máy 1's live state & device inventory to every connected receiver
    /// and caches it for immediate delivery to future receivers.
    pub fn set_sender_state(&self, state: &serde_json::Value) {
        let Ok(bytes) = serde_json::to_vec(state) else {
            return;
        };
        if bytes.len() > MAX_SENDER_STATE_BYTES {
            return;
        }
        let wire = encode_tcp_sender_state(&bytes);
        if let Ok(mut last) = self.shared.last_sender_state.lock() {
            *last = Some(wire.clone());
        }
        let list = match self.shared.clients_list.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        for slot in list.iter() {
            if !slot.is_closed() {
                let _ = slot.write_tcp(&wire);
            }
        }
    }

    /// Publishes an encoded access unit to every connected receiver.
    #[allow(dead_code)]
    pub fn publish(&self, au: VideoAu) {
        self.shared.publish(au);
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Ok(list) = self.shared.clients_list.lock() {
            for slot in list.iter() {
                slot.close();
            }
        }
        for holder in [&self.tcp_join, &self.udp_join] {
            let handle = match holder.lock() {
                Ok(mut g) => g.take(),
                Err(p) => p.into_inner().take(),
            };
            if let Some(handle) = handle {
                let deadline = Instant::now() + Duration::from_millis(1_200);
                while !handle.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }
}

#[cfg(any(feature = "sender", test))]
impl Drop for DirectServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(any(feature = "sender", test))]
fn udp_punch_loop(sock: Arc<UdpSocket>, shared: Arc<ServerShared>) {
    let mut buf = [0u8; 64];
    while !shared.stop.load(Ordering::Acquire) {
        match sock.recv_from(&mut buf) {
            Ok((n, peer)) if n >= 8 && buf[0..4] == UDP_PUNCH_MAGIC => {
                let token = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                if token == 0 {
                    continue;
                }
                let matched = {
                    let list = match shared.clients_list.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    if let Some(slot) = list
                        .iter()
                        .find(|s| !s.is_closed() && s.token.load(Ordering::Acquire) == token)
                    {
                        slot.set_udp_peer(Some(peer));
                        true
                    } else {
                        false
                    }
                };
                if !matched {
                    let now = Instant::now();
                    let mut pending = match shared.pending_punches.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    pending.retain(|(t, _, ts)| {
                        *t != token && now.duration_since(*ts) < Duration::from_secs(5)
                    });
                    if pending.len() >= 32 {
                        pending.pop_front();
                    }
                    pending.push_back((token, peer, now));
                }
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

#[cfg(any(feature = "sender", test))]
fn accept_loop(
    listener: TcpListener,
    shared: Arc<ServerShared>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
                let ctrl_stream = stream.try_clone().ok();
                shared.clients_accepted.fetch_add(1, Ordering::Relaxed);
                let slot = Arc::new(ClientSlot::new(Some(stream)));
                if let Ok(last) = shared.last_sender_state.lock() {
                    if let Some(ref wire) = *last {
                        let _ = slot.write_tcp(wire);
                    }
                }
                {
                    let mut list = match shared.clients_list.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    list.push(Arc::clone(&slot));
                }
                // Request an immediate IDR so the newly connected client starts cleanly (< 1 frame).
                (shared.on_keyframe)();
                on_log(format!(
                    "Máy 2 kết nối kênh video trực tiếp ({addr}) — không xác thực chứng chỉ"
                ));

                if let Some(ctrl_s) = ctrl_stream {
                    let ctrl_slot = Arc::clone(&slot);
                    let ctrl_shared = Arc::clone(&shared);
                    let _ = thread::Builder::new()
                        .name("lanstream-direct-ctrl".to_owned())
                        .spawn(move || {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                control_reader_loop(ctrl_s, ctrl_slot, ctrl_shared);
                            }));
                        });
                }

                let client_shared = Arc::clone(&shared);
                let client_slot = Arc::clone(&slot);
                let log = Arc::clone(&on_log);
                let _ = thread::Builder::new()
                    .name("lanstream-direct-client".to_owned())
                    .spawn(move || {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            client_writer_loop(client_slot, client_shared);
                        }));
                        log(format!("Máy 2 ngắt kênh video trực tiếp ({addr})"));
                    });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(12));
            }
            Err(_) => thread::sleep(Duration::from_millis(40)),
        }
    }
}

#[cfg(any(feature = "sender", test))]
fn control_reader_loop(
    mut stream: TcpStream,
    slot: Arc<ClientSlot>,
    shared: Arc<ServerShared>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    while !shared.stop.load(Ordering::Acquire) && !slot.is_closed() {
        match stream.read(&mut chunk) {
            Ok(0) => {
                slot.close();
                break;
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_CTRL_BUF_BYTES {
                    buf.clear();
                    continue;
                }
                loop {
                    match decode_direct_frame(&buf) {
                        Ok(Some((frame, consumed))) => {
                            buf.drain(0..consumed);
                            match frame.kind {
                                DirectMsg::Hello => {
                                    if let Ok(val) =
                                        serde_json::from_slice::<serde_json::Value>(&frame.payload)
                                    {
                                        if let Some(tok) = val.get("token").and_then(|v| v.as_u64())
                                        {
                                            let tok_u32 = tok as u32;
                                            slot.token.store(tok_u32, Ordering::Release);
                                            if tok_u32 != 0 {
                                                let now = Instant::now();
                                                let mut pending = match shared.pending_punches.lock() {
                                                    Ok(g) => g,
                                                    Err(p) => p.into_inner(),
                                                };
                                                pending.retain(|(_, _, ts)| {
                                                    now.duration_since(*ts) < Duration::from_secs(5)
                                                });
                                                if let Some(pos) = pending
                                                    .iter()
                                                    .position(|(t, _, _)| *t == tok_u32)
                                                {
                                                    if let Some((_, peer, _)) = pending.remove(pos) {
                                                        slot.set_udp_peer(Some(peer));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    (shared.on_keyframe)();
                                }
                                DirectMsg::RequestKeyframe => {
                                    (shared.on_keyframe)();
                                }
                                DirectMsg::Nack => {
                                    if let Some((seq, missing)) = decode_nack_payload(&frame.payload)
                                    {
                                        shared
                                            .last_nack_ms
                                            .store(now_unix_ms(), Ordering::Relaxed);
                                        shared.congestion_events.fetch_add(1, Ordering::Relaxed);
                                        if let (Some(peer), Some(ref sock)) =
                                            (slot.udp_peer(), shared.udp_sock.as_ref())
                                        {
                                            let cached = shared
                                                .shard_cache
                                                .lock()
                                                .ok()
                                                .and_then(|c| c.get(seq));
                                            if let Some(shards) = cached {
                                                for idx in missing {
                                                    if let Some(pkt) = shards.get(idx as usize) {
                                                        let _ = sock.send_to(pkt, peer);
                                                        shared
                                                            .nacks_served
                                                            .fetch_add(1, Ordering::Relaxed);
                                                    }
                                                }
                                            } else {
                                                (shared.on_keyframe)();
                                            }
                                        }
                                    }
                                }
                                DirectMsg::TransportSwitch => {
                                    if frame.payload.as_slice() == b"tcp" {
                                        slot.set_udp_peer(None);
                                    }
                                }
                                DirectMsg::RemoteConfig => {
                                    if let Ok(val) =
                                        serde_json::from_slice::<serde_json::Value>(&frame.payload)
                                    {
                                        (shared.on_remote_config)(val);
                                    }
                                }
                                DirectMsg::RemoteInput => {
                                    if let Some(ev) = decode_remote_input(&frame.payload) {
                                        (shared.on_remote_input)(ev);
                                    }
                                }
                                DirectMsg::Ping => {
                                    if frame.payload.len() >= 8 {
                                        let ts_ms = u64::from_be_bytes([
                                            frame.payload[0],
                                            frame.payload[1],
                                            frame.payload[2],
                                            frame.payload[3],
                                            frame.payload[4],
                                            frame.payload[5],
                                            frame.payload[6],
                                            frame.payload[7],
                                        ]);
                                        if let (Some(peer), Some(ref sock)) =
                                            (slot.udp_peer(), shared.udp_sock.as_ref())
                                        {
                                            let pong = encode_udp_pong(ts_ms);
                                            let _ = sock.send_to(&pong, peer);
                                        } else {
                                            let pong = encode_tcp_pong(ts_ms);
                                            let _ = slot.write_tcp(&pong);
                                        }
                                    }
                                }
                                DirectMsg::Quit => {
                                    slot.close();
                                    return;
                                }
                                _ => {}
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            buf.clear();
                            break;
                        }
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                slot.close();
                break;
            }
        }
    }
}

#[cfg(any(feature = "sender", test))]
fn encode_tcp_sender_state(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&DIRECT_STREAM_PORT.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.push(TCP_FLAG_SENDER_STATE);
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(any(feature = "sender", test))]
fn client_writer_loop(slot: Arc<ClientSlot>, shared: Arc<ServerShared>) {
    while let Some(au) = slot.pop(&shared.stop) {
        if let (Some(peer), Some(ref sock)) = (slot.udp_peer(), shared.udp_sock.as_ref()) {
            let shards = shared.get_or_build_shards(&au);
            let count = shards.len();
            let pacing_start = if count > 16 { Some(Instant::now()) } else { None };
            let total_budget_us = ((count as u64) * 20).min(3_000);
            let mut ok = true;
            for (idx, pkt) in shards.iter().enumerate() {
                if sock.send_to(pkt, peer).is_err() {
                    ok = false;
                    break;
                }
                if let Some(t0) = pacing_start {
                    if idx + 1 < count && (idx + 1) % 8 == 0 {
                        let target_us = total_budget_us * ((idx + 1) as u64) / (count as u64);
                        let target = t0 + Duration::from_micros(target_us);
                        while Instant::now() < target && !shared.stop.load(Ordering::Relaxed) {
                            std::thread::yield_now();
                        }
                    }
                }
            }
            if ok {
                shared.frames.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // Fall back to TCP on UDP send failure.
            slot.set_udp_peer(None);
        }
        let wire = encode_video_frame(&au);
        if !slot.write_tcp(&wire) {
            break;
        }
        shared.frames.fetch_add(1, Ordering::Relaxed);
    }
    slot.close();
}

// --- Receiver-side DirectClient (UDP+FEC+NACK preferred, auto TCP fallback) ---

#[cfg(any(feature = "receiver", test))]
struct ClientShared {
    stop: AtomicBool,
    connected: AtomicBool,
    udp_active: AtomicBool,
    prefer_udp: AtomicBool,
    switch_to_tcp_req: AtomicBool,
    pending_remote_configs: Mutex<VecDeque<Vec<u8>>>,
    pending_inputs: Mutex<VecDeque<Vec<u8>>>,
    sender_state: Mutex<Option<serde_json::Value>>,
    frames: AtomicU64,
    last_seq: AtomicU64,
    has_emitted: AtomicBool,
    last_emitted_seq: AtomicU32,
    rtt_ms: AtomicU64,
    fec_recovered: AtomicU64,
    nacks_sent: AtomicU64,
    keyframe_requested: Arc<AtomicBool>,
}

#[cfg(any(feature = "receiver", test))]
impl ClientShared {
    fn emit_au(&self, au: VideoAu, on_au: &dyn Fn(VideoAu)) {
        if self.has_emitted.load(Ordering::Acquire) {
            let prev = self.last_emitted_seq.load(Ordering::Acquire);
            if au.seq == prev {
                return;
            }
            if !au.keyframe && au.seq != prev.wrapping_add(1) {
                self.keyframe_requested.store(true, Ordering::Release);
            }
        }
        self.has_emitted.store(true, Ordering::Release);
        self.last_emitted_seq.store(au.seq, Ordering::Release);
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.last_seq.store(au.seq as u64, Ordering::Relaxed);
        on_au(au);
    }
}

/// Receiver-side direct video client. No certificate or host-key check: LANStream
/// trusts the local LAN by design.
#[cfg(any(feature = "receiver", test))]
pub struct DirectClient {
    shared: Arc<ClientShared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(any(feature = "receiver", test))]
impl DirectClient {
    #[allow(dead_code)]
    pub fn start(host: String, port: u16, on_au: Arc<dyn Fn(VideoAu) + Send + Sync>) -> Self {
        Self::start_with_keyframe_flag(host, port, Arc::new(AtomicBool::new(false)), on_au)
    }

    pub fn start_with_keyframe_flag(
        host: String,
        port: u16,
        keyframe_requested: Arc<AtomicBool>,
        on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
    ) -> Self {
        Self::start_inner(host, port, true, keyframe_requested, on_au)
    }

    #[allow(dead_code)]
    pub fn start_tcp_only(
        host: String,
        port: u16,
        keyframe_requested: Arc<AtomicBool>,
        on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
    ) -> Self {
        Self::start_inner(host, port, false, keyframe_requested, on_au)
    }

    fn start_inner(
        host: String,
        port: u16,
        prefer_udp: bool,
        keyframe_requested: Arc<AtomicBool>,
        on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
    ) -> Self {
        let shared = Arc::new(ClientShared {
            stop: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            udp_active: AtomicBool::new(false),
            prefer_udp: AtomicBool::new(prefer_udp),
            switch_to_tcp_req: AtomicBool::new(false),
            pending_remote_configs: Mutex::new(VecDeque::new()),
            pending_inputs: Mutex::new(VecDeque::new()),
            sender_state: Mutex::new(None),
            frames: AtomicU64::new(0),
            last_seq: AtomicU64::new(0),
            has_emitted: AtomicBool::new(false),
            last_emitted_seq: AtomicU32::new(0),
            rtt_ms: AtomicU64::new(0),
            fec_recovered: AtomicU64::new(0),
            nacks_sent: AtomicU64::new(0),
            keyframe_requested,
        });
        let shared_t = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("lanstream-direct-recv".to_owned())
            .spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    receive_loop(host, port, shared_t, on_au);
                }));
            })
            .ok();
        Self {
            shared,
            join: Mutex::new(join),
        }
    }

    pub fn request_keyframe(&self) {
        self.shared.keyframe_requested.store(true, Ordering::Release);
    }

    pub fn sender_state(&self) -> Option<serde_json::Value> {
        self.shared.sender_state.lock().ok().and_then(|g| g.clone())
    }

    pub fn send_remote_config(&self, cfg: serde_json::Value) {
        if let Ok(bytes) = serde_json::to_vec(&cfg) {
            if let Ok(mut q) = self.shared.pending_remote_configs.lock() {
                if q.len() >= 16 {
                    q.pop_front();
                }
                q.push_back(bytes);
            }
        }
    }

    pub fn send_input(&self, ev: &RemoteInputEvent) {
        let bytes = encode_remote_input(ev);
        let Ok(mut q) = self.shared.pending_inputs.lock() else {
            return;
        };
        if let Some(back) = q.back_mut() {
            if bytes.first() == Some(&1) && back.first() == Some(&1) && back.len() == 5 {
                // Coalesce consecutive absolute mouse moves.
                *back = bytes;
                return;
            }
            if bytes.first() == Some(&2) && back.first() == Some(&2) && back.len() == 5 {
                // Accumulate consecutive relative mouse deltas.
                let dx = i16::from_be_bytes([back[1], back[2]])
                    .saturating_add(i16::from_be_bytes([bytes[1], bytes[2]]));
                let dy = i16::from_be_bytes([back[3], back[4]])
                    .saturating_add(i16::from_be_bytes([bytes[3], bytes[4]]));
                back[1..3].copy_from_slice(&dx.to_be_bytes());
                back[3..5].copy_from_slice(&dy.to_be_bytes());
                return;
            }
        }
        if q.len() >= 128 {
            q.pop_front();
        }
        q.push_back(bytes);
    }

    pub fn send_inputs(&self, evs: &[RemoteInputEvent]) {
        for ev in evs {
            self.send_input(ev);
        }
    }

    pub fn set_transport_mode(&self, prefer_udp: bool) {
        self.shared.prefer_udp.store(prefer_udp, Ordering::Release);
        if prefer_udp {
            self.shared.switch_to_tcp_req.store(false, Ordering::Release);
        } else {
            self.shared.udp_active.store(false, Ordering::Release);
            self.shared.switch_to_tcp_req.store(true, Ordering::Release);
        }
    }

    #[allow(dead_code)]
    pub fn keyframe_trigger(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.keyframe_requested)
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    pub fn is_udp_active(&self) -> bool {
        self.shared.udp_active.load(Ordering::Acquire)
    }

    pub fn rtt_ms(&self) -> u64 {
        self.shared.rtt_ms.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn fec_recovered(&self) -> u64 {
        self.shared.fec_recovered.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn nacks_sent(&self) -> u64 {
        self.shared.nacks_sent.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let handle = match self.join.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(handle) = handle {
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(any(feature = "receiver", test))]
impl Drop for DirectClient {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(any(feature = "receiver", test))]
struct ControlFlushCtx<'a> {
    kf_flag: &'a AtomicBool,
    pending_nacks: &'a Mutex<VecDeque<Vec<u8>>>,
    pending_remote_configs: &'a Mutex<VecDeque<Vec<u8>>>,
    pending_inputs: &'a Mutex<VecDeque<Vec<u8>>>,
    switch_to_tcp: &'a AtomicBool,
    switch_to_tcp_req: &'a AtomicBool,
    last_ping: &'a mut Instant,
    nacks_sent: &'a AtomicU64,
}

#[cfg(any(feature = "receiver", test))]
fn flush_client_controls(stream: &mut TcpStream, ctx: &mut ControlFlushCtx<'_>) {
    if ctx.switch_to_tcp.swap(false, Ordering::AcqRel)
        || ctx.switch_to_tcp_req.swap(false, Ordering::AcqRel)
    {
        let sw = encode_direct_frame(DirectMsg::TransportSwitch, b"tcp");
        let _ = stream.write_all(&sw);
    }
    if ctx.kf_flag.swap(false, Ordering::AcqRel) {
        let frame = encode_direct_frame(DirectMsg::RequestKeyframe, &[]);
        let _ = stream.write_all(&frame);
    }
    if let Ok(mut q) = ctx.pending_remote_configs.lock() {
        while let Some(payload) = q.pop_front() {
            let frame = encode_direct_frame(DirectMsg::RemoteConfig, &payload);
            let _ = stream.write_all(&frame);
        }
    }
    if let Ok(mut q) = ctx.pending_inputs.lock() {
        while let Some(payload) = q.pop_front() {
            let frame = encode_direct_frame(DirectMsg::RemoteInput, &payload);
            let _ = stream.write_all(&frame);
        }
    }
    if let Ok(mut q) = ctx.pending_nacks.lock() {
        while let Some(payload) = q.pop_front() {
            let frame = encode_direct_frame(DirectMsg::Nack, &payload);
            let _ = stream.write_all(&frame);
            ctx.nacks_sent.fetch_add(1, Ordering::Relaxed);
        }
    }
    if ctx.last_ping.elapsed() >= Duration::from_millis(1000) {
        *ctx.last_ping = Instant::now();
        let ts = now_unix_ms();
        let ping = encode_direct_frame(DirectMsg::Ping, &ts.to_be_bytes());
        let _ = stream.write_all(&ping);
    }
}

#[cfg(any(feature = "receiver", test))]
fn udp_recv_loop(
    sock: UdpSocket,
    server_addr: SocketAddr,
    token: u32,
    conn_stop: Arc<AtomicBool>,
    shared: Arc<ClientShared>,
    pending_nacks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    switch_to_tcp: Arc<AtomicBool>,
    on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let mut buf = vec![0u8; 2048];
    let mut reasm = UdpReassembler::new();
    let mut last_udp_rx: Option<Instant> = None;
    let mut last_kf_expire = Instant::now() - Duration::from_secs(1);
    let mut punch_attempts: u32 = if shared.prefer_udp.load(Ordering::Acquire) {
        1
    } else {
        0
    };
    let mut was_prefer_udp = shared.prefer_udp.load(Ordering::Acquire);
    let mut last_punch = Instant::now();
    let mut last_udp_fallback: Option<Instant> = None;
    let punch_pkt = encode_udp_punch(token);

    while !shared.stop.load(Ordering::Acquire) && !conn_stop.load(Ordering::Acquire) {
        let prefer_udp = shared.prefer_udp.load(Ordering::Acquire);
        if prefer_udp && !was_prefer_udp {
            // Live switch TCP -> UDP: punch immediately without waiting for cooldown.
            punch_attempts = 0;
            last_udp_fallback = None;
            last_punch = Instant::now() - Duration::from_secs(1);
        }
        was_prefer_udp = prefer_udp;
        if !prefer_udp {
            last_udp_rx = None;
            thread::sleep(Duration::from_millis(40));
            continue;
        }
        if !shared.udp_active.load(Ordering::Acquire) && token != 0 {
            let interval = match last_udp_fallback {
                None if punch_attempts < 25 => Duration::from_millis(80),
                None => Duration::from_millis(10_000),
                Some(_) => Duration::from_millis(15_000),
            };
            if last_punch.elapsed() >= interval {
                let _ = sock.send_to(&punch_pkt, server_addr);
                punch_attempts = punch_attempts.saturating_add(1);
                last_punch = Instant::now();
            }
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _peer)) if n >= 12 && buf[0..4] == UDP_PONG_MAGIC => {
                let sent_ms = u64::from_be_bytes([
                    buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
                ]);
                let now_ms = now_unix_ms();
                if now_ms >= sent_ms {
                    shared.rtt_ms.store(now_ms - sent_ms, Ordering::Relaxed);
                }
            }
            Ok((n, _peer)) if n >= UDP_DATA_HEADER_LEN && buf[0..4] == UDP_DATA_MAGIC => {
                if !shared.prefer_udp.load(Ordering::Acquire) {
                    continue;
                }
                let now = Instant::now();
                last_udp_rx = Some(now);
                last_udp_fallback = None;
                shared.udp_active.store(true, Ordering::Release);
                if let Some(au) = reasm.ingest(&buf[..n], now) {
                    shared
                        .fec_recovered
                        .store(reasm.fec_recovered(), Ordering::Relaxed);
                    shared.emit_au(au, on_au.as_ref());
                } else {
                    shared
                        .fec_recovered
                        .store(reasm.fec_recovered(), Ordering::Relaxed);
                }
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }

        let now = Instant::now();
        let nacks = reasm.collect_nacks(now);
        if !nacks.is_empty() {
            if let Ok(mut q) = pending_nacks.lock() {
                for (seq, missing) in nacks {
                    if q.len() < 32 {
                        q.push_back(encode_nack_payload(seq, &missing));
                    }
                }
            }
        }
        if reasm.expire_stale(now) && last_kf_expire.elapsed() >= Duration::from_millis(250) {
            last_kf_expire = now;
            shared.keyframe_requested.store(true, Ordering::Release);
        }
        if shared.udp_active.load(Ordering::Acquire) {
            if let Some(last) = last_udp_rx {
                if now.duration_since(last) >= Duration::from_millis(UDP_FALLBACK_TIMEOUT_MS) {
                    shared.udp_active.store(false, Ordering::Release);
                    switch_to_tcp.store(true, Ordering::Release);
                    last_udp_fallback = Some(now);
                    last_punch = now;
                    last_udp_rx = None;
                }
            }
        }
    }
}

#[cfg(any(feature = "receiver", test))]
fn receive_loop(
    host: String,
    port: u16,
    shared: Arc<ClientShared>,
    on_au: Arc<dyn Fn(VideoAu) + Send + Sync>,
) {
    let addr = match (host.trim(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
    {
        Some(a) => a,
        None => return,
    };
    while !shared.stop.load(Ordering::Acquire) {
        let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(700)) {
            Ok(s) => s,
            Err(_) => {
                shared.connected.store(false, Ordering::Release);
                shared.udp_active.store(false, Ordering::Release);
                if let Ok(mut st) = shared.sender_state.lock() {
                    *st = None;
                }
                thread::sleep(Duration::from_millis(400));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

        let prefer_udp_now = shared.prefer_udp.load(Ordering::Acquire);
        let token = next_udp_token();
        let hello_json = serde_json::json!({
            "client": "lanstream-receiver",
            "token": token,
            "udp": prefer_udp_now,
        })
        .to_string();
        let hello = encode_direct_frame(DirectMsg::Hello, hello_json.as_bytes());
        if stream.write_all(&hello).is_err() {
            shared.connected.store(false, Ordering::Release);
            thread::sleep(Duration::from_millis(400));
            continue;
        }
        shared.keyframe_requested.store(false, Ordering::Release);
        shared.has_emitted.store(false, Ordering::Release);
        shared.udp_active.store(false, Ordering::Release);
        shared.connected.store(true, Ordering::Release);

        let conn_stop = Arc::new(AtomicBool::new(false));
        let pending_nacks: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let switch_to_tcp = Arc::new(AtomicBool::new(false));

        let udp_handle = UdpSocket::bind("0.0.0.0:0").ok().and_then(|sock| {
            if prefer_udp_now {
                let punch = encode_udp_punch(token);
                for _ in 0..3 {
                    let _ = sock.send_to(&punch, addr);
                }
            }
            let u_stop = Arc::clone(&conn_stop);
            let u_shared = Arc::clone(&shared);
            let u_nacks = Arc::clone(&pending_nacks);
            let u_switch = Arc::clone(&switch_to_tcp);
            let u_cb = Arc::clone(&on_au);
            thread::Builder::new()
                .name("lanstream-direct-udp-recv".to_owned())
                .spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        udp_recv_loop(sock, addr, token, u_stop, u_shared, u_nacks, u_switch, u_cb);
                    }));
                })
                .ok()
        });

        let mut last_ping = Instant::now() - Duration::from_millis(900);
        let mut ctrl = ControlFlushCtx {
            kf_flag: &shared.keyframe_requested,
            pending_nacks: &pending_nacks,
            pending_remote_configs: &shared.pending_remote_configs,
            pending_inputs: &shared.pending_inputs,
            switch_to_tcp: &switch_to_tcp,
            switch_to_tcp_req: &shared.switch_to_tcp_req,
            last_ping: &mut last_ping,
            nacks_sent: &shared.nacks_sent,
        };

        let mut header = [0u8; HEADER_LEN];
        loop {
            if shared.stop.load(Ordering::Acquire) {
                let quit = encode_direct_frame(DirectMsg::Quit, &[]);
                let _ = stream.write_all(&quit);
                break;
            }
            flush_client_controls(&mut stream, &mut ctrl);
            match read_exact_timeout(&mut stream, &mut header, &shared.stop, &mut ctrl) {
                Ok(true) => {}
                _ => break,
            }
            let conn_id = u16::from_be_bytes([header[0], header[1]]);
            let seq = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
            let flags = header[6];
            let pts_ms = u64::from_be_bytes([
                header[7], header[8], header[9], header[10], header[11], header[12], header[13],
                header[14],
            ]);
            let width = u16::from_be_bytes([header[15], header[16]]);
            let height = u16::from_be_bytes([header[17], header[18]]);
            let au_len = u32::from_be_bytes([header[19], header[20], header[21], header[22]]);
            if conn_id != DIRECT_STREAM_PORT || au_len as usize > MAX_AU_BYTES {
                break;
            }
            if flags == TCP_FLAG_PONG && au_len == 0 {
                let now_ms = now_unix_ms();
                if now_ms >= pts_ms {
                    shared.rtt_ms.store(now_ms - pts_ms, Ordering::Relaxed);
                }
                continue;
            }
            if flags == TCP_FLAG_SENDER_STATE && (au_len as usize) <= MAX_SENDER_STATE_BYTES {
                let mut data = vec![0u8; au_len as usize];
                match read_exact_timeout(&mut stream, &mut data, &shared.stop, &mut ctrl) {
                    Ok(true) => {
                        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&data) {
                            if let Ok(mut st) = shared.sender_state.lock() {
                                *st = Some(val);
                            }
                        }
                        continue;
                    }
                    _ => break,
                }
            }
            let mut data = vec![0u8; au_len as usize];
            match read_exact_timeout(&mut stream, &mut data, &shared.stop, &mut ctrl) {
                Ok(true) => {}
                _ => break,
            }
            let (keyframe, codec) = decode_flags(flags);
            shared.emit_au(
                VideoAu {
                    seq,
                    keyframe,
                    pts_ms,
                    width,
                    height,
                    data,
                    codec,
                },
                on_au.as_ref(),
            );
        }

        conn_stop.store(true, Ordering::Release);
        if let Some(h) = udp_handle {
            let _ = h.join();
        }
        shared.udp_active.store(false, Ordering::Release);
        shared.connected.store(false, Ordering::Release);
        if let Ok(mut st) = shared.sender_state.lock() {
            *st = None;
        }
        if !shared.stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(300));
        }
    }
}

#[cfg(any(feature = "receiver", test))]
fn read_exact_timeout(
    stream: &mut TcpStream,
    buf: &mut [u8],
    stop: &AtomicBool,
    ctrl: &mut ControlFlushCtx<'_>,
) -> std::io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                flush_client_controls(stream, ctrl);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frame_header_layout_and_codec_flags_roundtrip() {
        for (codec, keyframe) in [
            (CODEC_H264, true),
            (CODEC_H264, false),
            (CODEC_HEVC, true),
            (CODEC_HEVC, false),
        ] {
            let au = VideoAu {
                seq: 42,
                keyframe,
                pts_ms: 0x0102030405060708,
                width: 1920,
                height: 1080,
                data: vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB],
                codec,
            };
            let wire = encode_video_frame(&au);
            assert_eq!(&wire[0..2], &DIRECT_STREAM_PORT.to_be_bytes());
            assert_eq!(&wire[2..6], &42u32.to_be_bytes());
            let (dkf, dcodec) = decode_flags(wire[6]);
            assert_eq!(dkf, keyframe);
            assert_eq!(dcodec, codec);
            assert_eq!(u16::from_be_bytes([wire[15], wire[16]]), 1920);
            assert_eq!(u16::from_be_bytes([wire[17], wire[18]]), 1080);
            assert_eq!(
                u32::from_be_bytes([wire[19], wire[20], wire[21], wire[22]]) as usize,
                7
            );
            assert_eq!(&wire[23..], &[0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
        }
        assert_eq!(decode_flags(0), (false, CODEC_H264));
        assert_eq!(decode_flags(1), (true, CODEC_H264));
    }

    #[test]
    fn udp_fec_recovers_single_dropped_shard_per_group_zero_rtt() {
        // 10 shards + shorter last shard (tests exact xor_len recovery).
        let payload_len = UDP_SHARD_PAYLOAD_MAX * 9 + 333;
        let data: Vec<u8> = (0..payload_len).map(|i| (i.wrapping_mul(37) % 251) as u8).collect();
        let au = VideoAu {
            seq: 77,
            keyframe: true,
            pts_ms: 123456,
            width: 1920,
            height: 1080,
            data: data.clone(),
            codec: CODEC_HEVC,
        };
        let pkts = fragment_and_fec(&au, 4);
        // 10 data shards -> groups [0..4], [4..8], [8..10] -> 3 parity shards.
        assert_eq!(pkts.len(), 13);

        let mut reasm = UdpReassembler::new();
        let now = Instant::now();
        let mut recovered_au = None;
        for (i, pkt) in pkts.iter().enumerate() {
            // Drop shard 2 (group 0), shard 5 (group 1), and shard 9 (the shorter last shard in group 2!).
            if i == 2 || i == 5 || i == 9 {
                continue;
            }
            if let Some(done) = reasm.ingest(pkt, now) {
                recovered_au = Some(done);
            }
        }
        let done = recovered_au.expect("FEC should reconstruct AU without any NACK");
        assert_eq!(done.seq, 77);
        assert!(done.keyframe);
        assert_eq!(done.codec, CODEC_HEVC);
        assert_eq!(done.data, data);
        assert_eq!(reasm.fec_recovered(), 3);
        assert!(reasm.collect_nacks(now + Duration::from_millis(50)).is_empty());
    }

    #[test]
    fn udp_multi_shard_loss_triggers_nack_and_recovers() {
        let payload_len = UDP_SHARD_PAYLOAD_MAX * 4;
        let data: Vec<u8> = (0..payload_len).map(|i| (i % 253) as u8).collect();
        let au = VideoAu {
            seq: 9,
            keyframe: false,
            pts_ms: 55,
            width: 1280,
            height: 720,
            data: data.clone(),
            codec: CODEC_H264,
        };
        let pkts = fragment_and_fec(&au, 4);
        assert_eq!(pkts.len(), 5);

        let mut reasm = UdpReassembler::new();
        let t0 = Instant::now();
        // Drop two shards in the same group (beyond single-parity XOR).
        for (i, pkt) in pkts.iter().enumerate() {
            if i == 1 || i == 2 {
                continue;
            }
            assert!(reasm.ingest(pkt, t0).is_none());
        }
        let nacks = reasm.collect_nacks(t0 + Duration::from_millis(12));
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0].0, 9);
        assert_eq!(nacks[0].1, vec![1, 2]);

        // Retransmit shard 1 -> parity immediately recovers shard 2!
        let done = reasm
            .ingest(&pkts[1], t0 + Duration::from_millis(15))
            .expect("retransmit + parity completes AU");
        assert_eq!(done.data, data);
        assert_eq!(reasm.fec_recovered(), 1);
    }

    #[test]
    fn slow_client_queue_overflow_drops_to_next_keyframe() {
        let slot = ClientSlot::new(None);
        let p_frame = Arc::new(VideoAu {
            seq: 1,
            keyframe: false,
            pts_ms: 1,
            width: 16,
            height: 16,
            data: vec![0, 0, 0, 1, 0x41],
            codec: CODEC_H264,
        });
        let idr = Arc::new(VideoAu {
            seq: 2,
            keyframe: true,
            pts_ms: 2,
            width: 16,
            height: 16,
            data: vec![0, 0, 0, 1, 0x65],
            codec: CODEC_H264,
        });
        assert!(!slot.push(&p_frame));
        assert_eq!(slot.queue.lock().unwrap().items.len(), 0);
        assert!(!slot.push(&idr));
        assert_eq!(slot.queue.lock().unwrap().items.len(), 1);
        for _ in 1..MAX_CLIENT_QUEUE {
            assert!(!slot.push(&p_frame));
        }
        assert!(slot.push(&p_frame));
        assert!(slot.queue.lock().unwrap().waiting_for_keyframe);
        assert_eq!(slot.queue.lock().unwrap().items.len(), 0);
        assert!(!slot.push(&p_frame));
        assert!(!slot.push(&idr));
        assert_eq!(slot.queue.lock().unwrap().items.len(), 1);
    }

    #[test]
    fn client_receives_frames_over_udp_fec_and_triggers_keyframe_callback() {
        let kf_count = Arc::new(AtomicU64::new(0));
        let kf_cb = Arc::clone(&kf_count);
        let server = DirectServer::start_with_keyframe_cb(
            0,
            Arc::new(move || {
                kf_cb.fetch_add(1, Ordering::Relaxed);
            }),
            Arc::new(|_| {}),
        )
        .unwrap();
        let port = server.local_port();
        let received = Arc::new(Mutex::new(Vec::<VideoAu>::new()));
        let rec_cb = Arc::clone(&received);
        let client = DirectClient::start(
            "127.0.0.1".to_owned(),
            port,
            Arc::new(move |au| {
                rec_cb.lock().unwrap().push(au);
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while kf_count.load(Ordering::Relaxed) < 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(client.is_connected());
        // Let UDP punch register on server.
        thread::sleep(Duration::from_millis(80));

        // Publish large multi-shard IDR (triggers FEC parity) + delta frame.
        let big_idr: Vec<u8> = (0..(UDP_SHARD_PAYLOAD_MAX * 5 + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        server.publish(VideoAu {
            seq: 1,
            keyframe: false,
            pts_ms: 10,
            width: 1280,
            height: 720,
            data: vec![0, 0, 0, 1, 0x41, 1],
            codec: CODEC_H264,
        });
        server.publish(VideoAu {
            seq: 2,
            keyframe: true,
            pts_ms: 20,
            width: 1280,
            height: 720,
            data: big_idr.clone(),
            codec: CODEC_HEVC,
        });
        server.publish(VideoAu {
            seq: 3,
            keyframe: false,
            pts_ms: 30,
            width: 1280,
            height: 720,
            data: vec![0, 0, 0, 1, 0x41, 3],
            codec: CODEC_HEVC,
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while received.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        {
            let got = received.lock().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(got[0].seq, 2);
            assert!(got[0].keyframe);
            assert_eq!(got[0].codec, CODEC_HEVC);
            assert_eq!(got[0].data, big_idr);
            assert_eq!(got[1].seq, 3);
            assert!(!got[1].keyframe);
            assert_eq!(got[1].codec, CODEC_HEVC);
        }
        assert!(client.is_udp_active(), "expected UDP+FEC path to activate on loopback");
        assert!(server.fec_packets_sent() >= 1);
        assert_eq!(server.active_clients(), 1);
        assert_eq!(server.udp_clients(), 1);

        let before = kf_count.load(Ordering::Relaxed);
        client.request_keyframe();
        let deadline = Instant::now() + Duration::from_secs(2);
        while kf_count.load(Ordering::Relaxed) <= before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(kf_count.load(Ordering::Relaxed) > before);

        client.stop();
        server.stop();
    }

    #[test]
    fn client_tcp_only_fallback_works() {
        let server = DirectServer::start(0, Arc::new(|_| {})).unwrap();
        let port = server.local_port();
        let received = Arc::new(Mutex::new(Vec::<VideoAu>::new()));
        let rec_cb = Arc::clone(&received);
        let client = DirectClient::start_tcp_only(
            "127.0.0.1".to_owned(),
            port,
            Arc::new(AtomicBool::new(false)),
            Arc::new(move |au| {
                rec_cb.lock().unwrap().push(au);
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_connected() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(client.is_connected());
        thread::sleep(Duration::from_millis(50));
        server.publish(VideoAu {
            seq: 1,
            keyframe: true,
            pts_ms: 10,
            width: 640,
            height: 360,
            data: vec![0, 0, 0, 1, 0x65, 9, 8, 7],
            codec: CODEC_H264,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(!client.is_udp_active());
        assert_eq!(received.lock().unwrap()[0].data, vec![0, 0, 0, 1, 0x65, 9, 8, 7]);
        client.stop();
        server.stop();
    }

    #[test]
    fn adaptive_fec_tightens_after_recent_nack() {
        let server = DirectServer::start(0, Arc::new(|_| {})).unwrap();
        let make_au = |seq: u32, keyframe: bool| VideoAu {
            seq,
            keyframe,
            pts_ms: seq as u64 * 16,
            width: 1280,
            height: 720,
            data: vec![0xAB; UDP_SHARD_PAYLOAD_MAX * 8 + 32],
            codec: CODEC_H264,
        };
        let count_fec = |shards: &[Vec<u8>]| -> usize {
            shards
                .iter()
                .filter(|pkt| pkt.len() >= UDP_DATA_HEADER_LEN && (pkt[8] & UDP_FLAG_FEC) != 0)
                .count()
        };
        let idle_kf = count_fec(&server.shared.get_or_build_shards(&make_au(1, true)));
        let idle_delta = count_fec(&server.shared.get_or_build_shards(&make_au(2, false)));
        server.shared.last_nack_ms.store(now_unix_ms(), Ordering::Relaxed);
        let lossy_kf = count_fec(&server.shared.get_or_build_shards(&make_au(3, true)));
        let lossy_delta = count_fec(&server.shared.get_or_build_shards(&make_au(4, false)));
        assert!(
            lossy_kf > idle_kf,
            "expected tighter keyframe FEC under loss: idle={idle_kf} lossy={lossy_kf}"
        );
        assert!(
            lossy_delta > idle_delta,
            "expected tighter delta FEC under loss: idle={idle_delta} lossy={lossy_delta}"
        );
        server.stop();
    }

    #[test]
    fn remote_config_and_live_transport_switch_work() {
        let got_cfg = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let cfg_cb = Arc::clone(&got_cfg);
        let server = DirectServer::start_with_callbacks(
            0,
            Arc::new(|| {}),
            Arc::new(move |val| {
                cfg_cb.lock().unwrap().push(val);
            }),
            Arc::new(|_| {}),
        )
        .unwrap();
        let port = server.local_port();
        let received = Arc::new(Mutex::new(Vec::<VideoAu>::new()));
        let rec_cb = Arc::clone(&received);
        let client = DirectClient::start(
            "127.0.0.1".to_owned(),
            port,
            Arc::new(move |au| {
                rec_cb.lock().unwrap().push(au);
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_connected() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(client.is_connected());
        thread::sleep(Duration::from_millis(100));

        // Send remote config from client -> server.
        client.send_remote_config(serde_json::json!({ "bitrate_kbps": 15000, "fps": 120 }));
        let deadline = Instant::now() + Duration::from_secs(2);
        while got_cfg.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        {
            let cfgs = got_cfg.lock().unwrap();
            assert_eq!(cfgs.len(), 1);
            assert_eq!(cfgs[0]["bitrate_kbps"], 15000);
            assert_eq!(cfgs[0]["fps"], 120);
        }

        // First publish activates UDP on client.
        server.publish(VideoAu {
            seq: 1,
            keyframe: true,
            pts_ms: 10,
            width: 640,
            height: 360,
            data: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
            codec: CODEC_H264,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_udp_active() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(client.is_udp_active());
        assert_eq!(server.udp_clients(), 1);

        // Live switch UDP -> TCP.
        client.set_transport_mode(false);
        assert!(!client.is_udp_active());
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.udp_clients() != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(server.udp_clients(), 0);
        server.publish(VideoAu {
            seq: 2,
            keyframe: false,
            pts_ms: 26,
            width: 640,
            height: 360,
            data: vec![0, 0, 0, 1, 0x41, 4, 5, 6],
            codec: CODEC_H264,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(!client.is_udp_active());
        assert_eq!(received.lock().unwrap().len(), 2);

        client.stop();
        server.stop();
    }

    #[test]
    fn sender_state_syncs_to_existing_and_new_clients() {
        let server = DirectServer::start(0, Arc::new(|_| {})).unwrap();
        let port = server.local_port();
        let c1 = DirectClient::start("127.0.0.1".to_owned(), port, Arc::new(|_| {}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !c1.is_connected() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(c1.is_connected());

        // Broadcast to already-connected client c1.
        let state = serde_json::json!({
            "hostName": "MAY-1",
            "bitrateMbps": 25,
            "codec": "H.264",
            "webcam": true,
            "displays": [{ "id": "D1", "label": "Primary" }]
        });
        server.set_sender_state(&state);
        let deadline = Instant::now() + Duration::from_secs(2);
        while c1.sender_state().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(c1.sender_state().unwrap()["hostName"], "MAY-1");
        assert_eq!(c1.sender_state().unwrap()["bitrateMbps"], 25);

        // Newly connected client c2 receives cached state immediately on connect.
        let c2 = DirectClient::start("127.0.0.1".to_owned(), port, Arc::new(|_| {}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while c2.sender_state().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(c2.sender_state().unwrap()["codec"], "H.264");
        assert_eq!(c2.sender_state().unwrap()["webcam"], true);

        c1.stop();
        c2.stop();
        server.stop();
    }

    #[test]
    fn remote_input_roundtrip_and_delivery() {
        let samples = vec![
            RemoteInputEvent::MouseMoveAbs { x_norm: 12345, y_norm: 54321 },
            RemoteInputEvent::MouseMoveRel { dx: -15, dy: 42 },
            RemoteInputEvent::MouseButton { button: 1, down: true },
            RemoteInputEvent::MouseWheel { delta_y: -120, delta_x: 60 },
            RemoteInputEvent::Key { vk: 0x0D, scan: 0x1C, down: true, extended: false },
            RemoteInputEvent::UnicodeChar { ch: 'Đ' as u16, down: false },
            RemoteInputEvent::KeyCombo { vks: vec![0x12, 0x09] },
        ];
        for ev in &samples {
            let enc = encode_remote_input(ev);
            assert_eq!(decode_remote_input(&enc).as_ref(), Some(ev));
        }
        let parsed = RemoteInputEvent::from_json(&serde_json::json!({
            "kind": "combo",
            "keys": ["win", "d"]
        }));
        assert_eq!(parsed, vec![RemoteInputEvent::KeyCombo { vks: vec![0x5B, b'D' as u16] }]);

        let got = Arc::new(Mutex::new(Vec::<RemoteInputEvent>::new()));
        let got_cb = Arc::clone(&got);
        let server = DirectServer::start_with_full_callbacks(
            0,
            Arc::new(|| {}),
            Arc::new(|_| {}),
            Arc::new(move |ev| {
                got_cb.lock().unwrap().push(ev);
            }),
            Arc::new(|_| {}),
        )
        .unwrap();
        let port = server.local_port();
        let client = DirectClient::start("127.0.0.1".to_owned(), port, Arc::new(|_| {}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_connected() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        client.send_input(&RemoteInputEvent::MouseMoveRel { dx: 10, dy: -4 });
        client.send_input(&RemoteInputEvent::MouseMoveRel { dx: 5, dy: 9 });
        client.send_input(&RemoteInputEvent::KeyCombo { vks: vec![0x12, 0x09] });
        let deadline = Instant::now() + Duration::from_secs(2);
        while got.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        let evs = got.lock().unwrap().clone();
        assert_eq!(evs[0], RemoteInputEvent::MouseMoveRel { dx: 15, dy: 5 });
        assert_eq!(evs[1], RemoteInputEvent::KeyCombo { vks: vec![0x12, 0x09] });
        client.stop();
        server.stop();
    }

    #[test]
    fn direct_stream_port_is_dedicated() {
        assert_eq!(DIRECT_STREAM_PORT, 48300);
    }
}
