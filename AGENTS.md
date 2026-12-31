# LANStream — TP Live Farm development guide

## Source of truth
- Dùng `C:\Users\ADMIN\Desktop\gopduan\docs\` cho kiến trúc, protocol, roadmap và task.
- File này áp dụng cho root repo; `target/**` và third-party source là artifact/vendor, không sửa tài liệu sinh tự động.

## Current role and golden path
LANStream builds two single-role apps from one Cargo package (`src/main.rs` is the shared lib):

- **Sender app (Máy 1): `LANStream.exe`** — shortcut `LANStream.lnk`, installer/updater. Compiled with `--no-default-features --features sender`; only sends (Sunshine/streamer + webcam/audio sender). Webcam and webcam mic are mandatory ON (no off switch; refuses to start without camera/mic). UI is a 380×236 window with one ON/OFF button + status; sender auto-starts on launch; minimize/close hides to system tray (`src/tray.rs`) and keeps sending, tray click restores and tray menu exits safely. The sender checks GitHub Releases on launch and every 6 hours (auto-update must never depend on an env var), shows `Có bản mới vX.Y.Z` + **Cập nhật** in the window, and mirrors it in the tray tooltip and tray menu. No receiver UI, no vcam/Moonlight/recorder/TP Farm mailbox.
- **Receiver worker (Máy 2 / TP Farm): `LANStreamReceiver.exe`** — deployed by TP Farm as `LANStreamReceiver.farm-<hash>.exe`; compiled with `--no-default-features --features receiver`. Only receives (Moonlight + tap + SHM + virtual capture card + PCM ring + recorder + TP Farm mailbox); has per-slot toggles for webcam and webcam mic (reverse control frame on audio TCP 48210 asks sender to include/mute the always-captured webcam mic). No sender screen and no GitHub self-update.
- Profiles P1/P2/P3 (`--profile=1..3`) apply to the receiver worker; sender has no profiles.
- Máy 1: Sunshine/streamer + webcam/audio sender.
- Máy 2: Moonlight receiver + tap + SHM + virtual capture card.
- Audio Máy 1 → Máy 2 qua TCP `48210`, sau đó ghi `Local\\LANStream_VCam_Audio_v1[_p2|_p3]`.
- TP Audio Router đọc SHM và phát PCM localhost `47611–47613` tới tiktokTP.

## Frozen contracts
- Webcam TCP `48197`.
- Discovery UDP `48195`, auto-pair HTTP `48196`.
- Audio SHM header 64 byte, magic `LSA1`, ring stereo `i16` 48 kHz.
- Video/packet/overlay SHM: `Video_v2`, `Packet_v2`, `FrameReady_v1`, `Webcam_Overlay_v1` cùng alias slot.
- Health `%LOCALAPPDATA%\TPHealth\lanN.json`, `netN.json`; chỉ thêm field tương thích, không đổi tên/xóa.
- Không đổi ABI/port/layout nếu chưa có migration task, ADR, compatibility test và rollback.

## Build/test
- Khi kiểm chứng dùng `C:\Users\ADMIN\Desktop\gopduan\tools\Invoke-FarmCargo.ps1`:
  - Sender: `-Project lan -Action check|lib|release`.
  - Receiver: `-Project lan-rx -Action check|release`.
- Target phải nằm dưới `gopduan\baseline\temp-target`; không chạy build làm bẩn target vận hành.
- `cargo test --workspace` (default features = sender + receiver) chạy bộ test chung; không bật single-role để test vì test bao phủ cả hai phía.
- Test module liên quan trước: `crates/shm`, `crates/tap`, `crates/vcam`, `recorder`, `discovery`, `engine`, `profile`.
- Không thử Live/hardware E2E nếu task chưa nêu rõ và chưa có rollback.

## Guardrails
- Không đưa blocking I/O/lock chờ vào realtime video/audio callback.
- Không phục hồi Voicemeeter/VB-Cable, NAS/vault, egui/eframe, hoặc audio render path cũ đã loại bỏ.
- Không dùng AV1 mặc định; giữ `av1_mode=0` và các fallback Intel đã được kiểm chứng.
- Capture Card phải giữ audio Pin 1; không xóa pin để “đơn giản hóa”.
- Không `taskkill` TikTok trong app/installer; không sửa Registry/vendor/DLL ngoài task.
- Mỗi lần chỉ làm một task trong `gopduan/docs/tasks/`, ghi evidence và rollback.
- Farm identity mới dùng `node_id`, `source_id`, `slot_id`, `session_id`; P1/P2/P3 chỉ hiển thị/tương thích.
- Sender build không được tự bật receiver; receiver build không được tự cập nhật bằng installer sender.
