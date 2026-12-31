# Changelog

## v3.0.1 — 2026-12-31 — Bỏ qua mic webcam thiếu âm thầm, tự bật gửi khi mở app & vá hàng loạt lỗi thực tế

- **Sửa lỗi báo cáo trên Cloudflare (`DESKTOP-S0CA04B`, `v3.0.0`):** `SenderAudioSession::start()` trước đây chặn toàn bộ luồng gửi nếu webcam không có micro tương ứng (ví dụ `OBSBOT Meet SE StreamCamera` không khớp mic trong Windows). Nay bỏ qua mic webcam **âm thầm** (không báo lỗi, không hiện thông báo/banner), giữ nguyên âm thanh hệ thống/ứng dụng và tự gắn lại mic nếu xuất hiện sau.
- **Tự bật gửi ngay khi mở `LANStream.exe` & tự thử lại:** luôn ép `auto_start_sender = true` trên bản Gửi, đặt `sender_wanted = true` khi mở app (bất kể `settings.json` cũ) và tự thử lại trong nền mỗi 5 s nếu gặp lỗi tạm thời khi khởi động máy/GPU; tự gắn lại webcam (10 s), âm thanh (6 s) và mic webcam (10 s) khi cắm lại.
- **Webcam & âm thanh không còn chặn phát hình:** bỏ chặn cứng khi thiếu/bận webcam hoặc thiếu thiết bị âm thanh; gỡ cổng kiểm tra GPU kiểu Sunshine cũ (`resolve_sender_encoder`) để `DirectEncoder` tự chọn NVIDIA/AMD/Intel/SW natively; `resolve_audio_source` tự rơi về `AudioSource::System` khi chế độ `app` chưa chọn file `.exe`.
- **Sửa kiểm tra & quy tắc tường lửa (`win_native.rs`):** `check_firewall_ready()` kiểm tra quy tắc `"LANStream Direct"` thay vì `"LANStream Engine"` cũ; `install_firewall_rules()` mở đầy đủ TCP/UDP `48300` cùng các cổng LAN `48195/48196/48197/48210`.
- **Tăng độ bền khởi động & cập nhật:**
  - Thêm retry khi bind cổng (`AddrInUse`) cho `DirectServer` (`48300` TCP/UDP), `SenderHub` (`48195`/`48196`), `AudioStreamServer` (`48210`) và `WebcamStreamServer` (`48197`); nếu UDP dò LAN bận vẫn giữ HTTP pair port.
  - `DirectEncoder` (`direct_encoder.rs`): thử lại MFT phần cứng ở chế độ CPU NV12 nếu `SET_D3D_MANAGER` bị driver từ chối; giới hạn bitrate khởi tạo cho MFT phần mềm (20 Mbps) và tự hạ về 20 Mbps nếu `SetOutputType` thất bại.
  - Tự cập nhật (`apply_downloaded_update`): dừng `direct_stream` trước khi chạy installer để giải phóng cổng/DXGI/MF; `resolve_target_install_dir()` nhận diện đúng thư mục cài v3.0+ (dựa trên `Uninstall.exe`/`lanstream.ico`, không phụ thuộc `sunshine.exe` cũ).
  - Phía Nhận: sửa `UiAction::StopReceiver` và `RecorderStopped` kiểm tra cả `direct_active` (không chỉ `receiver_session.is_some()`).

## v3.0.0 — 2026-12-31 — Engine GPU Rust gốc, UDP+FEC+Pacing & điều khiển Máy 1 toàn diện (bỏ Sunshine, Moonlight & FFmpeg)

- **Hoàn toàn tự chủ bằng Rust + Windows GPU API:**
  - **Phía Gửi (`LANStream.exe`):** thay `gdigrab` + FFmpeg + Sunshine bằng **DXGI Desktop Duplication + D3D11 GPU Video Processor (ring 8 NV12, ghép Hardware Cursor, chuyển màu HDR scRGB → SDR BT.709) + Media Foundation Hardware Encoder** (khớp đúng `encoder_gpu` / `MFT_ENUM_ADAPTER_LUID`, tự ưu tiên zero-copy GPU, fallback HEVC→H.264 và SW tự động, cấu hình low-latency CBR, zero B-frames). Tự fallback GDI `BitBlt` khi không có DXGI.
  - **Phía Nhận (`LANStreamReceiver.exe`):** thay Moonlight + FFmpeg bằng **Media Foundation Hardware Decoder (D3D11VA + DXGI Device Manager, fallback `d3d11va:`/`hw:` → phần mềm tự động, tự mở lại khi đổi độ phân giải giữa luồng)**, cắt đúng display aperture (`1920×1088` → `1920×1080`), ghi tách biệt theo profile P1/P2/P3 vào `Video_v2[_p2/_p3]` và chuyển tiếp gói Annex-B nén vào `Packet_v2[_p2/_p3]` để ghi MP4 zero-reencode hoạt động đầy đủ trên TP Farm (tự xoay đoạn sạch sẽ khi đổi codec/độ phân giải nóng).
- **Truyền tải UDP+FEC+Pacing tốc độ cao & tự hồi phục (`direct.rs`):**
  - Kênh **UDP + XOR FEC + selective NACK** trên cổng `48300` kèm **micro-pacing** rải burst keyframe IDR (chống tràn buffer router/Wi-Fi), **adaptive FEC** siết mật độ parity `(keyframe: 2, delta: 4)` khi có NACK gần nhất, và bắt tay `LSUP` chống race condition (`pending_punches` + retry).
  - **Tự động fallback sang TCP** khi UDP bị chặn/im lặng >900 ms (không rớt khung) và tự dò khôi phục lại `UDP+FEC` mỗi 15 s; `ABR` tự hạ/nâng bitrate theo nghẽn thực tế.
  - **Tự hồi phục chạy dài giờ (8–12 h):** bắt `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` hoặc lỗi liên tiếp để dựng lại trọn bộ `ScreenCapturer` + `MfVideoEncoder`.
  - **Tự đồng bộ 3 kênh** (Video `48300`, Audio `48210`, Webcam `48197`) khi Máy 1 đổi IP; sửa kết nối IP thủ công đi thẳng kênh trực tiếp không rơi về Moonlight.
- **Điều khiển 2 chiều toàn diện Máy 2 / TP Controller ↔ Máy 1:**
  - Đồng bộ trạng thái & danh sách thiết bị 2 chiều (`DirectMsg::SenderState = 12`): `measuredFps`, `encodeMs`, `zeroCopy`, `display`, `encoderGpu`, `webcam`, `audioMode`, `displays`, `gpus`, `webcams`, `audioApps`.
  - Điều khiển cấu hình nóng (`DirectMsg::RemoteConfig = 11`): đổi bitrate/codec/FPS/độ phân giải/màn hình/GPU/webcam/audio/khởi động lại M1 ngay từ Máy 2 hoặc `tp-controller`, nổi bật nút đang bật.
  - **Điều khiển chuột & bàn phím từ xa (`DirectMsg::RemoteInput = 13`):** tiêm lệnh `SendInput` trực tiếp trên Máy 1 (hỗ trợ multi-monitor tọa độ âm, coalescing di chuyển chuột); panel Trackpad/Phím tương tác ngay trong `LANStreamReceiver.exe` + phím tắt nhanh (`Win+D`, `Alt+Tab`, `Esc`, `Enter`, `Click giữa`) trên cả Máy 2 và `tp-controller`.
- **Chẩn đoán, bộ cài gọn nhẹ & tích hợp TP Farm:**
  - Đẩy `transport`, `rttMs`, `fecRecovered`, `nacks`, `codec`, `decoder`, `decodeMs`, `senderState` (`measuredFps`, `encodeMs`, `zeroCopy`) qua `TPHealth/lanN.json` lên `tp-node-agent` và `tp-controller` (tương thích ngược worker 2.4.2).
  - Bộ cài `LANStream-Setup-3.0.0.exe` bỏ toàn bộ Sunshine (`vendor/streamer`) và `ffmpeg/`, dọn thư mục cũ khi nâng cấp, mở đủ firewall port (`UDP 48195`, `TCP 48196`, `TCP 48197`, `TCP 48210`, `TCP/UDP 48300`), giữ nguyên kênh tự cập nhật `latest.json` cho máy cũ.
  - Xóa file rỗng `src/audio.rs` và xử lý sạch **0 warning** trên toàn bộ các target check/test/clippy.

## v2.6.0 — 2026-12-31 — Kênh video trực tiếp LANStream (không chứng chỉ, không Sunshine/Moonlight)

- **Kênh video trực tiếp riêng của LANStream:** Máy 1 mở TCP 48300 (direct.rs) phát access-unit H.264/HEVC tới bất kỳ client LAN nào, **không xác thực X.509, không PIN, không cặp Moonlight**. Máy 2 kết nối TCP 48300, decode và ghi thẳng vào Video_v1 (NV12) — đúng contract Capture Card ảo/TP Farm.
- **Bỏ Sunshine khỏi đường phát:** start_sender dùng FFmpeg (gdigrab 2560x1440 → scale 1080p → h264_nvenc p1/ll/cbr 20 Mbps, fallback AMF/QSV/libx264) do direct_encoder.rs điều khiển; không spawn sunshine.exe / Moonlight khi máy gửi mới. Discovery UDP 48195 + HTTP 48196 quảng bá thêm directPort; receiver cũ (2.4.x) vẫn fallback Moonlight.
- **Giao diện Nhận:** hiển thị Đang thu/Dừng khi kênh trực tiếp chạy (direct_active), bỏ báo lỗi Moonlight khi dùng kênh mới.
- **Đóng gói:** etch-vendor.ps1 tải FFmpeg 8.1 shared (BtbN) vào endor/ffmpeg; installer chép vào $INSTDIR\\ffmpeg, thêm firewall TCP 48300; gỡ cài xóa thư mục ffmpeg.
- **Đo thực tế (máy dev):** sender-only 482 frame/8 s (~60 FPS), 1920x1080, ~20 Mbps; E2E sender+receiver: TPHealth ideo=true, fps=59.7, connected=true.\n\n
## v2.5.2 — 2026-12-31 — Sửa tự cập nhật: app 2.5.x không thấy bản mới

- **Nguyên nhân:** từ v2.5.0, bước kiểm tra cập nhật khi mở app bị chặn sau biến môi trường `TP_ALLOW_GITHUB_CHECK=1`, biến này chỉ có trong môi trường test nên bản cài thật **không bao giờ tự kiểm tra GitHub**. Ngoài ra giao diện 1 nút của v2.5.1 không còn vùng thông báo nên có bản mới cũng không hiện gì.
- **Sửa:** bản Gửi tự kiểm tra cập nhật ngay khi mở và kiểm tra lại mỗi 6 giờ trong lúc chạy; chỉ tắt khi đặt rõ `TP_ALLOW_GITHUB_CHECK=0` (farm/receiver).
- **Thông báo:** cửa sổ 1 nút hiện dòng `Có bản mới vX.Y.Z` kèm nút **Cập nhật** (và tiến trình tải/cài); icon khay đổi tooltip thành `LANStream - có bản cập nhật vX.Y.Z` và menu chuột phải có thêm mục **Cập nhật vX.Y.Z ngay**.
- **Lưu ý:** máy đang chạy 2.5.0/2.5.1 vẫn phải cài 2.5.2 **một lần** bằng tay (bản cũ không có mã kiểm tra cập nhật); từ 2.5.2 trở đi mọi bản mới sẽ tự hiện thông báo.

## v2.5.1 — 2026-12-31 — Giao diện Gửi tối giản, tự bật khi mở, thu nhỏ vào khay hệ thống

- **LANStream.exe (Máy 1) chỉ còn 1 nút BẬT/TẮT:** toàn bộ thẻ cài đặt, nguồn, hướng dẫn, nhật ký, IP/GPU, báo lỗi… được ẩn/xóa khỏi giao diện; chỉ còn nút Bật/Tắt lớn, dòng trạng thái ngắn (Đang gửi / Đang khởi động… / Đang dừng… / Đã tắt) và thông báo lỗi nếu có. Toàn bộ chức năng gửi, webcam bắt buộc, âm thanh, Sunshine, cập nhật… giữ nguyên.
- **Tự bật khi mở app (auto-on):** `LANStream.exe` bật gửi ngay khi khởi động (webcam + tiếng webcam vẫn bắt buộc như v2.5.0); nếu thiếu webcam/mic sẽ báo lỗi dưới nút và không chạy.
- **Khay hệ thống (mini tray):** thu nhỏ hoặc đóng cửa sổ sẽ ẩn xuống khay hệ thống, tiến trình và phiên gửi vẫn chạy bình thường. Click trái icon khay để mở lại; chuột phải có menu **Hiện LANStream** / **Thoát**. Chọn Thoát sẽ dừng gửi an toàn và gỡ icon khay.
- Cửa sổ Gửi thu gọn còn 380×190, không cho kéo giãn; bản Nhận (`LANStreamReceiver.exe`) giữ nguyên giao diện và các công tắc webcam/tiếng webcam.

## v2.5.0 — 2026-12-30 — Tách app Gửi (Máy 1) và worker Nhận (TP Farm)

- Cargo package `lanstream` giờ build hai binary một vai trò từ cùng mã nguồn:
  - `LANStream.exe` (`--no-default-features --features sender`): app công khai cho Máy 1, giữ nguyên shortcut `LANStream.lnk`, installer và updater. Chỉ còn màn hình Gửi; không biên dịch/mở scanner, Moonlight, Capture Card ảo, ghi MP4, TP Farm mailbox hay self-update receiver.
  - `LANStreamReceiver.exe` (`--no-default-features --features receiver`): worker Nhận cho Máy 2/TP Farm (cài thành `LANStreamReceiver.farm-<hash>.exe`). Chỉ còn màn hình Nhận + P1/P2/P3, mailbox TP Farm và ghi MP4; không còn màn hình/updater Gửi và không nhận các lệnh `mode`/`send` của Máy 1.
- Installer `LANStream.lnk` chỉ cài app Gửi (Sunshine streamer, không đăng ký Capture Card ảo/Moonlight).
- Các launcher receiver (`LANStream-Multi.bat`, `Mo-LANStream-P1..P3.bat`) trỏ sang `LANStreamReceiver.exe`.
- Hợp đồng SHM/TCP/health/CLI `--profile`, `--mode=receiver`, `--farm-version` giữ nguyên.
- **Webcam bắt buộc trên app Gửi:** `LANStream.exe` luôn bật webcam và luôn lấy tiếng webcam (RNNoise + VAD), không còn công tắc tắt; nếu thiếu webcam hoặc thiếu micro webcam thì từ chối bắt đầu gửi và báo rõ. Giao diện hiển thị nhãn `Bắt buộc bật`.
- **Tùy chỉnh webcam trên worker Nhận:** `LANStreamReceiver.exe` có 2 công tắc trong thẻ Webcam — `Bật webcam` (nhận/không nhận hình webcam từ Máy 1) và `Bật tiếng webcam` (gửi yêu cầu qua chiều ngược lại của kết nối âm thanh TCP 48210 để Máy 1 bật/tắt tiếng webcam trong luồng PCM; Máy 1 vẫn luôn thu mic webcam). Thiết lập lưu trong `settings.json` của từng profile.

## v2.3.1 — 28/12/2026 — Webcam overlay to gấp đôi

- Tăng kích thước cửa sổ webcam góc dưới-phải trong luồng nhận lên **gấp đôi**: 1080p từ 304×172 lên **616×346** (lề 28px), 900p từ 256×144 lên **512×288** (lề 24px); 1440p/4K chạm giới hạn **640×360** (lề 30px). Công thức `webcam_overlay_layout` đổi hệ số 0.16 → 0.32, vẫn giữ tỉ lệ 16:9, bo góc, lật gương và chữ ký/alpha mask; camera 4:3 vẫn có viền đen.
- Cập nhật test kích thước canvas và test compose 4:3/wide tương ứng; `cargo test -p lanstream_shm` 14 pass, `cargo test --bin LANStream` pass toàn bộ, `cargo check --bin LANStream` sạch cảnh báo.

## v2.3.0 — 28/12/2026 — Âm thanh theo phần mềm ở Máy 1 + mic webcam lọc ồn, chỉ giọng nói

- **Chọn nguồn tiếng ở Máy 1 (tab Gửi):** thẻ "Âm thanh gửi (Máy 1)" có 2 chế độ **Cả máy** / **Theo phần mềm**. Chế độ Theo phần mềm dùng **dropdown** liệt kê app/game đang chạy kèm tên + file `.exe` + PID (nhận cả app có phiên âm thanh lẫn app/game có cửa sổ như Valorant, PUBG, Delta Force, Chrome, TikTok… kể cả khi game chưa phát tiếng), có nút **Quét lại** và tự quét lại khi mở dropdown / mỗi 2 giây. Máy 2 chỉ nhận đúng nguồn tiếng đã chọn này.
- **Thu âm thanh WASAPI loopback (`src/audio_capture.rs`):** thu toàn bộ thiết bị phát mặc định hoặc **process loopback** (target process + cây tiến trình con) qua `ActivateAudioInterfaceAsync` / `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`; chuẩn hoá 48 kHz stereo f32, phát liên tục kể cả lúc im lặng. Đã kiểm chứng trên Windows 10 19045: tách đúng tiếng của app đích (tone 440 Hz peak 0.08) và im lặng với app không liên quan; liệt kê app/game đang chạy (Chrome, PowerShell, TikTokTP, Task Manager, Explorer…).
- **Tiếng mic webcam (`src/webcam_audio.rs`, `src/voice_dsp.rs`):** tự map mic theo webcam đang chọn (UGREEN Camera 2K → Microphone (UGREEN Camera 2K); OBSBOT/ME6S → Microphone (ME6S)); chuỗi tự động **RNNoise + VAD + kiểm tra cao độ + noise gate + nén/limiter** chỉ giữ giọng nói, giảm mạnh ồn trắng/quạt. Có switch bật/tắt (mute) mic webcam ngay khi đang gửi; không bao giờ fallback sang mic laptop/Realtek khi không khớp webcam. Webcam vẫn truyền hình riêng (video-only), tiếng mic được trộn chung luồng âm thanh.
- **Truyền âm thanh PCM qua LAN (`src/audio_link.rs`, `src/sender_audio.rs`):** Máy 1 trộn nguồn tiếng đã chọn + mic webcam đã lọc ồn thành PCM 48 kHz stereo s16, gửi qua TCP cổng 48210 (đã có trong quy tắc tường lửa LANStream) và tự kết nối lại; Máy 2 chỉ nhận, ghi vào ring `Audio_v1` của profile để Capture Card ảo / TP Audio Router / bản ghi MP4 dùng. Tắt `stream_audio` của Sunshine để không lẫn tiếng hệ thống; Máy 2 không thu âm thanh cục bộ. Lưu ý: nên cập nhật cả 2 máy lên v2.3.0.
- **Kiểm thử:** `cargo test --bin LANStream` 119 pass (6 ignored live), đã chạy live loopback system/process, live mic webcam UGREEN, và live trọn luồng thu app PowerShell 440 Hz → trộn → TCP → ring SHM Máy 2 (peak 6000, metadata "Theo phần mềm: powershell.exe (PID 9740)").

## v2.2.0 — 28/12/2026 — Chọn P1/P2/P3, chọn GPU mã hoá, FPS 30/60 và webcam từ Máy 1

- **Chọn P1/P2/P3 trên header:** badge tĩnh được thay bằng 3 nút P1/P2/P3; bấm sẽ mở cửa sổ profile tương ứng hoặc đưa cửa sổ đang chạy lên trước. P2/P3 vẫn chỉ thu, dùng settings/SHM/capture card riêng.
- **Chọn GPU thu & mã hoá (tab Gửi):** liệt kê GPU kèm backend (NVENC / AMF (VCE) / QuickSync). "Tự động" chọn GPU đang xuất màn hình đang thu và truyền `encoder` + `adapter_name` tương ứng cho Sunshine. GPU không xuất màn hình bị khoá và báo rõ; nếu chọn GPU không thuộc màn hình đang gửi, LANStream từ chối bắt đầu thay vì để Sunshine âm thầm fallback sang card khác. Log codec thật (`[EngineCodec]`) hiển thị encoder Sunshine chọn (`h264_amf` / `hevc_amf` trên RX 5600 XT, `h264_nvenc` / `hevc_nvenc` trên GTX 1650 SUPER). Kiểm chứng trên máy 2 GPU: khi màn hình cắm vào 5600 XT, engine chạy `capture = ddx`, `encoder = amdvce`, `adapter_name = AMD Radeon RX 5600 XT`; nếu màn hình thuộc card khác thì báo lỗi rõ.
- **FHD 1080p 60 / 30 FPS:** thêm lựa chọn FPS 60/30 trong Cài đặt tab Nhận (cạnh 900p/1080p); FPS 30 được truyền vào Moonlight `--fps 30`, lưu vào settings và không còn bị migration ép về 60. Giá trị lạ vẫn chuẩn hoá về 60.
- **Webcam từ Máy 1 (máy gửi), không hiện trên màn hình P1:** tab Gửi có thẻ "Webcam gửi kèm (Máy 1)" với nút bật/tắt và chọn thiết bị khi có nhiều webcam (máy test nhận OBSBOT Meet SE StreamCamera + UGREEN Camera 2K; hỗ trợ 3–4 webcam trở lên). Webcam được chụp headless (không tạo cửa sổ, không topmost, không GDI nên không nháy), **chỉ hình không tiếng**, nén JPEG và truyền qua LAN cổng TCP 48197 (có cache listener để bật/tắt/đổi camera liên tục không lỗi chiếm cổng).
- **Máy 2 chỉ nhận, không dùng webcam của Máy 2:** tab Nhận chỉ hiển thị trạng thái "Webcam từ Máy 1"; khi bắt đầu Nhận, LANStream kết nối webcam từ Máy 1, và tap trộn khung webcam vào từng khung NV12 trước khi Capture Card ảo phát ra OBS / TikTok LIVE Studio (góc dưới-phải, bo góc, giữ tỉ lệ, lật gương). Đổi camera/bật-tắt webcam trên Máy 1 khi đang gửi được áp dụng trực tiếp; mất kết nối sẽ tự thử lại. Đã kiểm chứng end-to-end P1→P2: tắt webcam trên P1 thì webcam trong khung P2 mất, bật lại thì hiện; đổi OBSBOT→UGREEN trên P1 thì khung P2 đổi theo. Lưu ý: file MP4 ghi từ bitstream gốc và chế độ "Cửa sổ xem" Moonlight chưa có webcam.
- **Kiểm thử:** `cargo test --bin LANStream` 77 pass (3 ignored live), `cargo test -p lanstream_shm` 14 pass (2 ignored), `cargo test -p lanstream_tap` 5 pass; `cargo check --bin LANStream` sạch cảnh báo; đã chạy live loopback webcam với cả 2 camera và E2E P1→P2 thật.

## v2.1.1 — 28/12/2026 — Ẩn hoàn toàn cmd khi tự cập nhật

- `src/updater.rs`: bỏ hằng `DETACHED_PROCESS` khỏi `creation_flags` khi chạy `lanstream_apply_update.cmd` — chỉ còn `CREATE_NO_WINDOW`. Kết hợp `CREATE_NO_WINDOW | DETACHED_PROCESS` làm Windows bỏ qua cờ ẩn, khiến cửa sổ cmd (chạy `ping 127.0.0.1 -n 3 >nul` rồi gọi installer ẩn) nhấp nháy mỗi lần tự cập nhật. Nay tiến trình cài đặt chạy nền hoàn toàn; `cargo check --bin LANStream` sạch.

## v2.1.0 — 27/12/2026 — Nút "Báo lỗi" gửi ngay lên Cloudflare

- Header (cụm bên phải, giữa nút copy IP và badge P1/P2/P3) có nút **Báo lỗi** (`report-error`); đang gửi thì hiện "Đang gửi..." và tạm khoá. Một thanh thông báo ngay dưới header hiện `Đang gửi báo lỗi...` / `Đã gửi báo lỗi lên Cloudflare.` (tự ẩn sau 8 s) / `Gửi báo lỗi thất bại: <lý do>`.
- Bấm nút sẽ gửi **ngay** (không chờ nhịp telemetry): `HostStatusSnapshot` mới (thêm `last_error`) + event `ReportButton` (ERROR kèm lỗi hiện tại nếu có, ngược lại INFO) + toàn bộ event đang xếp hàng + các dòng diag JSONL mới, qua đúng worker `lanstream-logs.bangachieu2.workers.dev/api/ingest` bằng `TelemetryClient::report_now` (xử lý ở luồng nền, UI không bị treo). Nếu telemetry worker chưa chạy thì fallback `send_snapshot_sync` trực tiếp.
- Ghi log nội bộ mọi trạng thái gửi; tự retry theo cơ chế hàng đợi cũ nếu mạng lỗi. Thêm 5 unit test telemetry (70 test pass toàn workspace, 0 fail).

## v2.0.0 — 27/12/2026 — Giao diện GPUI Kit, bỏ Kho NAS, mặc định H.265 + GPU

### Giao diện mới (GPUI Kit 1.1.0)
- Thay toàn bộ front-end egui bằng cửa sổ **GPUI Kit** (`src/ui_gpui.rs`, `gpui-kit = "1.1.0"`): nền tối, ít chữ, tiếng Việt; header có tab **Gửi** / **Nhận**, badge profile **P1/P2/P3**, trạng thái và nút copy IP.
- Tab **Nhận**: danh sách nguồn (Máy 1), nhập IP thủ công, **Bắt đầu/Dừng**, thẻ **Ghi MP4** (Tự lưu, Ghi ngay/Dừng lưu, trạng thái tệp), dòng **Lưu tại** + nút **Đổi thư mục** để chọn thư mục lưu MP4, **Mở thư mục**, thẻ **Cài đặt** (độ phân giải 900p/1080p, bitrate, âm thanh, video, giải mã, xuất hình) và **Thiết bị** (Capture Card, tín hiệu).
- Tab **Gửi**: trạng thái phát, **Bắt đầu gửi/Dừng gửi**, thông số máy, hướng dẫn 3 bước, chọn màn hình gửi, tự phát khi mở.
- Nhật ký gọn ở chân cửa sổ (bấm **Nhật ký** để mở rộng). Vẫn hỗ trợ `--profile=1|2|3`, `--mode=sender|receiver`, `--smoke-test`, `--status-file=`.
- **Tên tệp ghi hình mới:** `LANSTREAM_<dd_mm_yyyy>_<MÁY>.mp4` (phần 1 không có `_p0001`), các phần xoay vòng thêm `_p0002`, `_p0003`… Ví dụ `LANSTREAM_27_12_2026_MAY1.mp4`. `<MÁY>` lấy từ `host_name` của Máy 1 đang phát (in hoa, gộp dấu tiếng Việt, chỉ chữ/số ASCII, tối đa 24 ký tự; rỗng → `MAY1`), fallback tên máy local. `unique_dest_path` thêm `_1`, `_2`… nếu trùng tên. `is_lanstream_mp4_name` / auto-prune / `newest_lanstream_mp4_in_dir` nhận cả `LANSTREAM_*` mới và legacy `LANStream_*`.

### Dọn mã nguồn
- Xóa nốt toàn bộ nhánh NAS client/Spool trong `src/recorder.rs`: `RecordTarget::LanStreamNas`, `ActiveSink::NasTcp`, `WriterCmd::SyncSpoolNow`, `trigger_spool_sync`, `open_spool_sink`, `flush_spool_dir`, `is_network_target`, `count_pending_spool_files`, `has_remaining_spool_files`, `active_spool_path`, các hằng `NAS_TCP_*`/`MAX_WRITER_QUEUE_BYTES`, trường `spool_dir`/`wifi_zero_lag_spool` trong `RecorderOpts`, `force_sync_now`/`tx`/`live_stream_active` không dùng, các helper NAS TCP (`read_command_line`, `write_chunked_nas_tcp`, `stream_file_to_nas_tcp`, `read_nas_ack_line`, `finish_nas_tcp_sink`). Writer chỉ còn ghi trực tiếp ra tệp local/SMB, vẫn chốt fMP4 + duration như cũ.
- Xóa `eframe`/`png` khỏi `Cargo.toml` (không còn mã egui); `win_native::refresh_known_nas_explorer_dirs`; các `UiEvent`/`UiAction`/hàm telemetry chỉ dùng bởi nút cũ (`RefreshCaps`, `CheckUpdate`, `OpenErrorLogs`, `SendDiag`, `UsePreset`, `open_online_logs_browser`, `flush_now`…). `cargo check --bin LANStream` sạch cảnh báo.
- `AGENTS.md` viết lại theo kiến trúc hiện tại (GPUI, recorder local, tên tệp mới, không NAS/Voicemeeter).

### Gỡ bỏ
- **Kho NAS**: xóa tab Kho NAS, `nas_view`, `vault_transfer`, `vault_hash`, `NasVaultServer` + các test NAS trong `recorder`/`discovery`, `NasScanner`/`DiscoveredNas`/NAS ports, toàn bộ hành động/trạng thái/cài đặt NAS và đích ghi NAS. Video chỉ ghi vào thư mục local (hoặc đường dẫn SMB nhập tay) do người dùng chọn.
- **Voicemeeter / VB-Cable**: xóa `virtual_mic.rs`, `mic_bridge.rs`, `theme.rs` (egui), lời gọi `apply_profile_voicemeeter_routing`, các hàm nạp `VoicemeeterRemote64.dll`/`VBVMR_*` trong `win_native.rs`, tùy chọn "Mic ảo"/cảnh báo cài mic ảo trong UI. `audio_device` của P1/P2/P3 được ép về `vcam` (Capture Card ảo → PCM ring); `profile::default_audio_device` trả `vcam` cho mọi slot; `engine::resolve_audio_selection` luôn trả `vcam`.

### Mặc định mới
- Video mặc định **HEVC (H.265)**; giải mã mặc định **GPU phần cứng**. Cờ `migrated_hevc_gpu_default` tự chuyển cấu hình P1/P2/P3 cũ sang HEVC + GPU một lần; máy chỉ có Intel iGPU giữ fallback giải mã CPU. Người dùng vẫn đổi lại H.264/CPU trong Cài đặt.
- **Chọn thư mục lưu MP4** trực tiếp trong card **Ghi MP4** (`Đổi thư mục`, lưu vào `settings.json`, `Mở thư mục` mở đúng đích).
- **Tên file ghi hình mới**: `LANSTREAM_<dd_mm_yyyy>_<MÁY>.mp4` (phần cắt thêm `_p0002`, `_p0003`…), `<MÁY>` lấy từ tên máy nguồn đã chọn, chuẩn hoá in hoa không dấu; fallback tên máy hiện tại / `MAY1`. Auto-prune nhận cả prefix cũ `LANStream_`.
- **Dọn code**: xoá nốt NAS client/spool khỏi recorder, bỏ dependency `eframe` và `png`, bỏ dead code UI/telemetry, cập nhật `README.md` và `AGENTS.md`; `cargo check --bin LANStream` 0 warning; `cargo test --bin LANStream` 37 pass, 0 fail, 2 ignored.
- **Phát hành**: tag `v2.0.0`, installer `LANStream-Setup-2.0.0.exe` + `latest.json` cho auto-update.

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
