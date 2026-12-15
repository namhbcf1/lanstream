# LANStream

Cầu nối truyền hình ảnh & âm thanh Dual-PC qua mạng LAN không cần dây HDMI Capture Card, giữ nguyên tần số quét 420Hz / 900 FPS trên máy chơi game và đưa tín hiệu sạch sang máy livestream (OBS Studio / TikTok LIVE Studio).

## Mô hình sử dụng Dual-PC (Zero-HDMI)

- **Máy 1: Phát Tín Hiệu (PC Gaming 420Hz / 900 FPS)**
  - Mở tab **Máy 1: Phát Tín Hiệu** và bấm **Bật Phát Tín Hiệu**.
  - Tự động giữ nguyên tần số quét màn hình gốc (không ép màn ảo), mã hóa phần cứng **NVENC P1 (0% CUDA)** hoặc bộ mã hóa phần cứng phù hợp kết hợp **WGC / DDX** để không ảnh hưởng FPS game.
  - Âm thanh Máy 1 giữ nguyên **0ms (Song song)**, đồng thời truyền sang Máy 2 qua LAN.
  - Nếu Tường lửa Windows chặn kết nối LAN, bấm **Mở Tường Lửa LAN** (hoặc cài qua bộ cài NSIS).

- **Máy 2: Thu & Bắt Live (PC Stream -> OBS / TikTok LIVE Studio)**
  - Mở tab **Máy 2: Thu & Bắt Live**, LANStream tự quét máy phát trong mạng LAN (hoặc nhập tay **IP Máy 1** rồi bấm **Kết nối IP**).
  - Chọn độ phân giải & FPS thu (`1920x1080 @ 60 FPS`, `1920x1080 @ 120 FPS`, `1280x720 @ 60 FPS`, `2560x1440 @ 60 FPS`), băng thông (`20` / `35` / `50` / `80 Mbps`) và đầu ra âm thanh (khuyến nghị **CABLE Output (VB-Audio Virtual Cable)** để tách tiếng game sạch).
  - Bấm **Bắt Đầu Thu** để mở cửa sổ **LANStream Feed** (0ms Buffer, không dùng Virtual Cam).
  - Trong **OBS Studio** hoặc **TikTok LIVE Studio**:
    - **Nguồn Hình**: dùng **Game Capture** hoặc **Window Capture** chọn cửa sổ `LANStream Feed`.
    - **Nguồn Tiếng**: chọn `CABLE Output (VB-Audio Virtual Cable)` (hoặc thiết bị đầu ra tương ứng).

## Kiến trúc Zero-Auth / Zero-Password

- Không yêu cầu tài khoản, mật khẩu hay đăng nhập Web UI Sunshine thủ công.
- Tự động khám phá máy phát qua UDP cổng `48195` (`lanstream-v1`) và ghép cặp LAN tự động qua HTTP cục bộ cổng `48196`.
- Tắt mã hóa truyền tải trong mạng LAN (`lan_encryption_mode = 0`) và chỉ cho phép chế độ xem (`view_only`) để tối ưu độ trễ và băng thông.

## Cập nhật trực tuyến qua GitHub Releases

- Mọi bản phát hành tag `v*` của repository `namhbcf1/lanstream` được GitHub Actions build tự động và phát hành kèm:
  - Bộ cài `LANStream-Setup-<version>.exe`
  - Tệp manifest `latest.json` chứa `version`, `tag`, `url`, `sha256` và `size` để kiểm tra và cập nhật trực tuyến.

## Build & kiểm thử cục bộ

Yêu cầu: Windows, Rust toolchain (`cargo`), PowerShell và NSIS (`makensis.exe`, tùy chọn khi đóng gói bộ cài).

1. Tải sẵn binary `vendor\moonlight` và `vendor\streamer` (tự bỏ qua nếu đã tồn tại, thêm `-Force` để tải lại):
   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\fetch-vendor.ps1
   ```
2. Chạy unit test:
   ```powershell
   cargo test
   ```
3. Build bản release:
   ```powershell
   cargo build --release
   ```
4. Đóng gói bộ cài NSIS (tạo thư mục `dist\` trước nếu chưa có):
   ```powershell
   New-Item -ItemType Directory -Force -Path dist | Out-Null
   & "C:\Program Files (x86)\NSIS\makensis.exe" "/DAPP_VERSION=1.0.0" "installer.nsi"
   ```
5. Dọn tệp build/tạm (`target\`, tệp `.tmp`/`.log`/`.part` và cache cấu hình Moonlight tạm) mà vẫn giữ `dist\`, `src\`, `assets\` và `vendor\`:
   ```powershell
   powershell -ExecutionPolicy Bypass -File clean.ps1
   ```
