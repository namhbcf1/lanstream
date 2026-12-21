# LANStream Architecture, Guardrails & Fast Targeted-Test Guide

Tai lieu nay ghi lai toan bo chuc nang, kien truc, hop dong phan cung/OS va quy trinh kiem thu nhanh cua du an `LANStream` (`C:\Users\Administrator\Desktop\lanstream`, repo `namhbcf1/lanstream`), giup sua dung cho hong va tranh lam hong cac phan dang chay on dinh.

---

## 1. Quy Tac Kiem Thu Nhanh Theo Dung Cho Sua (Fast Targeted Test Matrix)

**Nguyen tac bat buoc:**
- Khong chay `cargo build --release --workspace` hay 4 bai live E2E (`~2 phut`) cho nhung sua doi nho hoac chi sua docs / Cloudflare Worker / 1 module logic.
- Trong PowerShell moi, luon nap Cargo & MinGW vao `PATH` va tuyet doi **khong** truyen `--target x86_64-pc-windows-gnu` (toolchain mac dinh da la target nay; truyen them se nhan doi thu muc `target\`).
- Luon chay `powershell -ExecutionPolicy Bypass -File clean.ps1` truoc khi ket thuc phien lam viec (de xoa `target\`, cache Moonlight tam, `.tmp/.log/.part` ma van giu `dist\`, `src\`, `crates\`, `assets\`, `vendor\`).

```powershell
# Thiet lap toolchain chuan trong moi PowerShell command
$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\Users\Administrator\mingw64\bin;$env:PATH"
Set-Location "C:\Users\Administrator\Desktop\lanstream"
```

### Bang anh xa Module -> Lenh Test Nhanh (`2-5 giay`)

| Chuc nang / File vua sua | Lenh kiem thu muc tieu (chi chay dung cho nay) | Ghi chu |
|---|---|---|
| `crates/shm/src/lib.rs` | `cargo test -p lanstream_shm` | 7 unit tests: Video SHM v1/v2, FrameReadyEvent, Audio 65k ring + 20ms smooth cushion, 128 MiB Packet v2 ring, diag JSONL |
| `crates/tap/src/lib.rs` | `cargo test -p lanstream_tap` | 3 unit tests: YUV420P/P010LE/YUV420P10LE/YUV444P -> NV12, PE32+ IAT patcher safety |
| `crates/vcam/src/*.rs` | `cargo test -p lanstream_vcam64` | 6 unit tests: COM class factory, Composite Video+Audio filter pins, 48k->44.1k/48k drift-free resampler, YUY2/NV12/MJPG/RGB32 + 1:1 SIMD fast path |
| `src/discovery.rs` | `cargo test --bin LANStream discovery` | 2 unit tests: UDP `48195` + HTTP `/auto-pair` `48196`, uu tien mang LAN day hon Wi-Fi |
| `src/transport.rs` | `cargo test --bin LANStream transport` | 2 unit tests: `TransportMode` serde & parse `ip:port` / hostname |
| `src/engine.rs` (cau hinh) | `cargo test --bin LANStream sunshine_config` / `moonlight_args` / `prune_stale_moonlight_hosts` | Kiem tra tham so Sunshine/Moonlight va don `Moonlight.ini` |
| `src/fmp4.rs` | `cargo test --bin LANStream fmp4` | Parse SPS 1080p & tao crash-proof fMP4 init + `moof/mdat` |
| `src/aac_mft.rs` | `cargo test --bin LANStream aac_mft` | 1 unit test: Hardware Media Foundation AAC 48 kHz stereo |
| `src/recorder.rs` | `cargo test --bin LANStream nas_vault_server` / `spool_failover` / `wifi_zero_lag_spool` / `chunked_nas_tcp` / `auto_prune` | Test dung tinh nang NAS TCP `LSNAS1`, Spool SSD failover, Wi-Fi Zero-Lag TX hold, prune |
| `src/updater.rs` | `cargo test --bin LANStream updater` | 5 unit tests: RFC 6234 SHA-256, semver, `latest.json`, loopback MZ/SHA verify, `/D=` script |
| `src/telemetry.rs` | `cargo test --bin LANStream telemetry` | 2 unit tests: phat hien crash `0x887A0005` tu log TikTok, parse `diag_events.jsonl` |
| `src/win_native.rs` | `cargo test --bin LANStream win_native` | 3 unit tests: struct sizes, HTTP/HTTPS URL guard, query disk space |
| `src/main.rs`, `src/theme.rs` (UI) | `node C:/Users/Administrator/.agents/skills/anti-ai-design/scripts/audit-anti-ai.mjs C:/Users/Administrator/Desktop/lanstream/src` | Neu sua bo cuc UI, build `cargo build --release --bin LANStream` roi chup 3 tab bang `Start-Process ... --screenshot-test=<scratch_dir> -Wait` va xem bang `read_file` |
| `cloud-logs-worker/src/worker.js` | `node C:/Users/Administrator/.agents/skills/anti-ai-design/scripts/audit-anti-ai.mjs C:/Users/Administrator/Desktop/lanstream/cloud-logs-worker` | Deploy bang `cloudflare_cloudflare` MCP (`execute`), xac minh SHA-256 + goi `/api/logs` & `/api/health`. **Khong** can build lai Rust hay tao tag GitHub |
| `nas-linux/lanstream_nas_daemon.py` | `python -m py_compile nas-linux\lanstream_nas_daemon.py` (va kiem tra tren NAS `192.168.1.200` qua `ssh nas` neu deploy) | **Tuyet doi khong xoa** cac file `.mp4` cua nguoi dung trong `/DATA/LANStream` (`Z:\LANStream`) |

### Khi nao moi duoc chay tac vu nang (`> 30 giay`)?

1. **`--ignored --test-threads=1` live E2E (`src/engine.rs`):** Chi chay **duy nhat bai E2E tuong ung** khi sua bat tay truc tiep `sunshine.exe <-> Moonlight.exe`, duong ong DirectShow live, hoac giao thuc TCP NAS that:
   - `cargo test --bin LANStream live_e2e_sunshine_and_moonlight_autopair -- --ignored --nocapture`
   - `cargo test --bin LANStream live_e2e_wireless_capture_card_dshow -- --ignored --nocapture`
   - `cargo test --bin LANStream live_e2e_unlimited_fhd_nas_recording_and_disconnect_finalize -- --ignored --nocapture`
   - `cargo test --bin LANStream live_e2e_real_linux_nas_192_168_1_200_if_online -- --ignored --nocapture`
2. **Release build & NSIS installer (`makensis.exe`):** Chi chay khi can cap nhat binary moi len May 1/May 2 hoac phat hanh GitHub Release:
   - Compiler NSIS tren may nay: `C:\Users\Administrator\AppData\Local\electron-builder\Cache\nsis-3.0.4.1\nsis-3.0.4.1-1mx3n\makensis.exe`
   - Push commit len `main` khong kem tag `v*` se khong kich hoat `.github/workflows/release.yml`. Chi push `git tag vX.Y.Z` khi muon GitHub Actions build `LANStream-Setup-X.Y.Z.exe` + `latest.json` cho Auto-Update.

---

## 2. Ban Do Toan Bo Chuc Nang & Nhung Cho Cam Sua Sai

### He thong con 1: May 1 Phat Tin Hieu (`src/engine.rs`, `src/discovery.rs`, `src/transport.rs`)

- **Chuc nang chinh (`TabMode::Sender`):**
  - Khoi chay `vendor\streamer\sunshine.exe` trong `JobGuard` (`CREATE_NO_WINDOW`) voi cau hinh zero-auth trong `%APPDATA%\LANStream`.
  - Mo `SenderHub`: UDP discovery cong `48195` (`DISCOVERY_PROTO = "lanstream-v1"`), HTTP `/auto-pair` cong `48196` de tu dong ghep cap PIN khong can nhap mat khau/Web UI (tra `409 Conflict` `PAIR_PENDING` khong spam log khi `Moonlight.exe` chua tao xong Yeu cau).
  -Uu tien IP card mang day truoc Wi-Fi khi quang ba (`wired_subnet_priority_beats_recent_wifi_broadcast`), `ReceiverScanner` va `NasScanner` ho tro `seed_ips` (`last_sender_ip`, `record_nas_ip`) + xac minh TCP keep-alive khi Wi-Fi rot Broadcast; `win_native::ensure_tailscale_lan_access` tu phat hien & go chan LAN neu may bat Tailscale Exit Node / Accept Routes.
  - `auto_pair_if_needed` ngat gui PIN ngay khi HTTP `200`, cho `Moonlight.exe pair` thoat han toi da `12s` truoc khi chay `Moonlight.exe list` de khong ghi de `srvcert` rong; `prune_stale_moonlight_hosts_in_file` tu xoa cac host bi ket `srvcert` rong.
  - Tham so phat:
    - `DEFAULT_SUNSHINE_PORT = 47989`, `FALLBACK_SUNSHINE_PORT = 48189`, RTSP `48010`, Video UDP `47998`, Control UDP `47999`, Audio UDP `48000`, `LAN_PACKET_SIZE = 1392`.
    - `capture`: `wgc` (`win_build >= 22621`) hoac `ddx`, giu nguyen tan so quet man hinh goc (300 Hz / 420 Hz), tat Display Device virtualization (`dd_*_option = disabled`).
    - `nvenc`: `nvenc_preset = 1` (P1, 0% CUDA), `nvenc_twopass = disabled`, `nvenc_spatial_aq = disabled`, `nvenc_realtime_hags = enabled`, `nvenc_latency_over_power = enabled`, `nvenc_h264_cavlc = enabled`.
    - Do tre & an toan: `lan_encryption_mode = 0`, `wan_encryption_mode = 0`, `fec_percentage = 10`, `min_threads = 4`, `view_only` (`mouse/keyboard/controller = disabled` de an toan voi Riot Vanguard).
- **Cho cam sua sai:**
  - **Bat buoc giu `av1_mode = 0` trong danh sach cau hinh chung cho MOI GPU** trong `build_sunshine_config`. Neu chi dat cho `nvenc`, Sunshine tren Intel Iris Xe se treo `12-25s` hai lan de do `av1_qsv`, lam qua thoi han khoi dong.
  - Giu deadline cho `/api/apps` trong `SenderSession::start` tu `55s` tro len (`Duration::from_secs(55)`).

### He thong con 2: Headless Moonlight Tap & Shared Memory (`crates/tap/src/lib.rs`, `crates/shm/src/lib.rs`)

- **Chuc nang chinh (`lanstream_tap.dll` -> `vendor\moonlight\discord-rpc.dll`):**
  - Khi `Moonlight.exe` chay o che do Capture Card Ao, DLL proxy `discord-rpc.dll` moc IAT an toan loader-lock (ho tro ca ten ham lan **ordinal**).
  - **Nang cap mang & CPU:** Moc `WS2_32.dll` ordinal `21` (`setsockopt`) de nang `SO_RCVBUF` UDP len `16 MiB` (`UDP_SO_RCVBUF_TARGET = 16 * 1024 * 1024`), nang uu tien `HIGH_PRIORITY_CLASS` + `timeBeginPeriod(1)`, tat `ProcessPowerThrottling` (`EcoQoS`) de ep decode chay tren P-core.
  - **An cua so:** Moc `USER32.dll` (`CreateWindowExW`, `ShowWindow`, `SetForegroundWindow`, `ClipCursor`, `SetCapture`, `SetWindowPos`) + cloaker thread (`alpha = 0`, `WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`).
  - **Tap luong nen, video & am thanh vao SHM (`crates/shm/src/lib.rs`):**
    - `avcodec_send_packet` -> `PacketShmHeader` (`PACKET_SHM_NAME = "Local\\LANStream_VCam_Packet_v2"`, magic `0x4C53_504B` `"LSPK"`, `PACKET_RING_BYTES = 128 MiB`, `MAX_COMPRESSED_PACKET_BYTES = 16 MiB`, timeout `3500 ms`) phuc vu ghi hinh MP4 0% nen lai.
    - `avcodec_receive_frame` / `avcodec_receive_frame_flags` -> chuyen doi nhanh `AV_PIX_FMT_NV12` (`23`), `AV_PIX_FMT_YUV420P` (`0`), `AV_PIX_FMT_YUVJ420P` (`12`), `AV_PIX_FMT_P010LE` (`158`), `AV_PIX_FMT_YUV420P10LE` (`62`), `AV_PIX_FMT_YUV444P`/`YUVJ444P` (`5`/`14`), hoac fallback `av_hwframe_transfer_data` -> ghi vao `VideoShmHeader` 8 khe (`VIDEO_SHM_NAME = "Local\\LANStream_VCam_Video_v2"`, magic `0x4C53_5631` `"LSV1"`, `VIDEO_SLOT_COUNT = 8`, dong bo sang `_v1` 3 khe, ho tro doc zero-copy `with_latest_nv12` + `read_slot_by_seq`) va kich su kien kernel **`Local\LANStream_VCam_FrameReady_v1`** (`FrameReadyEvent`) de danh thuc DirectShow trong `< 0.3 ms`.
    - `SDL_OpenAudioDevice` / `SDL_QueueAudio` -> `AudioShmHeader` (`AUDIO_SHM_NAME = "Local\\LANStream_VCam_Audio_v1"`, magic `0x4C53_4131` `"LSA1"`, `AUDIO_SAMPLE_RATE = 48_000`, `AUDIO_CHANNELS = 2`, ring `AUDIO_RING_FRAMES = 65_536`).
    - Khi `LANSTREAM_CLOAK_WINDOW=1` (Capture Card Ao an cua so), moc bo 6 ham render SDL2 (`SDL_UpdateYUVTexture`, `SDL_UpdateNVTexture`, `SDL_ConvertPixels`, `SDL_RenderClear`, `SDL_RenderCopy`, `SDL_RenderPresent`) tra no-op de bo hoan toan GPU/CPU blit cua so an.
  - `build_moonlight_stream_args` trong `src/engine.rs` truyen `--audio-on-host`, `--no-mute-on-focus-loss`, `--no-vsync`, `--no-frame-pacing`, `--packet-size 1392`, `--capture-system-keys never`, `--no-quit-after`, `--keep-awake`.
- **Cho cam sua sai:**
  - Tuyet doi khong goi `LoadLibrary` trong `DllMain`.
  - Giu `AV_PIX_FMT_YUVJ420P` (`12`) trong nhanh phan mem `process_software_avframe` (neu de lọt xuong `av_hwframe_transfer_data` se loi `rc=-22`, tung xay ra o `v1.2.0`).
  - Giu mac dinh `gpu_hardware_decode = false` (CPU da luong an toan iGPU) + `--no-vsync --no-frame-pacing` tren may thu Intel Iris Xe de tranh xung dot VRAM gay treo `MediaSDK_Server.exe` (`0x887A0005`).

### He thong con 3: Capture Card Ao 64-bit DirectShow (`crates/vcam/src/{lib,com_server,convert,dshow}.rs`)

- **Chuc nang chinh (`lanstream_vcam64.dll`):**
  - **`CLSID_LANSTREAM_VIDEO` (`{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}`):** Filter hon hop giong Capture Card HDMI/USB that, `VIDEO_FRIENDLY_NAME = "LANStream Capture Card"`, dang ky ca `CLSID_VIDEO_INPUT_CATEGORY` voi 2 pin `PIN_CATEGORY_CAPTURE`:
    - `Pin 0 (Video)`: Chi ho tro duy nhat dinh dang `NV12` o `60 FPS` (`VIDEO_CAP_COUNT = 2`: mac dinh `1600x900@60`, tuy chon `1920x1080@60` - khong con `MJPG`/`YUY2`/`RGB32` va tu choi `30`/`120 FPS` trong `parse_video_media_type` de TikTok/OBS khong bao gio chon nham), `IAMStreamConfig`, `IAMVideoProcAmp`, `IKsPropertySet`, `cBuffers = 2` (do tre thap nhat).
    - `Pin 1 (Audio)`: `PIN_CATEGORY_CAPTURE` PCM `16-bit`, `44.1 / 48 kHz`, `1 / 2 kenh` (`AUDIO_CAP_PRESETS`), `IAMStreamConfig`, `IAMBufferNegotiation`. Giup OBS va TikTok LIVE Studio tu nhan ghep am thanh cung thiet bi Capture Card.
  - **`CLSID_LANSTREAM_AUDIO` (`{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}`):** Filter am thanh doc lap dang ky trong `CLSID_AUDIO_INPUT_CATEGORY`.
  - **Vong day Video (`run_video_push_loop`):** Cho bang `FrameReadyEvent`, doc zero-copy truc tiep tu SHM qua `with_latest_nv12` vao buffer `IMediaSample` (chi snapshot 1 lan qua `read_slot_by_seq` khi bat dau giu khung hinh live cuoi `8s` luc mat ket noi), roi ve man hinh cho `640x360` NV12 (scale sang `1600x900` hoac `1920x1080`).
  - **Vong day Audio (`run_audio_push_loop`):** Doc `AudioSmoothState` (dem muc tieu `frames_needed + 960` = `~20 ms`, nguong prime `720` frame = `15 ms`, tu suy giam em khi thieu du lieu) + `adaptive_audio_in_rate` (`47_904..48_096 Hz`) chong troi dong ho, resample sang `44.1 / 48 kHz`.
- **Cho cam sua sai:**
  - **Khong bao gio** xoa Pin 1 (`Audio` `PIN_CATEGORY_CAPTURE`) tren `CLSID_LANSTREAM_VIDEO` vi OBS / TikTok LIVE Studio can pin nay de chon `Audio capture -> LANStream Capture Card`.
  - **Khong bao gio** `taskkill` cac tien trinh cua TikTok (`TikTok LIVE Studio.exe`, `MediaSDK_Server.exe`, `dshow_server.exe`) trong app hay installer `installer.nsi`. `installer.nsi` da co co che xoay ten `.old`..`.old4` cho `lanstream_vcam64.dll` de cai nong ma khong mat luong Live.

### He thong con 3b: Micro ao "Micro May 1" (`src/virtual_mic.rs`, `src/mic_bridge.rs`, `src/win_native.rs`)

- **Muc tieu:** May 2 nhan tieng May 1 va hien voi TikTok LIVE Studio / OBS nhu mot micro that mang ten nguoi dung dat (vd `Mic May 1`), khong con lan voi `CABLE Output (VB-Audio Virtual Cable)`.
- **Vi sao phai dung driver:** Windows Core Audio chi liet ke capture endpoint do driver kernel-mode co chu ky Microsoft tao ra. App user-mode **khong the** tu dang ky mot micro moi; DirectShow filter `CLSID_LANSTREAM_AUDIO` chi OBS thay, TikTok liet ke qua `AudioDeviceEnumeratorWin` nen khong thay. Vi vay phai cai VB-Cable (donationware).
- **Tai/cai trong app (`src/virtual_mic.rs`):**
  - `VB_CABLE_PACK_URLS` chi `https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip` (fallback Pack43); `is_trusted_pack_url` chi cho host `download.vb-audio.com` / `vb-audio.com` (chan `vb-audio.com.evil.example`).
  - Tai bang `win_native::winhttp_download_to_file` -> kiem `PK\x03\x04` -> giai nen bang `tar.exe -xf` (fallback `powershell Expand-Archive`) -> kiem `VBCABLE_Setup_x64.exe` + `vbMmeCable64_win10.inf` + `vbaudio_cable64_win10.sys` + header `MZ` -> `win_native::run_file_elevated` (UAC) mo dung bo cai cua VB-Audio.
  - **Tuyet doi khong** dong goi lai/patch/sua driver: license VB-Audio cho phep phat tan goi "AS IS" va cai im lang, nhung **khong** cho nhung vao quy trinh cai dat cua phan mem khac khi chua co thoa thuan. App chi tai ban goc va chay setup cua tac gia, co ghi cong VB-Audio trong UI.
  - Trang thai: `VirtualMicState::{Ready, DriverInstalledRebootPending, Missing}`; `Missing` -> hien nut **Cai mic ao**; key `HKLM\SOFTWARE\VB-Audio` co nhung chua co endpoint -> can reboot.
- **Doi ten endpoint (`src/win_native.rs`):**
  - `rename_audio_capture_endpoint_by_id` ghi **`PKEY_Device_FriendlyName`** (`{a45c254e-df1c-4efd-8020-67d146a850e0},14`), uu tien `IPropertyStore::SetValue + Commit` (giong Windows Settings, co hieu luc ngay), fallback ghi truc tiep registry.
  - **Khong** ghi `PKEY_Device_DeviceDesc` (pid 2): Windows van ghep `"<desc> (<adapter>)"` nen ten bi lan voi VB.
  - `rename_paired_mic_for_render` ho tro **ca cap chinh lan cap phu** (may chi co 1 cap van doi ten duoc).
  - Chua elevated -> `run_self_elevated(["--mic-render=...", "--set-mic-name=..."])` xin UAC mot lan; `--restore-mic-name` tra ve ten goc.
  - `compose_endpoint_label(desc, iface)` dung chung cho UI va duong khoi phuc.
- **Bridge am thanh (`src/mic_bridge.rs`):** WASAPI render vao cap ao, gain `0..300%` soft-limit, peak meter; dong thoi `set_vcam_pin_muted` de Pin 1 cua Capture Card khong phat trung.
- **Cho cam sua sai:**
  - Khong doi ten micro sang ten lam mat kha nang nhan dien (vd chua `VB-Audio`) neu con phu thuoc `capture_matches_render_adapter` — ham nay match theo **interface** (`{b3f8fa53-...},6`), khong theo ten hien thi, nen doi FriendlyName an toan.
  - Khong auto-rename khi dang chay `--smoke-test` / `--screenshot-test`.

### He thong con 4: Ghi Hinh FHD Khong Gioi Han & Kho Luu Tru NAS (`src/recorder.rs`, `src/fmp4.rs`, `src/aac_mft.rs`, `nas-linux/`)

- **Ghi hinh `0%` nen lai (`Recorder`):**
  - Doc bitstream H.264/HEVC Annex-B tu `Packet_v2` SHM (`src/fmp4.rs` 1 pass + quet byte zero nhanh) + nen am thanh bang Media Foundation hardware `AacEncoder` `CLSID_AAC_MFT_ENCODER` (`192 kbps`, `48 kHz`, AAC-LC, `src/aac_mft.rs`), dong goi thanh `fMP4` phan manh min `~1.0s` (`FMP4_TARGET_FRAG_DUR_90K = 90_000`, `WRITER_BUF_BYTES = 1 MiB`, toi da `64` frame/frag).
  - Tu dong chia file moi o moc `3.8 GB` (`FAT32_MAX_SEGMENT_BYTES = 3_800_000_000`) -> ghi vo han thoi luong; tu dong chot file hoan chinh khi May 1 ngat hoac bam dung.
  - Gioi han cung RAM hang doi ghi `MAX_WRITER_QUEUE_BYTES = 64 MiB` (`QueuedFrag` RAII); neu mang cham se failover sang `%LOCALAPPDATA%\LANStream\Spool`.
  - **Chong tre Wi-Fi (`wifi_zero_lag_spool = true` mac dinh):** Khi dang Live qua Wi-Fi, ghi manh vao SSD cuc bo (`0%` chiem bang thong TX Wi-Fi), chi day len NAS khi ngat ket noi hoac bam nut `"Dong bo NAS"`.
  - Bang thong thu mac dinh **`60 Mbps`** cho ca Wi-Fi va LAN, va khoa cung **`1600x900 @ 60 FPS`** lam mac dinh (chi co them tuy chon `1920x1080 @ 60 FPS`, khoa cung `60 FPS` toan he thong; dai tuy chon `10-500 Mbps` khong khoa, 2 preset 1-click `"Mac dinh 900p"` va `"Full HD 1080p"`, hien canh bao AMBER khi `> 150 Mbps`). UI giam repaint xuong `1 Hz` khi dang stream/ghi hinh.
- **Kho NAS Linux (`192.168.1.200`, `ssh nas`, dich vu `lanstream-nas.service`):**
  - `nas-linux/lanstream_nas_daemon.py` chay thu muc `/DATA/LANStream` (anh xa sang Windows `Z:\LANStream`):
    - TCP ingest `48197` (`PING` va `LSNAS1 <filename>`), queue ghi bat dong bo tren DDR RAM `64 MB` (`INGEST_RAM_MAX_BYTES`), TCP BBR, va gui `DONE <bytes> <filename>\n` sau khi flush xong xuong dia (`finish_nas_tcp_sink` chi xoa Spool sau khi nhan `DONE`).
    - Samba `/etc/samba/smb.conf` tat `smb2 leases = no` (ket hop Win32 `SHChangeNotify` + `/select,` trong app) de Windows Explorer hien ngay tệp moi ma khong ket cache `"This folder is empty."`.
    - UDP discovery `48198` (`lanstream-v1` `NAS_DISCOVER` -> `NAS_HERE`).
    - Web Replay Portal `48199` (`http://192.168.1.200:48199`): HTTP `Range` video goc (`/media/<name>`), bo nho dem RAM nong `/tmp/lanstream-cache` (`DEFAULT_RAM_CACHE_MB = 1500`), proxy N150 QuickSync VAAPI `/dev/dri/renderD128` 6 Mbps (`/preview/<name>`, `/live-lite/<name>`), tu don file cu khi dung luong trong duoi `--min-free-gb 15`.
- **Cho cam sua sai:**
  - Moi bai test ghi hinh hay don dep **tuyet doi khong** duoc xoa cac file `.mp4` da co san trong `Z:\LANStream` hoac `/DATA/LANStream`.

### He thong con 5: Auto-Update GitHub, Telemetry Cloudflare & Giao Dien Graphite (`src/updater.rs`, `src/telemetry.rs`, `cloud-logs-worker/`, `src/theme.rs`, `src/main.rs`, `src/win_native.rs`)

- **Auto-Update (`src/updater.rs`):** Kiem tra GitHub Releases `namhbcf1/lanstream` (`latest.json`), xac minh header `MZ` + SHA-256 pure-Rust, chay installer an `/S` voi tham so cuoi la `/D=<dir>` **khong ngoac kep** (`installer.nsi`).
- **Telemetry & Trang Loi Online (`src/telemetry.rs`, `cloud-logs-worker/src/worker.js`):**
  - Endpoint: `https://lanstream-logs.bangachieu2.workers.dev` (`/api/ingest`, `/api/logs`, `/api/clear`, `/api/health`), Worker `lanstream-logs`, D1 `lanstream-logs-db` (`0237a3a3-712e-4181-9648-6ba8549f6497`).
  - Gom heartbeat may chu + JSONL da tien trinh `%TEMP%\LANStream\diag_events.jsonl` + quet log TikTok (`MediaSDK_Server` `0x887A0005` / `DXGI_ERROR_DEVICE_REMOVED`).
  - D1 co unique index `uq_diag_logs_event(host, ts_ms, source, host_process, event, message)` + `INSERT OR IGNORE` de ngan trung lap khi khoi dong lai re-tail JSONL; API ho tro `?version=...` va `POST /api/clear?keep_version=...`.
- **Giao dien Anti-AI Graphite (`src/theme.rs`, `src/main.rs`, `cloud-logs-worker/src/worker.js`):**
  - Bang mau Graphite `#18191B` / `#1F2023` / `#141517` / `#121315`, nhan xanh thep `#2B6CB0` / `#589DF6`, LED `6x6`, bo goc `0-4px`, khong emoji, khong dau cham giua, khong gach ngang dai co khoang trang.
  - Trong cac cot egui (`ui.columns`), luon goi `ui.set_max_width(ui.available_width())` de tranh tran le ngang o chieu rong `920px`.
  - Co CLI test GUI trong `src/main.rs`: `--smoke-test --status-file=<path>`, `--screenshot-test=<dir>`, `--send-diag-test`, `--mode=sender|receiver|nas`. Vi `#![windows_subsystem = "windows"]` khong cho Console, PowerShell bat buoc goi qua `Start-Process -FilePath ... -ArgumentList ... -Wait -PassThru`.

---

## 3. Ghi Nho Cac Loi Lich Su Da Khac Phuc (Khong Tai Pham)

1. **`TapHwFrameTransferFailed (rc=-22 fmt=12)` (`v1.2.0`):** `AV_PIX_FMT_YUVJ420P` (Full-range JPEG YUV420P) la frame phan mem, da duoc dua vao `process_software_avframe` tu `v1.3.0`.
2. **`VCamPushError hr=0x80004005` & `TikTokMediaSdkCrash 0x887A0005` (`v1.3.0 - v1.4.0`):** Xay ra do xung dot Intel Iris Xe VRAM khi chay bang thong cao + V-Sync + D3D11VA cung luc voi `MediaSDK_Server.exe`. Da xu ly triet de o `v1.4.1` bang `--no-vsync --no-frame-pacing`, `av1_mode = 0`, `100 Mbps` Wi-Fi mac dinh + CPU decode + `wifi_zero_lag_spool` (0% tai phat Wi-Fi khi Live).
3. **Trung lap ban ghi tren trang loi online (`v1.4.0`):** Re-tail `%TEMP%\LANStream\diag_events.jsonl` lam D1 nhan ban ghi cu gap 3-5 lan. Da sua bang unique index `uq_diag_logs_event` + `INSERT OR IGNORE` + bo loc theo phien ban trong `cloud-logs-worker/src/worker.js`.
