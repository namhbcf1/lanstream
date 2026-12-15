# LANStream

Cầu nối truyền hình ảnh & âm thanh Dual-PC qua mạng LAN biến toàn bộ màn hình Máy 1 thành một thiết bị **Capture Card không dây (`LANStream Capture Card`)** ngay trên Máy 2, không cần dây HDMI Capture Card vật lý và giữ nguyên `420Hz / 900 FPS` trên PC Gaming.

## Mô hình sử dụng Dual-PC (Wireless Capture Card)

- **Máy 1: Phát Tín Hiệu (PC Gaming 420Hz / 900 FPS)**
  - Mở tab **Máy 1: Phát Tín Hiệu** và bấm **Bật Phát Tín Hiệu**.
  - Tự động giữ nguyên tần số quét màn hình gốc (không ép màn ảo), mã hóa phần cứng **NVENC P1 (0% CUDA)** kết hợp **WGC / DDX** để không ảnh hưởng FPS game.
  - Âm thanh Máy 1 giữ nguyên **0ms (Song song)**, đồng thời truyền sang Máy 2 qua LAN.

- **Máy 2: Capture Card Không Dây (PC Stream -> OBS / TikTok LIVE Studio)**
  - Mở tab **Máy 2: Capture Card Không Dây**, LANStream tự quét máy phát trong mạng LAN (hoặc nhập tay **IP Máy 1** rồi bấm **Kết nối IP**).
  - Chọn độ phân giải & FPS (`1920x1080 @ 60 FPS`, `1920x1080 @ 120 FPS`, `1280x720 @ 60 FPS`, `2560x1440 @ 60 FPS`), băng thông (`20` / `35` / `50` / `80 Mbps`) và chế độ **Capture Card Ảo (Ẩn cửa sổ)**.
  - Bấm **Bắt Đầu Thu**: máy thu giải mã bằng CPU (`software` decoder) để tránh tranh chấp D3D11/GPU trên iGPU (`Intel Iris Xe` / `0x887A0005`), đẩy khung hình (`YUY2` / `MJPEG` / `NV12`) và âm thanh (`44.1 / 48 kHz PCM`) trực tiếp vào driver ảo DirectShow.
  - Trong **OBS Studio** (`Video Capture Device`) hoặc **TikTok LIVE Studio** (`Add source -> Capture card`):
    - **Video device**: chọn **`LANStream Capture Card`**.
    - **Audio capture**: tự động khớp **`LANStream Capture Card`** (giống Capture Card cắm dây UVC).
  - Bấm **`Lỗi Online`** hoặc **`Gửi Lỗi`** ở thanh trên để đẩy và xem nhật ký chẩn đoán đa tiến trình trực tuyến tại **`https://lanstream-logs.bangachieu2.workers.dev`**.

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
   & "C:\Program Files (x86)\NSIS\makensis.exe" "/DAPP_VERSION=1.2.0" "installer.nsi"
   ```
5. Dọn tệp build/tạm (`target\`, tệp `.tmp`/`.log`/`.part` và cache cấu hình Moonlight tạm) mà vẫn giữ `dist\`, `src\`, `crates\`, `assets\` và `vendor\`:
   ```powershell
   powershell -ExecutionPolicy Bypass -File clean.ps1
   ```
