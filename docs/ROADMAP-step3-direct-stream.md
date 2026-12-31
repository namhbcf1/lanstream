# LANStream — Nghiên cứu & Kế hoạch Bước 3: thay Sunshine/Moonlight bằng Sender/Receiver Rust tự chủ

> Tài liệu này là kết quả nghiên cứu thực tế trên máy phát triển (LANStream `v2.5.2`, fork Sunshine `v2026.914.233613` tại `target/sun-src`, Moonlight 6.2.0 binary). Mục tiêu: LANStream tự làm chủ toàn bộ đường truyền hình + tiếng, bỏ hoàn toàn phụ thuộc Sunshine (C++) và Moonlight (binary đóng), đồng thời bỏ xác thực chứng chỉ ở cả hai đầu.

## 1. Hiện trạng đo được

| Hạng mục | Hiện trạng | Bằng chứng |
|---|---|---|
| Sender (Máy 1) | `sunshine.exe` fork (37.6 MB) + app Rust ghi `engine.conf`/state | `vendor/streamer/sunshine.exe`, `engine.rs::build_sunshine_config` |
| Fork Sunshine | 8 file sửa, +146 dòng (`live_rate.h` 52 dòng, `nvenc_base.cpp` +25, `video.cpp` +20, `stream.cpp` +40, `rtsp.cpp` +3) | `git diff --stat` trong `target/sun-src` |
| Receiver (Máy 2) | `Moonlight.exe` 6.2.0 binary đóng + tap DLL inject | `vendor/moonlight/Moonlight.exe` 2.86 MB |
| Ghép nối | Moonlight `pair` + Sunshine `/pair` + cert X.509; cert lệch → 409/401 | `engine.rs::auto_pair_if_needed`, `nvhttp.cpp::verify_client_certificate` |
| Kênh phụ đã self-owned | Webcam TCP 48197 (JPEG/WIC), PCM TCP 48210, discovery UDP 48195, pair HTTP 48196, SHM `Audio_v1`/`Video_v1` | `webcam.rs`, `audio_link.rs`, `discovery.rs` |
| Handshake frame | Đã có `DirectMsg`/`DirectFrame`/`DirectSessionPolicy{accept_anyone:true}` | `transport.rs` (commit `fb87995`) |
| Toolchain máy dev | MSVC BuildTools + Windows SDK, `cmake`, `gcc` (msys ucrt64), ninja thiếu, Rust 1.8x, FFmpeg binary chưa có | kiểm tra `Get-Command` |
| Runtime GPU | `nvEncodeAPI64.dll`, `amfrt64.dll`, `mfxplugin64_hw.dll` đều có sẵn trong System32 | kiểm tra System32 |

### Vì sao không thể "sửa" thay vì viết lại
- Moonlight chỉ có binary; phần kiểm chứng chứng chỉ (`cert check`, `/pair`) nằm trong đó và **không có source** trên máy → muốn bỏ xác thực phía nhận thì **bắt buộc** thay bằng client Rust.
- Sunshine có source và sửa được, nhưng để "tự làm chủ mọi thứ" thì cần thay bằng Rust; đây là phạm vi Bước 3.

## 2. Quyết định kiến trúc (ADR rút gọn)

### QĐ-1: Bỏ xác thực chứng chỉ ở cả hai đầu
- Sender: chỉ nhận kết nối TCP trên LAN, không yêu cầu cert; dùng `DirectSessionPolicy { accept_anyone: true, controls_input: false }`.
- Receiver: không kiểm tra cert, chỉ so `host_id` (đã biết qua discovery UDP 48195 + HTTP 48196, hiện có `hostId`).
- Bù lại: chỉ bind trên interface LAN, giới hạn subnet qua settings, không mở ra WAN. Ghi log mỗi session (IP, host_id, thời gian).

### QĐ-2: Kênh truyền
| Phương án | Đánh giá | Quyết định |
|---|---|---|
| Dùng lại GameStream/RTSP-RTP của Sunshine | Giữ tương thích với Moonlight nhưng vẫn cần cert và moon binary | ❌ bỏ |
| Giao thức riêng LANStream trên TCP (đã có `DirectFrame`) | Tự chủ, đơn giản, đã bắt đầu; cần tự thiết kế ACK/NACK/khung | ✅ chọn |
| QUIC (`quinn` có sẵn trong registry) | Không HOL, retransmit/CC sẵn; thêm phức tạp QUIC API nhưng giảm code mạng | 🔶 dùng cho v3 nếu TCP không đạt 240 Hz ổn định |

**Chốt:** v1 dùng TCP + framing riêng + FEC nhẹ; giữ interface `FrameTransport` để v2 thay bằng QUIC mà không đổi code phía encode/decode.

### QĐ-3: Encode video
| Phương án | Đánh giá | Quyết định |
|---|---|---|
| Thuần Rust (`rav1e` AV1) | Chậm, không phù hợp 240 Hz realtime | ❌ |
| `windows-capture` 2.1.0 (DXGI + WGC) | Crate có sẵn trong registry offline; đã trưởng thành | ✅ capture |
| NVENC qua `ffmpeg` (nv-codec-headers / `ffmpeg-next`) | Phải build FFmpeg (đã có msys + cmake); ổn định, có `NV_ENC_PRESET_P1` | ✅ encode chính |
| AMF trực tiếp | Cần header + runtime; đã có `amfrt64.dll` | ✅ fallback khi GPU AMD |
| NVENC API thuần Rust (`nvenc` crate 0.1.0) | Chưa trưởng thành, thiếu tự định nghĩa struct phức tạp | 🔶 thay thế FFmpeg ở v2 |

**Chốt v1:** capture `windows-capture` → NV12 GPU texture → `ffmpeg-next` encoder `h264_nvenc` (fallback `hevc_nvenc`, AMD `h264_amf`, Intel `h264_qsv`) → packet access-unit → `DirectFrame::VideoFrame`.

### QĐ-4: Decode phía nhận
| Phương án | Đánh giá | Quyết định |
|---|---|---|
| Gọi `ffmpeg.exe` subprocess (pipe H.264 → rawvideo) | Không cần build phức tạp, dễ thay | ✅ v1 để hạ tầng chạy thông |
| `ffmpeg-next` in-process + D3D11VA/NVDEC | Giảm latency ~15–30 ms, không spawn mỗi session | ✅ v2 |
| Decoder thuần Rust | Không khả thi với H.264/HEVC realtime | ❌ |

**Chốt:** v1 subprocess (có sẵn ffmpeg.exe đóng gói trong installer ~30 MB), v2 chuyển in-process D3D11VA.

### QĐ-5: Xuất ra "Capture Card ảo" cho Studio
Hiện tap DLL đang chèn vào Moonlight để giấu cửa sổ và copy frame. Khi bỏ Moonlight:
- Dùng lại `crates/vcam` (đã có COM source + `com_server.rs` 124 KB) và `crates/shm` (`ShmVideoWriter`, `ShmAudioWriter`).
- Receiver Rust ghi NV12 trực tiếp vào `Video_v1` SHM + PCM vào `Audio_v1` → **không cần tap DLL, không cần cửa sổ Moonlight**. Thêm biến thể nhỏ `DirectCapture` để vcam64 đọc SHM thay vì đọc Moonlight tap.
- Điều này cũng loại bỏ luôn `LANSTREAM_VCAM_FPS`, `LANSTREAM_CLOAK_WINDOW`, `AntiHooking.dll` và các hook ẩn cửa sổ trong `crates/tap`.

## 3. Kiến trúc đích

```
Máy 1 (LANStream.exe, sender)                Máy 2 (LANStreamReceiver.exe) / TP Farm
┌───────────────────────────────┐            ┌─────────────────────────────┐
│ windows-capture (DXGI)        │            │ TCP client (DirectFrame)    │
│   ↓ NV12 texture              │  TCP 48300 │   ↓                         │
│ ffmpeg-next NVENC             │ ─────────► │ FFmpeg decoder              │
│   ↓ H.264/H.265 AU            │            │   ↓ NV12/YUV420             │
│ DirectFrame::VideoFrame  ─────┼──────────► │ ShmVideoWriter (Video_v1)   │
│ Audio mixer (đã có) ──────────┼─ 48210 ──► │ ShmAudioWriter (Audio_v1)   │
│ Webcam JPEG (đã có) ──────────┼─ 48197 ──► │ Webcam overlay (đã có)      │
│ Discovery UDP 48195 / HTTP    │            │ Discovery/HTTP (đã có)      │
└───────────────────────────────┘            └─────────────────────────────┘
                                                    ↓
                                    vcam64 (Capture Card ảo) → Studio/TP Farm
                                    PCM ring → TP Audio Router
```

- Port mới: **48300** (video), đã nằm trong dải firewall `48198-48210`? → cần thêm luật `48220`/`48300`; kiểm tra `win_native.rs` rule TCP hiện có `48210` → bổ sung cổng.
- Không còn Moonlight/Tap: bỏ `RECEIVER_FEED_TITLE`, cloak, `tap.dll` khỏi đường nhận chính (giữ tap cho backward-compat 2.4.x).

## 4. Lộ trình chi tiết

### Giai đoạn A — Khung kết nối không cert (1–2 tuần)
| # | Việc | Nghiệm thu |
|---|---|---|
| A1 | `direct_server.rs` (sender): listener TCP 48300, `Hello`/`HelloAck`, `Quit`, `Ping`/`Pong`; log session | Receiver client kết nối, nhận `HelloAck`, không lỗi cert |
| A2 | `direct_client.rs` (receiver): socket + reconnect + keepalive; bỏ `auto_pair_if_needed` trong đường mới | Client tự nối lại sau khi mất mạng 3 s |
| A3 | Đưa `DirectFrame` vào `transport.rs` dùng chung; thêm `RequestKeyframe` | Unit test round-trip, chia sẻ code 2 phía |
| A4 | Firewall: thêm cổng 48300 vào rule LANStream TCP | `Test-NetConnection` từ máy 2 = True |

### Giai đoạn B — Video sender Rust (3–5 tuần)
| # | Việc | Nghiệm thu |
|---|---|---|
| B1 | `capture_dxgi.rs`: windows-capture lấy NV12/ BGRA + chuyển NV12 (có demo frame 1080p60) | Chụp 120 frame liên tục không drop trong 10 s |
| B2 | `encoder_ffmpeg.rs`: `ffmpeg-next` + `h264_nvenc` (P1, 2-pass off, cavlc), fallback `hevc_nvenc`/`h264_amf`/`h264_qsv` | Xuất AU có SPS/PPS, keyframe đầu tiên < 100 ms |
| B3 | Đóng gói `VideoFrame` (seq, ts, keyframe flag, SPS/PPS tách riêng) | Receiver decode được sau khi gửi 3 s |
| B4 | Measure: 1080p60 và 1440p60, 30/60/120 Mbps, RSS < 400 MB, CPU < 8% (NVENC) | Báo cáo số đo kèm log |

### Giai đoạn C — Receiver Rust (3–4 tuần)
| # | Việc | Nghiệm thu |
|---|---|---|
| C1 | `direct_receiver.rs`: decode subprocess/in-process → NV12 → `ShmVideoWriter` | Video_v1 có frame mới liên tục (kiểm bằng `ShmVideoReader`) |
| C2 | Tích hợp vào `main.rs` sau cờ `direct_stream` (mặc định bật khi sender ≥ 2.6.0) | P1/P2/P3 đều nhận được khi bật |
| C3 | Bỏ nhu cầu Moonlight trong `start_receiver` (giữ nhánh Moonlight cho bản 2.4.x) | Chạy được trên máy **không có Moonlight cài** |
| C4 | Loss handling: NACK/`RequestKeyframe` khi mất AU; watchdog | Mất 1% gói, hình phục hồi < 300 ms |

### Giai đoạn D — Vận hành & bảo mật (1–2 tuần)
| # | Việc | Nghiệm thu |
|---|---|---|
| D1 | Settings: `direct_stream`, `allowed_subnets`, `max_clients`; UI gọn chỉ bật/tắt | Không mở WAN; log IP client |
| D2 | Telemetry: RTT/bitrate/dropped/FEC mỗi 5 s (`TPHealth` thêm trường) | TP Farm đọc được trạng thái mới |
| D3 | Rollback: cờ tắt `direct_stream` quay lại Sunshine/Moonlight cũ | Chuyển qua lại không mất cấu hình |
| D4 | Tài liệu + CHANGELOG + phát hành `v3.0.0-rc` | Release checklist đầy đủ |

### Giai đoạn E — Thay hoàn toàn & dọn dẹp (2–3 tuần)
| # | Việc | Nghiệm thu |
|---|---|---|
| E1 | So sánh chất lượng/latency với Sunshine 1 tuần trên farm thật | Latency ≤ Sunshine + 10 %, 240 Hz ổn định |
| E2 | Xoá Sunshine/Moonlight/tap khỏi installer, giảm dung lượng (~chục chục MB) | Installer < 20 MB |
| E3 | Migrate TP Farm worker (vẫn `--profile=N --mode=receiver --resume-source`) | `Install-Workers.ps1` không đổi hành vi |

## 5. Rủi ro & giảm thiểu
| Rủi ro | Mức | Giảm thiểu |
|---|---|---|
| Build FFmpeg trên Windows dev phức tạp | Cao | Dùng bản FFmpeg shared (GPL/LGPL) đóng gói sẵn; hoặc gọi subprocess ở v1 |
| NVENC CBR/ABR không khớp fork Sunshine | TB | Chuyển logic `live_rate.h` (52 dòng) sang Rust, tái dùng thuật toán đã tinh chỉnh |
| 240 Hz trên LAN 1 Gbps | TB | Giữ FEC 12–30 %, giảm bitrate động như `LiveRate`; QUIC ở v3 |
| Studio đọc Capture Card ảo bị đổi format | Cao | Giữ nguyên SHM contract `Video_v1`/`Audio_v1` (đã freeze trong tp-contract/legacy.rs) |
| Máy farm cũ còn Moonlight | TB | Giữ nhánh Moonlight 2.5.x song song trong 1–2 bản |
| Mất an toàn khi bỏ cert | TB | Chỉ LAN + subnet allowlist + log; không mở port ra ngoài |

## 6. Tiêu chí nghiệm thu (Definition of Done cho Bước 3)
1. Sender Rust và Receiver Rust kết nối, không cần cert, không cần Moonlight/Sunshine.
2. 1080p60 và 2560×1440@60 ổn định 30 phút, drop ≤ 0,5 %.
3. Video vào `Video_v1`, audio vào `Audio_v1`; Studio + TP Farm chạy không đổi hành vi.
4. Latency glass-to-glass ≤ Sunshine + 10 %.
5. Không còn tiến trình Moonlight/Sunshine trong 3 session P1/P2/P3.
6. Có rollback bằng cờ, không mất config.
7. Tài liệu AGENTS/README/CHANGELOG + release `v3.0.0`.

## 7. Ước lượng
| Giai đoạn | Người | Thời gian |
|---|---|---|
| A. Khung kết nối | 1 dev Rust | 1–2 tuần |
| B. Encode sender | 1 dev Rust + 1 dev C++ ref | 3–5 tuần |
| C. Receiver Rust | 1 dev Rust | 3–4 tuần |
| D. Vận hành/bảo mật | 1 dev | 1–2 tuần |
| E. Thay hoàn toàn | Cả nhóm + test farm | 2–3 tuần |
| **Tổng** | | **~10–16 tuần** (song song hóa còn ~8–10 tuần) |

## 8. Việc làm ngay kế tiếp (đề xuất)
1. Chốt FFmpeg: cho phép tải/đóng gói FFmpeg shared ~LGPL (có kiểm SHA) → gỡ chặn kỹ thuật lớn nhất.
2. Bắt đầu **A1 + A2**: khung TCP có `Hello`/`HelloAck`/`Ping` + client reconnect, chạy được giữa 2 máy thật.
3. **B1**: capture DXGI ra NV12, đo 240 Hz thực tế trước khi làm encoder.

---
*Ghi chú: tài liệu không chứa bí mật; không thay đổi bản cài/worker đang chạy trên farm.*
## 9. Trạng thái triển khai (cập nhật 2026-12-31)

- ✅ **A1/A2/A3**: `direct.rs` DirectServer/DirectClient TCP 48300, không X.509; `transport.rs` DIRECT_STREAM_PORT + DirectFrame; `discovery.rs` quảng bá `directPort`.
- ✅ **B1..B4 (FFmpeg subprocess)**: `direct_encoder.rs` gdigrab → scale 1080p → h264_nvenc p1/ll/cbr 20 Mbps (fallback amf/qsv/libx264) → tách AU Annex-B → publish; đo thật 482 frame/8s ≈ 60 FPS, 4 keyframe.
- ✅ **C1..C2**: `direct_decoder.rs` FFmpeg decode (`-flags low_delay -f h264 -i pipe:0`, NV12) → `ShmVideoWriter::write_nv12_planes` Video_v1; `start_receiver` tự dùng kênh trực tiếp khi `direct_port ≠ 0`; UI hiển thị Đang thu/Dừng (`direct_active`).
- ✅ **Đóng gói**: `fetch-vendor.ps1` tải FFmpeg 8.1 shared (BtbN) vào `vendor/ffmpeg`; `installer.nsi` chép `$INSTDIR\ffmpeg`, thêm firewall TCP 48300; `direct_encoder/decoder` tự tìm `vendor/ffmpeg`.
- ✅ **Kiểm thử E2E (máy dev, 2 tiến trình harness + FFmpeg thật)**: sender direct server + receiver P2 qua discovery nội bộ; receiver TPHealth `video=true, 1920x1080, fps=59.7, connected=true`; không còn Moonlight.
- ⏳ **Còn lại**: test 2 máy thật (Máy 1 chạy bản cài mới), latency/240 Hz tuning, bỏ Sunshine/Moonlight khỏi installer khi ổn định, bump version + release v2.6.0, cập nhật TP Farm `Install-Workers.ps1` dùng kênh trực tiếp.
