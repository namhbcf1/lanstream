# LANStream

> **Phân tách app (mới):** từ bản này repo build 2 app riêng từ cùng mã nguồn:
> - **`LANStream.exe` — app Gửi (Máy 1):** vẫn là shortcut `LANStream.lnk`/installer công khai, **chỉ phát** (Sunshine/streamer + webcam/audio gửi). Webcam và tiếng webcam là **bắt buộc bật** (không có công tắc tắt). Giao diện chỉ còn **một nút BẬT/TẮT** + trạng thái ngắn; mở app là **tự bật gửi**; thu nhỏ/đóng cửa sổ sẽ **ẩn xuống khay hệ thống** (click icon khay để mở lại, chuột phải để Hiện/Thoát) và phiên gửi vẫn chạy. App tự kiểm tra bản mới khi mở và mỗi 6 giờ: hiện `Có bản mới vX.Y.Z` + nút **Cập nhật** trong cửa sổ, đồng thời báo ở tooltip và menu chuột phải của icon khay. Không còn tab Nhận, không đụng Capture Card ảo/Moonlight/ghi MP4.
> - **`LANStreamReceiver.exe` — worker Nhận (Máy 2 / TP Live Farm):** chỉ nhận (Moonlight + tap + SHM + Capture Card ảo + PCM ring + ghi MP4 + mailbox TP Farm), hỗ trợ P1/P2/P3. Có công tắc riêng **Bật webcam** và **Bật tiếng webcam** trong thẻ Webcam (gửi yêu cầu bật/tắt tiếng webcam về Máy 1 qua kênh điều khiển trên kết nối âm thanh). TP Farm cài thành `LANStreamReceiver.farm-<hash>.exe`; không tự cập nhật bằng installer của app Gửi.
>
> Build: `cargo build --release --locked --no-default-features --features sender --bin LANStream` (app Gửi) và `cargo build --release --locked --no-default-features --features receiver --bin LANStreamReceiver` (worker Nhận). `cargo test --workspace` vẫn chạy bộ test đầy đủ (default features = sender + receiver).

Cầu nối truyền hình ảnh & âm thanh Dual-PC qua mạng LAN biến toàn bộ màn hình Máy 1 thành một thiết bị **Capture Card không dây (`LANStream Capture Card`)** ngay trên Máy 2, không cần dây HDMI Capture Card vật lý và giữ nguyên `420Hz / 900 FPS` trên PC Gaming.

## Mô hình sử dụng Dual-PC (Wireless Capture Card)

- **Máy 1: Phát Tín Hiệu (PC Gaming 420Hz / 900 FPS)**
  - Mở tab **Máy 1: Phát Tín Hiệu** và bấm **Bật Phát Tín Hiệu**.
  - Tự động giữ nguyên tần số quét màn hình gốc (không ép màn ảo), mã hóa phần cứng **NVENC P1 (0% CUDA)** kết hợp **WGC / DDX** để không ảnh hưởng FPS game.
  - Âm thanh Máy 1 giữ nguyên **0ms (Song song)**, đồng thời truyền sang Máy 2 qua LAN.

- **Máy 2: Capture Card Không Dây (PC Stream -> OBS / TikTok LIVE Studio)**
  - Mở tab **Nhận**, LANStream tự quét máy phát trong mạng LAN (hoặc nhập tay IP Máy 1 rồi bấm **Kết nối**).
  - Chọn độ phân giải (`1600x900` / `1920x1080` @ 60 FPS), bitrate **10–500 Mbps** (mặc định 60 Mbps), chuẩn nén (`H.264` / **`HEVC (H.265)` mặc định** / Tự động), giải mã (**GPU mặc định** / CPU) và chế độ **Capture Card ảo**.
  - Tối ưu độ trễ siêu thấp (`v1.4.1`): tắt `--no-vsync` / `--no-frame-pacing` khi chạy Capture Card Ảo, hạ `fec_percentage = 10`, đồng bộ khung hình qua Win32 `FrameReadyEvent` (`<0.3 ms` SHM -> DirectShow), SIMD `1:1 YUY2`, đệm âm thanh thích ứng `20 ms`, vòng đệm SHM `8` khe (`128 MiB` packet ring), tự nâng `SO_RCVBUF` UDP lên `16 MiB` và khóa tiến trình P-core (`EcoQoS` off).
  - Bấm **Bắt đầu**: máy thu giải mã **GPU phần cứng** (mặc định; máy chỉ có Intel iGPU tự dùng CPU đa luồng cho an toàn), đẩy khung hình (`NV12` @ 60 FPS) và âm thanh (`44.1 / 48 kHz PCM`) trực tiếp vào driver ảo DirectShow.
  - Trong **OBS Studio** (`Video Capture Device`) hoặc **TikTok LIVE Studio** (`Add source -> Capture card`):
    - **Video device**: chọn **`LANStream Capture Card`**.
    - **Audio capture**: tự động khớp **`LANStream Capture Card`** (giống Capture Card cắm dây UVC).
  - **Ghi lưu tự động FHD không giới hạn (`0%` nén lại, Crash-proof `fMP4` phân mảnh mịn `250 ms`)**: bật **Tự lưu** trong thẻ **Ghi MP4** để tự ghi mỗi phiên thu. Thư mục lưu hiển thị ngay trong thẻ (**Lưu tại**) và đổi được bằng nút **Đổi thư mục** (hộp thoại chọn thư mục của Windows, lưu vào `settings.json`). Nếu Máy 1 ngắt hoặc bấm **Dừng**, file `.mp4` tự động chốt hoàn chỉnh.
  - **Tên tệp ghi hình:** `LANSTREAM_<ngày_tháng_năm>_<MÁY>.mp4`, ví dụ `LANSTREAM_27_12_2026_MAY1.mp4` (phần 1 không có `_p0001`); các phần xoay vòng thêm `_p0002`, `_p0003`… `<MÁY>` lấy từ tên Máy 1 đang phát (in hoa, bỏ dấu, chỉ chữ/số; không có thì dùng `MAY1`/tên máy). Ghi trùng tên trong cùng ngày sẽ thêm `_1`, `_2`… chứ không ghi đè. File cũ `LANStream_*.mp4` vẫn được nhận diện khi tự dọn/chọn tệp mới nhất.
  - Giao diện mới dùng **GPUI Kit** (một cửa sổ duy nhất, nền tối, ít chữ): tab **Gửi** / **Nhận**, cài đặt gọn trong thẻ **Cài đặt**, nhật ký thu gọn ở chân cửa sổ.
  - Mặc định mới: **HEVC (H.265)** + **giải mã GPU** (máy chỉ có Intel iGPU tự fallback CPU); âm thanh luôn đi qua **Capture Card ảo · PCM ring** (không cần Voicemeeter/VB-Cable).

- **Kho NAS đã bị gỡ bỏ hoàn toàn (v2.0.0)**: không còn tab **Kho NAS**, NAS server/vault/Replay/Spool/NAS TCP client, thư mục `nas-linux/`; video được ghi trực tiếp vào thư mục local (hoặc SMB `\\server\share` nhập tay) bạn chọn. Voicemeeter/VB-Cable cũng đã bị xoá khỏi mã nguồn.

## Kiến trúc Zero-Auth / Zero-Password

- Không yêu cầu tài khoản, mật khẩu hay đăng nhập Web UI Sunshine thủ công.
- Tự động khám phá máy phát qua UDP cổng `48195` (`lanstream-v1`) và ghép cặp LAN tự động qua HTTP cục bộ cổng `48196`.
- Tắt mã hóa truyền tải trong mạng LAN (`lan_encryption_mode = 0`) và chỉ cho phép chế độ xem (`view_only`) để tối ưu độ trễ và băng thông.

## Cập nhật trực tuyến qua GitHub Releases

- Mọi bản phát hành tag `v*` của repository `namhbcf1/lanstream` được GitHub Actions build tự động và phát hành kèm:
  - Bộ cài `LANStream-Setup-<version>.exe`
  - Tệp manifest `latest.json` chứa `version`, `tag`, `url`, `sha256` và `size` để kiểm tra và cập nhật trực tuyến.

## Multi-profile: 3 phiên thu độc lập trên một PC (v1.9.0, UI GPUI v2.0.0)

LANStream hỗ trợ chạy **tối đa 3 profile thu (P1/P2/P3) cùng lúc**, mỗi profile là một tiến trình/cửa sổ riêng với dữ liệu, shared memory, virtual camera, âm thanh, thư mục ghi và Moonlight riêng:

| Hạng mục | P1 (legacy) | P2 | P3 |
|---|---|---|---|
| Cửa sổ | `LANStream` / `LANStream [P1]` | `LANStream [P2]` | `LANStream [P3]` |
| Dữ liệu/cấu hình | `%APPDATA%\LANStream` | `%APPDATA%\LANStream\profiles\p2` | `%APPDATA%\LANStream\profiles\p3` |
| Virtual camera | `LANStream Capture Card` | `LANStream Capture P2` | `LANStream Capture P3` |
| Video/audio shared memory | tên gốc `..._Video_v2`, `..._Audio_v1`, `..._Packet_v2` | hậu tố `_p2` | hậu tố `_p3` |
| Thư mục ghi | `Videos\LANStream` | `Videos\LANStream\P2` | `Videos\LANStream\P3` |
| Moonlight | dùng chung `vendor\moonlight` | bản portable riêng ~103 MB trong hồ sơ P2 | bản portable riêng trong hồ sơ P3 |

- Mở nhanh: `LANStream-Multi.bat` (menu chọn 1/2/3/cả 3) hoặc `Mo-LANStream-P1.bat` … `Mo-LANStream-P3.bat`. Cờ CLI: `LANStream.exe --profile=1|2|3 --mode=receiver`.
- Không mở trùng một slot: bản thứ hai tự thoát và đưa cửa sổ đang chạy lên trước.
- P1 giữ nguyên CLSID/tên camera cũ để tương thích cấu hình đã có; P2/P3 dùng CLSID riêng `{B842F6E1-9D31-4E5C-A7F0-19C8E3405003/5004}` và `...5005/5006`. Chạy `regsvr32 /s lanstream_vcam64.dll` (quyền Admin) hoặc script `Cai-dat-LANStream-3Profile.bat` để đăng ký đủ 3 camera dưới HKLM.
- P2/P3 chỉ dùng để thu hình: không chạy updater hay Tailscale; nút gửi chỉ hoạt động ở P1.
- Có thể chạy cùng `tp-audio-router` (repo tiktokrust) để đọc trực tiếp PCM ring shared memory của LANStream và phát PCM cho 3 phiên tiktokTP mà không cần Voicemeeter/VB-Cable; khi đó đặt đầu ra âm thanh LANStream là **Capture Card Ảo (Tắt loa Máy 2)**.
- Chi tiết triển khai/kiểm chứng: xem `CHANGELOG.md` mục v2.0.0 và v1.9.0.

## Build & kiểm thử cục bộ

Yêu cầu: Windows, Rust toolchain (`cargo`), PowerShell và NSIS (`makensis.exe`, tùy chọn khi đóng gói bộ cài).

1. Tải sẵn binary `vendor\moonlight` và `vendor\streamer` (tự bỏ qua nếu đã tồn tại, thêm `-Force` để tải lại):
   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\fetch-vendor.ps1
   ```
2. Chạy toàn bộ unit test trong workspace:
   ```powershell
   cargo test --workspace
   ```
3. Build release:
   ```powershell
   cargo build --release --locked --no-default-features --features sender --bin LANStream
   cargo build --release --locked --no-default-features --features receiver --bin LANStreamReceiver
   # Kèm DLL cho worker Nhận (vcam/tap) theo build workspace hiện có:
   cargo build --release --workspace
   ```
   (Lưu ý: `cargo build --release --workspace` dùng default features = cả hai vai trò cho mục đích dev; bản phát hành dùng 2 lệnh single-role phía trên.)
4. Đóng gói bộ cài NSIS (tạo thư mục `dist\` trước nếu chưa có):
   ```powershell
   New-Item -ItemType Directory -Force -Path dist | Out-Null
   & "C:\Program Files (x86)\NSIS\makensis.exe" "/DAPP_VERSION=1.4.1" "installer.nsi"
   ```
5. Dọn tệp build/tạm (`target\`, tệp `.tmp`/`.log`/`.part` và cache cấu hình Moonlight tạm) mà vẫn giữ `dist\`, `src\`, `crates\`, `assets\` và `vendor\`:
   ```powershell
   powershell -ExecutionPolicy Bypass -File clean.ps1
   ```
