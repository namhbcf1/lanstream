# LANStream

Cầu nối truyền hình ảnh & âm thanh Dual-PC qua mạng LAN biến toàn bộ màn hình Máy 1 thành một thiết bị **Capture Card không dây (`LANStream Capture Card`)** ngay trên Máy 2, không cần dây HDMI Capture Card vật lý và giữ nguyên `420Hz / 900 FPS` trên PC Gaming.

## Mô hình sử dụng Dual-PC (Wireless Capture Card)

- **Máy 1: Phát Tín Hiệu (PC Gaming 420Hz / 900 FPS)**
  - Mở tab **Máy 1: Phát Tín Hiệu** và bấm **Bật Phát Tín Hiệu**.
  - Tự động giữ nguyên tần số quét màn hình gốc (không ép màn ảo), mã hóa phần cứng **NVENC P1 (0% CUDA)** kết hợp **WGC / DDX** để không ảnh hưởng FPS game.
  - Âm thanh Máy 1 giữ nguyên **0ms (Song song)**, đồng thời truyền sang Máy 2 qua LAN.

- **Máy 2: Capture Card Không Dây (PC Stream -> OBS / TikTok LIVE Studio)**
  - Mở tab **Máy 2: Capture Card Không Dây**, LANStream tự quét máy phát trong mạng LAN (hoặc nhập tay **IP Máy 1** rồi bấm **Kết nối IP**).
  - Chọn độ phân giải & FPS (`1920x1080 @ 60 FPS`, `1920x1080 @ 120 FPS`, `1280x720 @ 60 FPS`, `2560x1440 @ 60 FPS`), băng thông tùy chỉnh lên tới **`500 Mbps`** (`35` - `500 Mbps`), chuẩn nén (`H.264 CAVLC` / `HEVC`) và chế độ **Capture Card Ảo (Ẩn cửa sổ)**.
  - Tối ưu độ trễ siêu thấp (`v1.4.1`): tắt `--no-vsync` / `--no-frame-pacing` khi chạy Capture Card Ảo, hạ `fec_percentage = 10`, đồng bộ khung hình qua Win32 `FrameReadyEvent` (`<0.3 ms` SHM -> DirectShow), SIMD `1:1 YUY2`, đệm âm thanh thích ứng `20 ms`, vòng đệm SHM `8` khe (`128 MiB` packet ring), tự nâng `SO_RCVBUF` UDP lên `16 MiB` và khóa tiến trình P-core (`EcoQoS` off).
  - Bấm **Bắt Đầu Thu**: máy thu hỗ trợ giải mã **CPU đa luồng (An toàn iGPU)** hoặc **GPU phần cứng (`D3D11VA` tự fallback khi xung đột iGPU)**, đẩy khung hình (`YUY2` / `NV12` / `MJPEG`) và âm thanh (`44.1 / 48 kHz PCM`) trực tiếp vào driver ảo DirectShow.
  - Trong **OBS Studio** (`Video Capture Device`) hoặc **TikTok LIVE Studio** (`Add source -> Capture card`):
    - **Video device**: chọn **`LANStream Capture Card`**.
    - **Audio capture**: tự động khớp **`LANStream Capture Card`** (giống Capture Card cắm dây UVC).
  - **Ghi lưu tự động FHD không giới hạn (`0%` nén lại, Crash-proof `fMP4` phân mảnh mịn `250 ms`)**: hỗ trợ chế độ **Chống trễ Wi-Fi (Đệm SSD Máy 2 -> NAS)** giúp `0%` xung đột phát Wi-Fi trong lúc Live rồi tự đẩy sang **Máy 3: Kho Lưu Trữ NAS** ngay khi ngắt, giới hạn cứng hàng đợi RAM `<= 64 MiB`, kết hợp `64 MB` đệm ghi DDR RAM + TCP BBR + bộ nhớ đệm phát lại Intel N150 QuickSync VAAPI `6 Mbps` trên NAS. Nếu Máy 1 ngắt hoặc bấm **Ngắt Thu**, file `.mp4` tự động chốt hoàn chỉnh; nếu NAS/SMB tạm mất mạng, **Spool dự phòng** (`%LOCALAPPDATA%\LANStream\Spool`) tự giữ frame và đồng bộ lại khi NAS trực tuyến.
  - Bấm **`Lỗi Online`** hoặc **`Gửi Lỗi`** ở thanh trên để đẩy và xem nhật ký chẩn đoán đa tiến trình trực tuyến tại **`https://lanstream-logs.bangachieu2.workers.dev`**.

- **Máy 3: Kho Lưu Trữ NAS (Windows 1-Click hoặc Linux Server cổng TCP `48197` / UDP `48198` / Replay Web `48199`)**
  - Trên Windows: mở tab **Máy 3: Kho Lưu Trữ NAS** và bấm **Bật Kho Lưu Trữ NAS**.
  - Trên Linux / NAS riêng (`Debian`/`CasaOS`): chạy dịch vụ `nas-linux/lanstream_nas_daemon.py` qua `nas-linux/lanstream-nas.service` (lưu thẳng `/DATA/LANStream`, tự phát hiện qua UDP `48198`, giữ trống SSD NVMe theo ngưỡng cấu hình).
  - Bấm **Xem Replay** ngay trên Máy 2 hoặc truy cập `http://<IP-NAS>:48199` để tua xem lại video FHD `60FPS` (HTTP `Range`), tải MP4 gốc hoặc dọn tệp cũ trực tiếp trên trình duyệt.

## Kiến trúc Zero-Auth / Zero-Password

- Không yêu cầu tài khoản, mật khẩu hay đăng nhập Web UI Sunshine thủ công.
- Tự động khám phá máy phát qua UDP cổng `48195` (`lanstream-v1`) và ghép cặp LAN tự động qua HTTP cục bộ cổng `48196`.
- Tắt mã hóa truyền tải trong mạng LAN (`lan_encryption_mode = 0`) và chỉ cho phép chế độ xem (`view_only`) để tối ưu độ trễ và băng thông.

## Cập nhật trực tuyến qua GitHub Releases

- Mọi bản phát hành tag `v*` của repository `namhbcf1/lanstream` được GitHub Actions build tự động và phát hành kèm:
  - Bộ cài `LANStream-Setup-<version>.exe`
  - Tệp manifest `latest.json` chứa `version`, `tag`, `url`, `sha256` và `size` để kiểm tra và cập nhật trực tuyến.

## Multi-profile: 3 phiên thu độc lập trên một PC (v1.9.0)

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
- P2/P3 chỉ dùng để thu hình: không chạy updater, vault, NAS server, đổi tên micro hệ thống hay Tailscale; nút gửi chỉ hoạt động ở P1.
- Có thể chạy cùng `tp-audio-router` (repo tiktokrust) để đọc trực tiếp PCM ring shared memory của LANStream và phát PCM cho 3 phiên tiktokTP mà không cần Voicemeeter/VB-Cable; khi đó đặt đầu ra âm thanh LANStream là **Capture Card Ảo (Tắt loa Máy 2)**.
- Chi tiết triển khai/kiểm chứng: xem `CHANGELOG.md` mục v1.9.0.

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
3. Build release (gồm `LANStream.exe`, `lanstream_vcam64.dll`, `lanstream_tap.dll`):
   ```powershell
   cargo build --release --workspace
   ```
4. Đóng gói bộ cài NSIS (tạo thư mục `dist\` trước nếu chưa có):
   ```powershell
   New-Item -ItemType Directory -Force -Path dist | Out-Null
   & "C:\Program Files (x86)\NSIS\makensis.exe" "/DAPP_VERSION=1.4.1" "installer.nsi"
   ```
5. Dọn tệp build/tạm (`target\`, tệp `.tmp`/`.log`/`.part` và cache cấu hình Moonlight tạm) mà vẫn giữ `dist\`, `src\`, `crates\`, `assets\` và `vendor\`:
   ```powershell
   powershell -ExecutionPolicy Bypass -File clean.ps1
   ```
