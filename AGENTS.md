# LANStream — Kiến trúc, Guardrails & Kiểm thử nhanh

Tài liệu này mô tả trạng thái hiện tại của `LANStream` (repo `namhbcf1/lanstream`, v2.0.0 + giao diện GPUI Kit mới) để sửa đúng chỗ, không làm hỏng phần đang chạy ổn định.

> **Đã bị gỡ bỏ (không còn trong mã nguồn):** Kho NAS (tab, NAS server/vault, Replay, `nas-linux/`), Voicemeeter/VB-Cable (mic ảo, `virtual_mic.rs`, `mic_bridge.rs`), giao diện egui/eframe (`theme.rs`). Đừng thêm lại các tính năng này khi chưa được yêu cầu.

---

## 1. Build & môi trường

- Toolchain: Rust stable MSVC (`rustc 1.101+`). GPUI Kit cần MSVC `cl.exe`/`rc.exe`/`fxc.exe` + Windows SDK; nạp môi trường trước khi build:

```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass -Force
. C:\Users\ADMIN\Desktop\tiktokrust\tools\gpui-env.ps1
Set-Location C:\Users\ADMIN\Desktop\lanstream
cargo check --bin LANStream
cargo build --release --bin LANStream
cargo test --bin LANStream            # 37 unit tests chạy + 2 live E2E #[ignore]
```

- `gpui-env.ps1` đặt `CC/CXX/RC/AR/RUSTFLAGS` (link bằng `rust-lld` + junction thư viện SDK). Không truyền `--target` khác; không dùng toolchain GNU.
- Exe: `target\release\LANStream.exe`; cài đặt: `%LOCALAPPDATA%\Programs\LANStream\LANStream.exe` (cùng `vendor\`, `lanstream_vcam64.dll`, `lanstream_tap.dll`).
- Vì `#![windows_subsystem = "windows"]` không có console, chạy thử bằng `Start-Process -PassThru` và kiểm tra file/ảnh chụp.
- **Không** chạy `clean.ps1` khi cần giữ lại binary/screenshot trong `target\`.

### Lệnh test nhanh theo module

| File vừa sửa | Lệnh | Ghi chú |
|---|---|---|
| `crates/shm/src/lib.rs` | `cargo test -p lanstream_shm` | Video SHM v1/v2, FrameReadyEvent, audio ring 65k frame, packet ring 128 MiB, diag JSONL |
| `crates/tap/src/lib.rs` | `cargo test -p lanstream_tap` | Chuyển YUV/P010/YUV444 → NV12, IAT patcher |
| `crates/vcam/src/*.rs` | `cargo test -p lanstream_vcam64` | COM factory, filter Video+Audio, resampler, NV12/YUY2/MJPG/RGB32 |
| `src/recorder.rs` | `cargo test --bin LANStream recorder::tests` | 5 test: đặt tên `LANSTREAM_<dd_mm_yyyy>_<MAY>.mp4`, auto-prune (mới + legacy), ghi local finalize duration, watchdog, silence pad |
| `src/engine.rs` (cấu hình) | `cargo test --bin LANStream sunshine_config` / `moonlight_args` | Tham số Sunshine (WGC/DDX, NVENC P1, `av1_mode = 0`) / Moonlight (HEVC, decoder, audio) |
| `src/fmp4.rs` | `cargo test --bin LANStream fmp4` | SPS 1080p + fMP4 init/fragment + finalize duration |
| `src/discovery.rs` | `cargo test --bin LANStream discovery` | UDP `48195` + HTTP `/auto-pair` `48196`, seed IP, ưu tiên LAN dây |
| `src/transport.rs` | `cargo test --bin LANStream transport` | `TransportMode` serde + parse `ip:port` |
| `src/profile.rs` | `cargo test --bin LANStream profile` | `--profile=1|2|3`, appdata riêng P2/P3, tiêu đề cửa sổ, audio mặc định `vcam` |
| `src/main.rs` (settings) | `cargo test --bin LANStream loaded_settings` / `legacy_nasvault` | Migration âm thanh `vcam`, HEVC + GPU, bỏ mode `nasvault`/khóa NAS cũ |
| `src/updater.rs` | `cargo test --bin LANStream updater` | SHA-256, semver, `latest.json`, xác minh MZ/SHA, script `/D=` |
| `src/win_native.rs` | `cargo test --bin LANStream win_native` | Struct sizes, URL guard, disk space, newest MP4 (`LANSTREAM_*` + legacy) |
| `src/ui_gpui.rs` / `src/main.rs` | `cargo check --bin LANStream` + build release + chạy thử + chụp cửa sổ | UI GPUI Kit; xem mục CLI bên dưới |

- Bài live E2E còn lại trong `src/engine.rs` (`#[ignore]`): `live_e2e_sunshine_and_moonlight_autopair`, `live_e2e_wireless_capture_card_dshow` — chỉ chạy khi sửa trực tiếp luồng Sunshine/Moonlight hoặc DirectShow.
- Worker log Cloudflare nằm ở `cloud-logs-worker/src/worker.js` (D1 `lanstream-logs-db`, endpoint `https://lanstream-logs.bangachieu2.workers.dev`); không cần build Rust khi chỉ sửa worker.
- Release/NSIS: chỉ chạy khi thật sự phát hành; push tag `vX.Y.Z` mới kích hoạt GitHub Actions.

### CLI của app

- `--profile=1|2|3` (hoặc `--profile N`, `--profile=pN`): P1 dùng `%APPDATA%\LANStream`, P2/P3 dùng `%APPDATA%\LANStream\profiles\p2|p3` và SHM/mutex/CLSID riêng. Không có `--profile` = slot 0 (legacy, tương đương P1).
- `--mode=sender|receiver` (không còn `--mode=nas`; giá trị `nasvault` cũ trong `settings.json` được đọc thành `receiver`).
- `--smoke-test --status-file=<path>`: sau 3 nhịp (≈300 ms) ghi `LANSTREAM_SMOKE_OK`, thoát.
- `--screenshot-test=<dir>`: chỉ bỏ qua single-instance guard (chụp ảnh bằng công cụ ngoài, ví dụ `PrintWindow`).
- `--send-diag-test --status-file=<path>`: gửi snapshot chẩn đoán. Các cờ cũ `--set-mic-name/--restore-mic-name/--mic-render` được chấp nhận nhưng bỏ qua.

---

## 2. Bản đồ chức năng & guardrails

### 2.1. Giao diện GPUI Kit (`src/ui_gpui.rs`, `src/main.rs`)

- `gpui-kit = "1.1.0"` (kéo theo gpui 0.3 + gpui-component 1.1.0). Không còn `eframe/egui` trong `Cargo.toml`.
- `main.rs` là controller: `LanStreamApp` (engine, scanner, recorder, telemetry, updater), `tick()` gom `UiEvent` mỗi 100 ms, `view_model()` chụp `ViewModel` (clone dữ liệu thuần), `apply_action(UiAction)` thực thi thao tác người dùng. `ui_gpui.rs` chỉ vẽ và gửi `UiAction`.
- Cửa sổ 1160×760 (min 1020×690), nền tối `#0A0D13`, accent xanh `#4C8DFF` (đặt qua `Theme::tokens` để Button primary/Switch dùng accent), font Segoe UI / Consolas, tiếng Việt ít chữ.
- Header: logo + `LANStream` + `v2.0.0`, tab **Gửi** / **Nhận** (không còn tab NAS), trạng thái + chấm màu, nút copy IP, badge profile **P1/P2/P3**.
- Tab **Nhận**: thẻ **Nguồn** (danh sách Máy 1, nhập IP + **Kết nối**, **Quét mạng**), thẻ trạng thái (**Bắt đầu**/**Dừng**, **Ghi MP4**: switch **Tự lưu**, **Ghi ngay**/**Dừng lưu**, dòng file·dung lượng·thời gian, dòng **Lưu tại** + nút **Đổi thư mục**, **Mở thư mục**), thẻ **Cài đặt** (900p/1080p, bitrate ±, âm thanh cố định `Card ảo · PCM ring`, H.264/H.265/Tự động, CPU/GPU, switch Capture Card ảo), thẻ **Thiết bị** (Capture Card, Tín hiệu, tên thiết bị).
- Tab **Gửi**: trạng thái, **Bắt đầu gửi/Dừng gửi**, 4 ô thông số (màn hình gốc, GPU, chế độ gửi, mạng LAN), hướng dẫn 3 bước, chọn màn hình gửi (khi >1 màn hình), **Tự phát khi mở ứng dụng**.
- Nhật ký: footer luôn hiện dòng log mới nhất; nút **Nhật ký** mở panel 9 dòng cuối. Notice bar hiện lỗi, cảnh báo host, bản cập nhật, tường lửa chưa mở.
- Các control dùng component gpui-kit: `Button`, `Switch`, `Input` (IP, đường dẫn lưu), `InputState`, theme tokens. Chụp cửa sổ bằng `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT=2)` (CopyFromScreen dễ dính cửa sổ khác đang che).
- Không dùng lại `theme.rs`/egui; nếu cần đổi màu/sửa layout chỉ sửa `ui_gpui.rs`.

### 2.2. Máy 1 phát tín hiệu (`src/engine.rs`, `src/discovery.rs`, `src/transport.rs`)

- Tab **Gửi** khởi chạy `vendor\streamer\sunshine.exe` trong `JobGuard` (`CREATE_NO_WINDOW`), cấu hình zero-auth trong `%APPDATA%\LANStream\sender-engine`; mở `SenderHub` UDP `48195` + HTTP `/auto-pair` `48196`; `auto_pair_if_needed` + `prune_stale_moonlight_hosts_in_file` (chờ Moonlight pair thoát tối đa 12 s trước khi `list`).
- Tham số: `DEFAULT_SUNSHINE_PORT = 47989`, fallback `48189`, RTSP `48010`, Video UDP `47998`, Control UDP `47999`, Audio UDP `48000`, `LAN_PACKET_SIZE = 1392`.
- `capture`: `wgc` (build ≥ 22621) hoặc `ddx`, giữ tần số quét gốc, tắt Display Device virtualization; `nvenc_preset = 1` (0% CUDA), `nvenc_twopass/spatial_aq = disabled`, `nvenc_realtime_hags/latency_over_power/h264_cavlc = enabled`; `lan_encryption_mode = 0`, `wan_encryption_mode = 0`, `fec_percentage = 10`, `min_threads = 4`, `view_only` (chuột/bàn phím/tay cầm tắt).
- **Bắt buộc giữ `av1_mode = 0` cho mọi GPU** trong `build_sunshine_config` (nếu không Intel Iris Xe treo 12–25 s dò `av1_qsv`). Giữ deadline `/api/apps` ≥ 55 s trong `SenderSession::start`.
- P2/P3 chỉ thu, không gửi; Tailscale LAN access chỉ áp dụng slot không scoped.

### 2.3. Thu hình: Moonlight + tap + SHM (`src/engine.rs`, `crates/tap`, `crates/shm`)

- `ReceiverSession::start` dùng `vendor\moonlight\Moonlight.exe` (P2/P3 có bản portable riêng qua `prepare_moonlight_runtime`), `lanstream_tap.dll` chèn như `discord-rpc.dll`.
- Tap (`crates/tap/src/lib.rs`): móc `avcodec_send_packet` → packet ring (`Local\LANStream_VCam_Packet_v2`, 128 MiB, `LSPK`); `avcodec_receive_frame` → NV12/P010LE/… → `Video_v2` 8 slot + `FrameReadyEvent`; `SDL_OpenAudioDevice`/`SDL_QueueAudio` → `Audio_v1` 48 kHz stereo ring 65 536 frame; ẩn cửa sổ Moonlight (`LANSTREAM_CLOAK_WINDOW`, `LANSTREAM_VCAM_MODE=1`).
- **Không gọi `LoadLibrary` trong `DllMain`.** Giữ nhánh `AV_PIX_FMT_YUVJ420P` trong `process_software_avframe` (nếu rơi xuống `av_hwframe_transfer_data` sẽ `rc=-22`). Giữ mặc định CPU decode an toàn cho máy chỉ có Intel iGPU + `--no-vsync --no-frame-pacing`.
- `build_moonlight_stream_args`: `--audio-on-host`, `--no-mute-on-focus-loss`, `--no-vsync`, `--no-frame-pacing`, `--packet-size 1392`, `--capture-system-keys never`, `--no-quit-after`, `--keep-awake`, `--video-codec <H.264|HEVC|AV1|auto>` (mặc định app: **HEVC**), `--video-decoder <hardware|software>` (mặc định app: **hardware**, trừ máy chỉ có Intel iGPU).
- Âm thanh luôn đi đường **`vcam`**: Moonlight bị mute loa cục bộ (`LANSTREAM_MUTE_LOCAL_SPEAKERS=1`), PCM vào ring SHM, Capture Card ảo (hoặc TP Audio Router đọc PCM ring) phát ra. `engine::resolve_audio_selection` luôn trả `"vcam"`; không còn chọn thiết bị render/Voicemeeter/VB-Cable.

### 2.4. Capture Card ảo DirectShow 64-bit (`crates/vcam`)

- `CLSID_LANSTREAM_VIDEO {B842F6E1-9D31-4E5C-A7F0-19C8E3405001}`: friendly name `LANStream Capture Card`, 2 pin capture:
  - Pin 0 (Video): chỉ `NV12` @ 60 FPS (1600×900 mặc định, 1920×1080 tuỳ chọn), `IAMStreamConfig`, `IAMVideoProcAmp`, `IKsPropertySet`, `cBuffers = 2`.
  - Pin 1 (Audio): PCM 16-bit 44.1/48 kHz, 1/2 kênh, `IAMStreamConfig`, `IAMBufferNegotiation`.
- `CLSID_LANSTREAM_AUDIO {B842F6E1-9D31-4E5C-A7F0-19C8E3405002}`: filter âm thanh độc lập.
- Vòng video đọc zero-copy từ SHM, giữ khung cuối tối đa 8 s khi mất kết nối; vòng audio dùng `AudioSmoothState` (~20 ms đệm, prime 15 ms) + resample 44.1/48 kHz, adaptive 47 904..48 096 Hz.
- **Không bao giờ xoá Pin 1 (Audio)** trên `CLSID_LANSTREAM_VIDEO` (OBS/TikTok cần để chọn audio capture). **Không `taskkill`** tiến trình TikTok trong app/installer; `installer.nsi` xoay tên `.old`..`.old4` cho DLL.
- Tên thiết bị theo slot: `LANStream Capture Card` (P1), `LANStream Capture P2`, `LANStream Capture P3`.

### 2.5. Ghi hình MP4 cục bộ (`src/recorder.rs`, `src/fmp4.rs`, `src/aac_mft.rs`)

- `RecorderSession` đọc bitstream H.264/HEVC Annex-B từ packet SHM, mã hoá AAC-LC 48 kHz/192 kbps bằng Media Foundation (`AacEncoder`, `src/aac_mft.rs`, fallback ghi không tiếng nếu MFT lỗi), đóng gói fMP4 phân mảnh ~1 s (`FMP4_TARGET_FRAG_DUR_90K = 90_000`, tối đa 64 frame/frag), chốt file bằng `finalize_fmp4_file` (vá `moov/mvhd/tkhd/mdhd`).
- Luồng mux (SHM → `WriterCmd`) và luồng writer (file sink) tách nhau; `MAX_WRITER_QUEUE_BYTES`/Spool/NAS đã bị xoá — chỉ còn ghi trực tiếp ra tệp. Lỗi ghi được ghi vào `last_error`/log, frame rơi tăng `dropped_frames`.
- `RecordTarget::LocalOrSmb { folder, smb_user, smb_pass }`: thư mục local (mặc định `%USERPROFILE%\Videos\LANStream[\P2|P3]`) hoặc đường dẫn SMB `\\server\share` nhập tay; `connect_smb_share_if_needed` chỉ gọi khi cần. Không còn đích NAS/LSNAS.
- Chia đoạn: `split_bytes` (mặc định 4 GiB; 0 = không chia theo dung lượng) và FAT32 3.8 GB khi đích là UNC; `split_minutes` mặc định 0; chia tại keyframe, giữ nguyên tham số codec/độ phân giải → đoạn mới.
- Auto-prune: `prune_vault_dir(dir, min_free_bytes, protected)` chỉ xoá tệp khớp `is_lanstream_mp4_name` (nhận cả `LANSTREAM_*` mới và legacy `LANStream_*`), không đụng file khác; hiện `min_free_bytes` truyền 0 nên không tự xoá trong luồng thường.
- **Tên tệp ghi hình:** `LANSTREAM_<dd_mm_yyyy>_<MAY>.mp4` (phần 1, không có `_p0001`), các phần xoay vòng thêm `_p0002`, `_p0003`… Ví dụ `LANSTREAM_27_12_2026_MAY1.mp4`, `LANSTREAM_27_12_2026_MAY1_p0002.mp4`.
  - `<dd_mm_yyyy>` = ngày local (`recorder::local_date_dd_mm_yyyy`).
  - `<MAY>` = định danh máy nguồn (`recorder::sanitize_machine_label`): chữ/số ASCII in hoa, gộp dấu tiếng Việt về ASCII (đ→D, á→A, ư→U…), tối đa 24 ký tự; rỗng → `MAY1`.
  - `main::start_recorder` dùng `host_name` Máy 1 quảng bá (host đang chọn), fallback tên máy local nếu chưa có host; `session_id = recorder::recording_session_prefix(&host_label)` (dạng `27_12_2026_MAY1`); `RecorderOpts.host_label` vẫn là tên gốc để log.
  - `make_session_segment_filename(session_id, part)`: chuẩn hoá `session_id` (in hoa, chỉ giữ `A-Z0-9_-`, tối đa 64), rỗng → `LANSTREAM_<date>_MAY1`; part ≤ 1 → `.mp4`, part > 1 → `_p{part:04}.mp4`.
  - `unique_dest_path` chống trùng trong cùng thư mục: nếu tệp đã tồn tại thì thêm `_1`, `_2`… trước `.mp4` (vẫn khớp mẫu prune).
  - `win_native::newest_lanstream_mp4_in_dir` nhận cả hai tiền tố để nút **Mở thư mục** chọn đúng tệp mới nhất.
- UI **Ghi MP4 → Lưu tại … [Đổi thư mục]** đổi `settings.record_path` qua hộp thoại thư mục; recorder dùng đường dẫn mới ở lần bắt đầu kế tiếp; **Mở thư mục** mở đúng `record_path` đó (chọn tệp mới nhất nếu có). Nút bị vô hiệu khi đang ghi/đang chốt.
- **Không bao giờ xoá tệp `.mp4` của người dùng** ngoài cơ chế prune có kiểm soát tên; test chỉ dùng thư mục tạm.
- `RecorderLiveStatus`: `recording, waiting_stream, active_file, bytes_written, segments_saved, elapsed_secs, video_frames, width, height, codec_label, last_saved_file, last_saved_bytes, last_error, last_close_reason, finalizing, dropped_frames`.
- Test: `recorder::tests` gồm `recording_filenames_follow_lanstream_date_machine_scheme` (mẫu cố định `27_12_2026_MAY1`, part 1/2/10, gộp dấu, fallback, prune cả hai tiền tố, chống trùng `_1`), `auto_prune_removes_only_oldest_lanstream_mp4_files`, `local_recorder_finalizes_duration_metadata_and_uses_session_names` (60 frame → 1000 ms), `source_gap_watchdog…`, `silence_pad…`.

### 2.6. Cấu hình & profile (`src/main.rs`, `src/profile.rs`)

- `%APPDATA%\LANStream\settings.json` (slot 0/1), `profiles\p2|p3\settings.json` (P2/P3). Khóa cũ không còn trong struct sẽ bị bỏ qua khi đọc và biến mất khi lưu lại (serde mặc định).
- `AppSettings` hiện tại: `mode, host_id, output_name, resolution, fps, bitrate_mbps, video_codec, gpu_hardware_decode, migrated_hevc_gpu_default, migrated_sw_decode_igpu, audio_device, mic_gain_pct, mic_muted, mic_display_name, migrated_mic_mode, manual_ip, last_sender_ip, auto_start_sender, virtual_capture_card, transport_mode, auto_record_fhd, record_path, record_smb_user, record_smb_pass, record_split_bytes, migrated_900p60_default, migrated_70mbps_default, migrated_60mbps_default`.
- **Mặc định:** `resolution 1600x900`, `fps 60`, `bitrate 60 Mbps`, `video_codec HEVC`, `gpu_hardware_decode = !intel_only`, `audio_device "vcam"`, `virtual_capture_card true`, `auto_record_fhd true`, `mode` = Sender nếu có NVIDIA ngược lại Receiver.
- **Migration:**
  - `audio_device` mọi giá trị khác `"vcam"` (kể cả `mic_auto`, `CABLE Input…`, `Voicemeeter…`, `default`) → `"vcam"`.
  - `mic_gain_pct = 100`, `mic_muted = false`, `migrated_mic_mode = true` (trường mic chỉ còn để tương thích JSON).
  - `migrated_hevc_gpu_default`: một lần đổi `video_codec → HEVC`, `gpu_hardware_decode → !intel_igpu_only` (máy chỉ Intel iGPU giữ CPU decode); sau đó tôn trọng lựa chọn người dùng. `migrated_sw_decode_igpu`: lần đầu trên máy Intel-only hạ GPU decode về CPU nếu chưa có cờ.
  - `TabMode` deserialize tùy biến: `"sender"` → Sender, mọi giá trị khác (`"receiver"`, `"nasvault"` cũ) → Receiver.
  - `mode_override` từ CLI thắng cấu hình đã lưu.
- P2/P3 (`profile::is_scoped`, slot ≥ 2): appdata/SHM/mutex/CLSID/Moonlight portable riêng, thư mục ghi `…\LANStream\P2|P3`, không chạy updater/Tailscale. `profile::default_audio_device(slot)` luôn trả `"vcam"`.
- `resolve_dir`/`default_record_path`: `%USERPROFILE%\Videos\LANStream` (+`\P2|P3`).

### 2.7. Auto-update & telemetry (`src/updater.rs`, `src/telemetry.rs`, `cloud-logs-worker/`)

- Updater: kiểm tra GitHub Releases `namhbcf1/lanstream` (`latest.json`), xác minh `MZ` + SHA-256, chạy installer `/S` với `/D=<dir>` không ngoặc kép; UI hiện notice **Có bản mới vX** + nút **Cập nhật**; khi áp dụng sẽ dừng recorder/receiver/sender rồi thoát app.
- Telemetry: `TelemetryClient::start` gom heartbeat + JSONL đa tiến trình `%TEMP%\LANStream\diag_events.jsonl` + log TikTok (`MediaSDK_Server 0x887A0005`), đẩy lên `https://lanstream-logs.bangachieu2.workers.dev/api/ingest`. Các nút thủ công "Lỗi Online/Gửi lỗi" đã bỏ khỏi UI; `--send-diag-test` vẫn dùng `send_snapshot_sync`.
- Worker: D1 `lanstream-logs-db`, unique index `uq_diag_logs_event` + `INSERT OR IGNORE`; endpoint `/api/logs`, `/api/clear`, `/api/health`.

### 2.8. Còn sót lại có chủ đích (dormant, không gọi từ app)

- `src/win_native.rs`: các helper phân loại/đặt tên endpoint liên quan VB-Cable/Voicemeeter (`is_voicemeeter_aux_render`, `virtual_cable_mic_name`, `pick_preferred_dedicated_mic_cable`, `pick_preferred_vb_cable`, `rename_paired_mic_for_render`, …) và `notify_explorer_dir_updated` chỉ còn được test dùng; không có lời gọi `VoicemeeterRemote64.dll`/`VBVMR_*` nào trong mã (đã xoá hẳn). Không thêm lại vào UI/luồng thu.
- `src/telemetry.rs`: không còn `flush_now`/trang log trình duyệt; chỉ còn ingest tự động + `send_snapshot_sync` cho CLI.

---

## 3. Lỗi lịch sử đã sửa (không tái phạm)

1. **`TapHwFrameTransferFailed (rc=-22 fmt=12)`:** `AV_PIX_FMT_YUVJ420P` phải nằm trong nhánh phần mềm `process_software_avframe`.
2. **`0x887A0005` / treo `MediaSDK_Server` trên Intel Iris Xe:** giữ `av1_mode = 0`, `--no-vsync --no-frame-pacing`, fallback CPU decode cho máy chỉ có Intel iGPU; không bật AV1/HEVC ép buộc ngoài mặc định đã kiểm chứng.
3. **Trùng log trên trang lỗi:** unique index + `INSERT OR IGNORE` + lọc theo phiên bản ở worker.
4. **Tên tệp ghi hình:** luôn `LANSTREAM_<dd_mm_yyyy>_<MAY>[_pNNNN].mp4`; chấp nhận cả tên legacy khi prune/chọn tệp mới nhất. File ghi trùng tên trong cùng ngày được `unique_dest_path` thêm `_1`, `_2`…

## 4. Quy trình sửa nhanh

1. Xác định module; chạy test mục tiêu ở bảng trên (không chạy toàn bộ E2E).
2. Sửa tối thiểu, giữ guardrail ở mục 2; `cargo check --bin LANStream` phải sạch cảnh báo.
3. Với UI/recorder: build release, copy sang `%LOCALAPPDATA%\Programs\LANStream\LANStream.exe` khi app đã đóng (backup bản cũ), chạy thử `--smoke-test`, chụp cửa sổ vào scratch và kiểm tra lại cấu hình `settings.json` của P1/P2/P3.
4. Không commit/push/tag khi chưa được yêu cầu; không bump version tùy tiện.
