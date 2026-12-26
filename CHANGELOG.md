# Changelog

## v1.9.0 — Multi-profile: 3 phiên LANStream độc lập trên một PC (26/12/2026)

Cho phép chạy **tối đa 3 profile thu (P1/P2/P3) cùng lúc** trên một PC, mỗi profile có cửa sổ, cấu hình, shared memory, virtual camera, âm thanh, thư mục ghi và Moonlight riêng. P1 kế thừa nguyên trạng dữ liệu/CLSID/tên cũ để tương thích ngược.

### Thêm mới
- `src/profile.rs`: profile engine `--profile=1|2|3` (cũng nhận `--profile N`, `--profile=pN`), tối đa cứng 3 slot.
  - P1/legacy giữ `%APPDATA%\LANStream`, tên kernel cũ và mutex cũ; P2/P3 dùng `%APPDATA%\LANStream\profiles\pN` và hậu tố `_p2`/`_p3`.
  - Tiêu đề cửa sổ `LANStream`, `LANStream [P1]`, `LANStream [P2]`, `LANStream [P3]`.
  - `prepare_moonlight_runtime`: P2/P3 tự tạo bản Moonlight portable riêng (~103 MB/profile) trong hồ sơ của mình (không chép `Moonlight.ini`, cache, host list hay log cũ), dùng `portable.dat` + `discord-rpc.dll` đúng bản tap 3-profile.
- **Shared memory theo slot** (`crates/shm`): video `..._Video_v2[_p2|_p3]`, audio `..._Audio_v1[_p2|_p3]`, packet `..._Packet_v2[_p2|_p3]`, event `..._FrameReady_v1[_p2|_p3]`, file chẩn đoán `diag_events_p2/p3.jsonl`. P1 giữ tên legacy.
- **3 virtual camera** trong một DLL (`crates/vcam`): `LANStream Capture Card` (CLSID `...5001/5002`, giữ nguyên), `LANStream Capture P2` (`...5003/5004`), `LANStream Capture P3` (`...5005/5006`); mỗi camera đọc đúng vùng shared memory của slot mình. `DllRegisterServer` đăng ký cả 3 cặp video+audio; `check_vcam_registered` kiểm tra đủ 3 slot.
- **Định tuyến âm thanh 3 profile** (`src/win_native.rs`): áp ma trận Voicemeeter Potato `VAIO -> B1` (mic chung đã khử ồn), `AUX -> B2` (LANStream P1), `VAIO3 -> B3` (LANStream P3); P2 dùng VB-Cable `CABLE Input -> CABLE Output` trực tiếp. Có `apply_profile_voicemeeter_routing()` gọi khi bắt đầu thu, và `--mode=vcam` để đẩy PCM vào shared memory cho router ngoài đọc.
- **Tài nguyên tách theo slot**: P2/P3 không chạy updater, vault, NAS server, đổi tên micro hệ thống, firewall hay Tailscale toàn máy; thư mục ghi `Videos\LANStream\P2|P3`; gửi (sender) chỉ mở ở P1.
- **Launcher**: `LANStream-Multi.bat` (menu 1–3, mở cả 3), `Mo-LANStream-P1.bat`, `Mo-LANStream-P2.bat`, `Mo-LANStream-P3.bat`. Mở trùng một slot sẽ tự thoát bản thứ hai và đưa cửa sổ đang chạy lên trước.
- **Test**: thêm unit test cho profile arg/data dir/mutex, tên kernel theo slot, chẩn đoán theo slot, đăng ký 3 camera, routing âm thanh, probe video/audio tổng hợp cho P2/P3; sửa race test dùng chung `TEST_STATE_LOCK`.

### Sửa lỗi
- Bản cũ dọn mọi tiến trình trong `.runtime` khi khởi động làm P2/P3 tắt runtime của P1 → bản mới giữ riêng từng runtime khi chạy `--profile=...`.
- `LANStream` không còn ghi đè/xóa cấu hình hoặc chẩn đoán của profile khác.

### Ghi chú
- Bản build đa profile cũng được dùng kèm công cụ ngoài `tp-audio-router` (đọc PCM ring LANStream từ shared memory, trộn mic đã khử ồn + tiếng LANStream từng slot, phát PCM cho tiktokTP) — router nằm trong repo `tiktokrust`, không thuộc repo này.
- Kiểm thử: `cargo test --workspace` pass 77 test (49 bin + 11 vcam + 5 tap + 12 shm; 7 ignored là các bài live E2E cần phần cứng/nguồn ngoài).
- Cài đặt: chạy bản cài cũ hoặc `Cai-dat-LANStream-3Profile.bat` (repo tiktokrust) để đăng ký 3 camera dưới HKLM; trên máy test đã đăng ký đủ 3 camera.

## Các phiên bản trước
- v1.7.2 — fix build closure deref & VB-CABLE extraction check
- v1.7.1 — dùng VB-Audio Hi-Fi Cable để TikTok nhận virtual mic
- v1.7.0 — đổi tên mic ảo trên Windows Core Audio
- v1.6.9 — tự cài virtual mic + đổi tên mic thật trong app
- v1.6.8 — giữ cặp VB-MicMay1 qua các lần rescan thiết bị
- v1.6.7 — tắt audio pin Capture Card khi route sang mic ảo riêng
