#!/usr/bin/env python3
"""LANStream Linux NAS Receiver Daemon and Anti-AI FHD Replay Web Portal.

Protocols:
- UDP discovery (default 48198): answers `lanstream-v1` `NAS_DISCOVER` with `NAS_HERE`.
- TCP ingest (default 48197): handles `PING` and `LSNAS1 <filename>` crash-proof fMP4 streaming.
- HTTP replay portal (default 48199): serves Graphite Anti-AI Web UI, `/api/files`, HTTP Range `/media/<name>`, and `/api/files/<name>` DELETE.
"""

from __future__ import annotations

import argparse
import datetime as dt
import html
import json
import mimetypes
import os
import re
import shutil
import signal
import socket
import socketserver
import sys
import threading
import time
import urllib.parse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

DISCOVERY_PROTO = "lanstream-v1"
SAFE_NAME_RE = re.compile(r'[<>:"/\\|?*\x00-\x1f]')


def now_epoch_ms() -> int:
    return int(time.time() * 1000)


def is_lanstream_mp4_name(name: str) -> bool:
    return (
        bool(name)
        and "/" not in name
        and "\\" not in name
        and ".." not in name
        and name.startswith("LANStream_")
        and name.endswith(".mp4")
    )


def sanitize_vault_filename(raw: str) -> str:
    base = raw.strip().replace("\\", "/").rsplit("/", 1)[-1].strip()
    cleaned = SAFE_NAME_RE.sub("_", base).replace("..", "_").strip()
    if not cleaned:
        stamp = dt.datetime.now().strftime("%Y-%m-%d_%H-%M-%S")
        cleaned = f"LANStream_{stamp}.mp4"
    if not cleaned.startswith("LANStream_"):
        cleaned = f"LANStream_{cleaned}"
    if not cleaned.lower().endswith(".mp4"):
        cleaned = f"{cleaned}.mp4"
    elif not cleaned.endswith(".mp4"):
        cleaned = f"{cleaned[:-4]}.mp4"
    return cleaned


def unique_dest_path(vault_dir: Path, filename: str) -> Path:
    candidate = vault_dir / filename
    if not candidate.exists():
        return candidate
    stem = filename[:-4] if filename.endswith(".mp4") else filename
    for idx in range(1, 10_000):
        alt = vault_dir / f"{stem}_{idx}.mp4"
        if not alt.exists():
            return alt
    return vault_dir / f"{stem}_{now_epoch_ms()}.mp4"


def count_lanstream_mp4_files(vault_dir: Path) -> int:
    try:
        return sum(
            1
            for entry in os.scandir(vault_dir)
            if entry.is_file() and is_lanstream_mp4_name(entry.name)
        )
    except OSError:
        return 0


def query_disk_space(vault_dir: Path) -> tuple[int, int]:
    try:
        usage = shutil.disk_usage(vault_dir)
        return int(usage.free), int(usage.total)
    except OSError:
        return 0, 0


class NasState:
    def __init__(
        self,
        vault_dir: Path,
        host_id: str,
        host_name: str,
        tcp_port: int,
        udp_port: int,
        http_port: int,
        min_free_gb: int,
    ) -> None:
        self.vault_dir = vault_dir.resolve()
        self.host_id = host_id
        self.host_name = host_name
        self.tcp_port = tcp_port
        self.udp_port = udp_port
        self.http_port = http_port
        self.min_free_gb = max(0, int(min_free_gb))
        self.min_free_bytes = self.min_free_gb * 1024 * 1024 * 1024
        self.lock = threading.Lock()
        self.active_streams: dict[str, dict[str, Any]] = {}
        self.stop_event = threading.Event()

    def build_here_payload(self) -> dict[str, Any]:
        free_b, total_b = query_disk_space(self.vault_dir)
        return {
            "ok": True,
            "proto": DISCOVERY_PROTO,
            "type": "NAS_HERE",
            "host_id": self.host_id,
            "host_name": self.host_name,
            "nas_port": self.tcp_port,
            "free_gb": free_b // (1024 * 1024 * 1024),
            "total_gb": total_b // (1024 * 1024 * 1024),
            "file_count": count_lanstream_mp4_files(self.vault_dir),
        }

    def prune_if_needed(self) -> int:
        if self.min_free_bytes <= 0 or not self.vault_dir.exists():
            return 0
        removed = 0
        with self.lock:
            free_now, _ = query_disk_space(self.vault_dir)
            if free_now >= self.min_free_bytes:
                return 0
            active_paths = set(self.active_streams.keys())
            candidates: list[tuple[float, Path]] = []
            try:
                for entry in os.scandir(self.vault_dir):
                    if not entry.is_file() or not is_lanstream_mp4_name(entry.name):
                        continue
                    resolved = str(Path(entry.path).resolve())
                    if resolved in active_paths:
                        continue
                    try:
                        st = entry.stat()
                        candidates.append((st.st_mtime, Path(entry.path)))
                    except OSError:
                        continue
            except OSError:
                return 0

            candidates.sort(key=lambda item: item[0])
            for _, path in candidates:
                free_now, _ = query_disk_space(self.vault_dir)
                if free_now >= self.min_free_bytes:
                    break
                try:
                    path.unlink()
                    removed += 1
                except OSError:
                    continue
        return removed

    def list_files_snapshot(self) -> dict[str, Any]:
        free_b, total_b = query_disk_space(self.vault_dir)
        with self.lock:
            active_copy = {k: dict(v) for k, v in self.active_streams.items()}

        files: list[dict[str, Any]] = []
        try:
            for entry in os.scandir(self.vault_dir):
                if not entry.is_file() or not is_lanstream_mp4_name(entry.name):
                    continue
                try:
                    st = entry.stat()
                except OSError:
                    continue
                resolved = str(Path(entry.path).resolve())
                act = active_copy.get(resolved)
                files.append(
                    {
                        "name": entry.name,
                        "size": int(st.st_size),
                        "mtime_ms": int(st.st_mtime * 1000),
                        "active": act is not None,
                        "peer_ip": act["peer_ip"] if act else "",
                    }
                )
        except OSError:
            pass

        files.sort(key=lambda item: (item["mtime_ms"], item["name"]), reverse=True)
        return {
            "ok": True,
            "host_id": self.host_id,
            "host_name": self.host_name,
            "vault_dir": str(self.vault_dir),
            "smb_unc": r"\\192.168.1.200\NAS\LANStream",
            "mapped_drive": r"Z:\LANStream",
            "nas_port": self.tcp_port,
            "http_port": self.http_port,
            "free_bytes": free_b,
            "total_bytes": total_b,
            "min_free_gb": self.min_free_gb,
            "active_count": len(active_copy),
            "files": files,
        }


def read_command_line(sock: socket.socket) -> str | None:
    line = bytearray()
    while len(line) < 512:
        chunk = sock.recv(1)
        if not chunk:
            break
        b = chunk[0]
        if b == 10:  # '\n'
            break
        if b != 13:  # '\r'
            line.append(b)
    if not line:
        return None
    return line.decode("utf-8", errors="replace")


class NasTcpServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], state: NasState) -> None:
        self.nas_state = state
        super().__init__(server_address, NasTcpHandler)


class NasTcpHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        sock: socket.socket = self.request
        state: NasState = self.server.nas_state  # type: ignore[attr-defined]
        peer_ip = str(self.client_address[0])
        sock.settimeout(2.0)

        try:
            cmd = read_command_line(sock)
        except OSError:
            return
        if not cmd:
            return

        if cmd == "PING":
            payload = (json.dumps(state.build_here_payload()) + "\n").encode("utf-8")
            try:
                sock.sendall(payload)
            except OSError:
                pass
            return

        if not cmd.startswith("LSNAS1 "):
            try:
                sock.sendall(b"ERR unknown command\n")
            except OSError:
                pass
            return

        raw_name = cmd[len("LSNAS1 ") :]
        clean_name = sanitize_vault_filename(raw_name)
        state.vault_dir.mkdir(parents=True, exist_ok=True)
        state.prune_if_needed()

        with state.lock:
            dest_path = unique_dest_path(state.vault_dir, clean_name)
            abs_key = str(dest_path.resolve())
            try:
                fh = open(dest_path, "wb", buffering=262144)
            except OSError as exc:
                try:
                    sock.sendall(f"ERR create file failed: {exc}\n".encode("utf-8"))
                except OSError:
                    pass
                return
            state.active_streams[abs_key] = {
                "name": dest_path.name,
                "bytes": 0,
                "started_ms": now_epoch_ms(),
                "peer_ip": peer_ip,
            }

        bytes_written = 0
        since_flush = 0
        since_prune = 0

        try:
            sock.sendall(b"OK\n")
            sock.settimeout(2.0)
            while not state.stop_event.is_set():
                try:
                    chunk = sock.recv(65536)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                fh.write(chunk)
                n = len(chunk)
                bytes_written += n
                since_flush += n
                since_prune += n
                with state.lock:
                    if abs_key in state.active_streams:
                        state.active_streams[abs_key]["bytes"] = bytes_written
                if since_flush >= 2 * 1024 * 1024:
                    fh.flush()
                    since_flush = 0
                if since_prune >= 64 * 1024 * 1024:
                    state.prune_if_needed()
                    since_prune = 0
        finally:
            try:
                fh.flush()
            except OSError:
                pass
            try:
                fh.close()
            except OSError:
                pass
            with state.lock:
                state.active_streams.pop(abs_key, None)
            if bytes_written == 0:
                try:
                    dest_path.unlink(missing_ok=True)
                except OSError:
                    pass
            else:
                try:
                    os.chmod(dest_path, 0o664)
                except OSError:
                    pass


def run_udp_discovery_loop(state: NasState) -> None:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    sock.settimeout(0.5)
    sock.bind(("0.0.0.0", state.udp_port))
    last_bcast = 0.0

    try:
        while not state.stop_event.is_set():
            now_mono = time.monotonic()
            if now_mono - last_bcast >= 2.0:
                last_bcast = now_mono
                pkt = json.dumps(state.build_here_payload()).encode("utf-8")
                try:
                    sock.sendto(pkt, ("255.255.255.255", state.udp_port))
                except OSError:
                    pass
            try:
                data, src = sock.recvfrom(2048)
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                msg = json.loads(data.decode("utf-8", errors="replace"))
            except ValueError:
                continue
            if (
                isinstance(msg, dict)
                and msg.get("proto") == DISCOVERY_PROTO
                and msg.get("type") == "NAS_DISCOVER"
            ):
                reply = json.dumps(state.build_here_payload()).encode("utf-8")
                try:
                    sock.sendto(reply, src)
                except OSError:
                    pass
    finally:
        try:
            sock.close()
        except OSError:
            pass


REPLAY_HTML = r"""<!DOCTYPE html>
<html lang="vi">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>LANStream NAS Replay</title>
<style>
  :root {
    --deck: #121315;
    --bg: #18191B;
    --pane: #1F2023;
    --well: #141517;
    --hair: #2C2E33;
    --fg: #E6E8EB;
    --fg-dim: #9EA4AE;
    --fg-mute: #6E7681;
    --accent: #2B6CB0;
    --accent-bar: #589DF6;
    --ok: #3BA55D;
    --warn: #D4942A;
    --err: #D84545;
    --font-ui: "Segoe UI", system-ui, -apple-system, sans-serif;
    --font-mono: "Cascadia Mono", "Consolas", "Liberation Mono", monospace;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0;
    padding: 0;
    background: var(--bg);
    color: var(--fg);
    font-family: var(--font-ui);
    font-size: 13px;
    line-height: 1.4;
  }
  .topbar {
    height: 40px;
    background: var(--deck);
    border-bottom: 1px solid var(--hair);
    padding: 0 14px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }
  .top-left, .top-right {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .led {
    width: 6px;
    height: 6px;
    border-radius: 1px;
    background: var(--ok);
    flex-shrink: 0;
  }
  .led.warn { background: var(--warn); }
  .led.err { background: var(--err); }
  .brand {
    font-weight: 600;
    font-size: 13px;
    color: var(--fg);
  }
  .meta-tag {
    background: var(--pane);
    border: 1px solid var(--hair);
    border-radius: 3px;
    padding: 2px 7px;
    font-family: var(--font-mono);
    font-size: 11px;
    font-variant-numeric: tabular-nums;
    color: var(--fg-dim);
  }
  .btn {
    background: var(--pane);
    color: var(--fg);
    border: 1px solid var(--hair);
    border-radius: 3px;
    padding: 5px 11px;
    font-size: 12px;
    font-family: var(--font-ui);
    cursor: pointer;
    text-decoration: none;
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .btn:hover:not(:disabled) { border-color: var(--fg-mute); }
  .btn:disabled { opacity: 0.45; cursor: not-allowed; }
  .btn-primary {
    background: var(--accent);
    border-color: var(--accent);
    color: #FFFFFF;
    font-weight: 600;
  }
  .btn-primary:hover:not(:disabled) { border-color: var(--accent-bar); }
  .btn-danger {
    background: var(--pane);
    border-color: var(--err);
    color: #F3A6A6;
  }
  .btn-sm { padding: 3px 8px; font-size: 11.5px; }
  .btn-rate.active {
    border-top: 2px solid var(--accent-bar);
    color: var(--fg);
    background: var(--well);
  }
  .wrap {
    max-width: 1440px;
    margin: 0 auto;
    padding: 12px 14px;
    display: grid;
    grid-template-columns: minmax(0, 1.35fr) minmax(340px, 1fr);
    gap: 12px;
  }
  @media (max-width: 980px) {
    .wrap { grid-template-columns: 1fr; }
  }
  .pane {
    background: var(--pane);
    border: 1px solid var(--hair);
    border-radius: 3px;
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  .pane-head {
    padding: 8px 11px;
    border-bottom: 1px solid var(--hair);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .pane-title {
    font-weight: 600;
    font-size: 12.5px;
    color: var(--fg);
  }
  .pane-sub {
    font-family: var(--font-mono);
    font-size: 11px;
    font-variant-numeric: tabular-nums;
    color: var(--fg-dim);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .video-well {
    background: var(--well);
    border-bottom: 1px solid var(--hair);
    position: relative;
    aspect-ratio: 16 / 9;
    display: flex;
    align-items: center;
    justify-content: center;
  }
  video {
    width: 100%;
    height: 100%;
    display: block;
    background: #0D0E10;
  }
  .empty-well {
    color: var(--fg-dim);
    font-family: var(--font-mono);
    font-size: 12px;
    padding: 16px;
    text-align: center;
  }
  .ctrl-bar {
    padding: 9px 11px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    border-bottom: 1px solid var(--hair);
  }
  .ctrl-group {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
  }
  .kv-row {
    padding: 8px 11px;
    display: flex;
    flex-wrap: wrap;
    gap: 16px;
    font-family: var(--font-mono);
    font-size: 11px;
    font-variant-numeric: tabular-nums;
    color: var(--fg-dim);
  }
  .search-bar {
    padding: 8px 11px;
    border-bottom: 1px solid var(--hair);
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .input {
    width: 100%;
    background: var(--well);
    color: var(--fg);
    border: 1px solid var(--hair);
    border-radius: 3px;
    padding: 5px 8px;
    font-family: var(--font-mono);
    font-size: 12px;
    outline: none;
  }
  .input:focus { border-color: var(--accent-bar); }
  .table-scroll {
    max-height: 540px;
    overflow-y: auto;
    background: var(--well);
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  th {
    position: sticky;
    top: 0;
    background: var(--pane);
    color: var(--fg-mute);
    font-size: 11px;
    font-weight: 600;
    text-align: left;
    padding: 6px 10px;
    border-bottom: 1px solid var(--hair);
  }
  td {
    padding: 7px 10px;
    border-bottom: 1px solid var(--hair);
    vertical-align: middle;
  }
  tr.file-row { cursor: pointer; }
  tr.file-row:hover { background: #1C1E22; }
  tr.file-row.selected {
    background: #1B2533;
    box-shadow: inset 2px 0 0 var(--accent-bar);
  }
  .mono {
    font-family: var(--font-mono);
    font-size: 11.5px;
  }
  .state-cell {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-family: var(--font-mono);
    font-size: 11px;
  }
  .err-banner {
    margin: 10px 14px 0 14px;
    background: var(--pane);
    border: 1px solid var(--err);
    border-radius: 3px;
    padding: 6px 10px;
    color: #F3A6A6;
    font-size: 12px;
    display: none;
  }
</style>
</head>
<body>
  <header class="topbar">
    <div class="top-left">
      <span id="topLed" class="led"></span>
      <span class="brand">LANStream NAS Replay</span>
      <span id="hostTag" class="meta-tag">NAS-N150</span>
      <span id="smbTag" class="meta-tag">Z:\LANStream | \\192.168.1.200\NAS\LANStream</span>
    </div>
    <div class="top-right">
      <span id="diskTag" class="meta-tag">Dung lượng: --</span>
      <span id="streamTag" class="meta-tag">Đang chờ luồng</span>
      <button id="refreshBtn" class="btn btn-sm" type="button">Làm mới</button>
    </div>
  </header>

  <div id="errBanner" class="err-banner"></div>

  <main class="wrap">
    <section class="pane">
      <div class="pane-head">
        <span id="curTitle" class="pane-title">Trình xem lại FHD 60FPS</span>
        <span id="curMeta" class="pane-sub">Chọn tệp MP4 ở bảng bên phải</span>
      </div>
      <div class="video-well">
        <video id="player" controls preload="metadata" style="display:none;"></video>
        <div id="emptyPlayer" class="empty-well">Chưa có bản ghi được chọn. Khi Máy 2 bắt đầu thu, file MP4 chuẩn FHD sẽ tự động hiện tại đây.</div>
      </div>
      <div class="ctrl-bar">
        <div class="ctrl-group">
          <button id="seekBackBtn" class="btn btn-sm" type="button" disabled>-10s</button>
          <button id="seekFwdBtn" class="btn btn-sm" type="button" disabled>+10s</button>
          <button class="btn btn-sm btn-rate" data-rate="0.5" type="button">0.5x</button>
          <button class="btn btn-sm btn-rate active" data-rate="1" type="button">1.0x</button>
          <button class="btn btn-sm btn-rate" data-rate="1.5" type="button">1.5x</button>
          <button class="btn btn-sm btn-rate" data-rate="2" type="button">2.0x</button>
        </div>
        <div class="ctrl-group">
          <a id="dlBtn" class="btn btn-primary btn-sm" href="#" download style="pointer-events:none;opacity:0.45;">Tải MP4 gốc</a>
          <button id="delBtn" class="btn btn-danger btn-sm" type="button" disabled>Xóa bản ghi</button>
        </div>
      </div>
      <div class="kv-row">
        <span id="vaultPathText">Thư mục NAS: /DATA/LANStream</span>
        <span id="prunePolicyText">Tự dọn dung lượng dưới: 15 GB</span>
      </div>
    </section>

    <section class="pane">
      <div class="pane-head">
        <span class="pane-title">Kho Video Đã Lưu</span>
        <span id="fileCountTag" class="pane-sub">0 tệp</span>
      </div>
      <div class="search-bar">
        <input id="filterInput" class="input" type="text" placeholder="Lọc theo tên tệp (VD: 2026-12-15)...">
      </div>
      <div class="table-scroll">
        <table>
          <thead>
            <tr>
              <th>Tên tệp MP4</th>
              <th>Kích thước</th>
              <th>Cập nhật</th>
              <th>Trạng thái</th>
            </tr>
          </thead>
          <tbody id="fileRows">
            <tr><td colspan="4" class="empty-well">Đang tải danh sách...</td></tr>
          </tbody>
        </table>
      </div>
    </section>
  </main>

<script>
(() => {
  const player = document.getElementById("player");
  const emptyPlayer = document.getElementById("emptyPlayer");
  const curTitle = document.getElementById("curTitle");
  const curMeta = document.getElementById("curMeta");
  const dlBtn = document.getElementById("dlBtn");
  const delBtn = document.getElementById("delBtn");
  const seekBackBtn = document.getElementById("seekBackBtn");
  const seekFwdBtn = document.getElementById("seekFwdBtn");
  const filterInput = document.getElementById("filterInput");
  const fileRows = document.getElementById("fileRows");
  const fileCountTag = document.getElementById("fileCountTag");
  const hostTag = document.getElementById("hostTag");
  const diskTag = document.getElementById("diskTag");
  const streamTag = document.getElementById("streamTag");
  const topLed = document.getElementById("topLed");
  const vaultPathText = document.getElementById("vaultPathText");
  const prunePolicyText = document.getElementById("prunePolicyText");
  const errBanner = document.getElementById("errBanner");
  const refreshBtn = document.getElementById("refreshBtn");
  const rateBtns = Array.from(document.querySelectorAll(".btn-rate"));

  let latestFiles = [];
  let selectedName = null;
  let currentRate = 1;

  function fmtBytes(n) {
    if (n >= 1073741824) return (n / 1073741824).toFixed(2) + " GB";
    if (n >= 1048576) return (n / 1048576).toFixed(1) + " MB";
    if (n >= 1024) return (n / 1024).toFixed(0) + " KB";
    return n + " B";
  }

  function fmtTime(ms) {
    const d = new Date(ms);
    const pad = (v) => String(v).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
  }

  function showErr(msg) {
    if (!msg) {
      errBanner.style.display = "none";
      errBanner.textContent = "";
    } else {
      errBanner.style.display = "block";
      errBanner.textContent = msg;
    }
  }

  function selectFile(file, loadVideo) {
    if (!file) {
      selectedName = null;
      player.pause();
      player.removeAttribute("src");
      player.load();
      player.style.display = "none";
      emptyPlayer.style.display = "block";
      curTitle.textContent = "Trình xem lại FHD 60FPS";
      curMeta.textContent = "Chọn tệp MP4 ở bảng bên phải";
      dlBtn.style.pointerEvents = "none";
      dlBtn.style.opacity = "0.45";
      dlBtn.setAttribute("href", "#");
      delBtn.disabled = true;
      seekBackBtn.disabled = true;
      seekFwdBtn.disabled = true;
      renderTable();
      return;
    }

    const nameChanged = selectedName !== file.name;
    selectedName = file.name;
    curTitle.textContent = file.name;
    curMeta.textContent = `${fmtBytes(file.size)} | ${fmtTime(file.mtime_ms)}${file.active ? " | ĐANG GHI TRỰC TIẾP" : ""}`;
    dlBtn.href = `/media/${encodeURIComponent(file.name)}?download=1`;
    dlBtn.setAttribute("download", file.name);
    dlBtn.style.pointerEvents = "auto";
    dlBtn.style.opacity = "1";
    delBtn.disabled = Boolean(file.active);
    seekBackBtn.disabled = false;
    seekFwdBtn.disabled = false;

    if (loadVideo || nameChanged) {
      player.style.display = "block";
      emptyPlayer.style.display = "none";
      player.src = `/media/${encodeURIComponent(file.name)}`;
      player.playbackRate = currentRate;
    }
    renderTable();
  }

  function renderTable() {
    const q = filterInput.value.trim().toLowerCase();
    const filtered = q
      ? latestFiles.filter((f) => f.name.toLowerCase().includes(q))
      : latestFiles;

    let totalBytes = 0;
    for (const f of latestFiles) totalBytes += f.size;
    fileCountTag.textContent = `${filtered.length} / ${latestFiles.length} tệp | ${fmtBytes(totalBytes)}`;

    if (filtered.length === 0) {
      fileRows.innerHTML = '<tr><td colspan="4" class="empty-well">Không có tệp LANStream_*.mp4 khớp bộ lọc.</td></tr>';
      return;
    }

    fileRows.innerHTML = "";
    for (const f of filtered) {
      const tr = document.createElement("tr");
      tr.className = "file-row" + (f.name === selectedName ? " selected" : "");

      const tdName = document.createElement("td");
      tdName.className = "mono";
      tdName.textContent = f.name;

      const tdSize = document.createElement("td");
      tdSize.className = "mono";
      tdSize.textContent = fmtBytes(f.size);

      const tdTime = document.createElement("td");
      tdTime.className = "mono";
      tdTime.textContent = fmtTime(f.mtime_ms);

      const tdState = document.createElement("td");
      const wrapState = document.createElement("span");
      wrapState.className = "state-cell";
      const led = document.createElement("span");
      led.className = f.active ? "led warn" : "led";
      const lbl = document.createElement("span");
      lbl.textContent = f.active ? "ĐANG GHI" : "HOÀN TẤT";
      wrapState.appendChild(led);
      wrapState.appendChild(lbl);
      tdState.appendChild(wrapState);

      tr.appendChild(tdName);
      tr.appendChild(tdSize);
      tr.appendChild(tdTime);
      tr.appendChild(tdState);
      tr.addEventListener("click", () => selectFile(f, true));
      fileRows.appendChild(tr);
    }
  }

  async function refreshList() {
    try {
      const res = await fetch("/api/files", { cache: "no-store" });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const data = await res.json();
      showErr("");

      hostTag.textContent = `${data.host_name} :${data.nas_port}`;
      diskTag.textContent = `Trống: ${fmtBytes(data.free_bytes)} / ${fmtBytes(data.total_bytes)}`;
      vaultPathText.textContent = `Thư mục NAS: ${data.vault_dir}`;
      prunePolicyText.textContent =
        data.min_free_gb > 0
          ? `Tự dọn dưới ngưỡng: ${data.min_free_gb} GB`
          : "Tự dọn: Tắt";

      if (data.active_count > 0) {
        topLed.className = "led warn";
        streamTag.textContent = `Đang ghi ${data.active_count} luồng`;
      } else {
        topLed.className = "led";
        streamTag.textContent = `${data.files.length} bản ghi sẵn sàng`;
      }

      latestFiles = data.files || [];
      if (selectedName) {
        const cur = latestFiles.find((f) => f.name === selectedName);
        if (cur) {
          curMeta.textContent = `${fmtBytes(cur.size)} | ${fmtTime(cur.mtime_ms)}${cur.active ? " | ĐANG GHI TRỰC TIẾP" : ""}`;
          delBtn.disabled = Boolean(cur.active);
        } else {
          selectFile(latestFiles[0] || null, Boolean(latestFiles[0]));
          return;
        }
      } else if (latestFiles.length > 0) {
        selectFile(latestFiles[0], true);
        return;
      }
      renderTable();
    } catch (err) {
      topLed.className = "led err";
      showErr("Không kết nối được tới dịch vụ NAS: " + err.message);
    }
  }

  seekBackBtn.addEventListener("click", () => {
    if (!Number.isNaN(player.currentTime)) {
      player.currentTime = Math.max(0, player.currentTime - 10);
    }
  });
  seekFwdBtn.addEventListener("click", () => {
    if (!Number.isNaN(player.currentTime)) {
      player.currentTime = player.currentTime + 10;
    }
  });
  for (const btn of rateBtns) {
    btn.addEventListener("click", () => {
      currentRate = Number(btn.dataset.rate || "1");
      player.playbackRate = currentRate;
      for (const b of rateBtns) b.classList.toggle("active", b === btn);
    });
  }
  delBtn.addEventListener("click", async () => {
    if (!selectedName) return;
    if (!window.confirm(`Xóa bản ghi ${selectedName} khỏi NAS?`)) return;
    try {
      const res = await fetch(`/api/files/${encodeURIComponent(selectedName)}`, {
        method: "DELETE",
      });
      const body = await res.json();
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      selectedName = null;
      await refreshList();
    } catch (err) {
      showErr("Xóa thất bại: " + err.message);
    }
  });
  filterInput.addEventListener("input", renderTable);
  refreshBtn.addEventListener("click", refreshList);

  refreshList();
  window.setInterval(refreshList, 3000);
})();
</script>
</body>
</html>
"""


def parse_byte_range(range_hdr: str, total_size: int) -> tuple[int, int] | None:
    if not range_hdr.lower().startswith("bytes=") or total_size <= 0:
        return None
    spec = range_hdr[6:].split(",", 1)[0].strip()
    if "-" not in spec:
        return None
    start_s, end_s = spec.split("-", 1)
    start_s = start_s.strip()
    end_s = end_s.strip()
    if not start_s:
        try:
            suffix = int(end_s)
        except ValueError:
            return None
        if suffix <= 0:
            return None
        start = max(0, total_size - suffix)
        end = total_size - 1
        return start, end
    try:
        start = int(start_s)
        end = int(end_s) if end_s else total_size - 1
    except ValueError:
        return None
    if start < 0 or start >= total_size:
        return None
    end = min(end, total_size - 1)
    if end < start:
        return None
    return start, end


class NasHttpServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], state: NasState) -> None:
        self.nas_state = state
        super().__init__(server_address, NasHttpHandler)


class NasHttpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:
        return

    def _send_json(self, code: int, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(raw)

    def _resolve_media_path(self, encoded_name: str) -> Path | None:
        state: NasState = self.server.nas_state  # type: ignore[attr-defined]
        raw = urllib.parse.unquote(encoded_name.split("?", 1)[0])
        base = os.path.basename(raw)
        if not is_lanstream_mp4_name(base):
            return None
        candidate = (state.vault_dir / base).resolve()
        vault_root = state.vault_dir.resolve()
        if candidate.parent != vault_root:
            return None
        return candidate

    def do_HEAD(self) -> None:
        self._handle_get_or_head(send_body=False)

    def do_GET(self) -> None:
        self._handle_get_or_head(send_body=True)

    def _handle_get_or_head(self, send_body: bool) -> None:
        state: NasState = self.server.nas_state  # type: ignore[attr-defined]
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path

        if path == "/" or path == "/index.html":
            raw = REPLAY_HTML.encode("utf-8")
            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if send_body:
                self.wfile.write(raw)
            return

        if path == "/api/files":
            self._send_json(HTTPStatus.OK, state.list_files_snapshot())
            return

        if path.startswith("/media/"):
            rel = path[len("/media/") :]
            target = self._resolve_media_path(rel)
            if target is None or not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Khong tim thay tep MP4"})
                return

            try:
                total_size = target.stat().st_size
            except OSError:
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Tep khong kha dung"})
                return

            qs = urllib.parse.parse_qs(parsed.query)
            is_download = qs.get("download", ["0"])[0] == "1"
            range_hdr = self.headers.get("Range")

            start = 0
            end = max(0, total_size - 1)
            status = HTTPStatus.OK

            if range_hdr:
                byte_range = parse_byte_range(range_hdr, total_size)
                if byte_range is None:
                    self.send_response(HTTPStatus.REQUESTED_RANGE_NOT_SATISFIABLE)
                    self.send_header("Content-Range", f"bytes */{total_size}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                start, end = byte_range
                status = HTTPStatus.PARTIAL_CONTENT

            content_len = (end - start + 1) if total_size > 0 else 0
            ctype, _ = mimetypes.guess_type(target.name)
            self.send_response(status)
            self.send_header("Content-Type", ctype or "video/mp4")
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Length", str(content_len))
            if status == HTTPStatus.PARTIAL_CONTENT:
                self.send_header("Content-Range", f"bytes {start}-{end}/{total_size}")
            if is_download:
                safe_disp = html.escape(target.name, quote=True)
                self.send_header("Content-Disposition", f'attachment; filename="{safe_disp}"')
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

            if not send_body or content_len == 0:
                return

            try:
                with open(target, "rb") as fh:
                    fh.seek(start)
                    remaining = content_len
                    while remaining > 0:
                        chunk = fh.read(min(65536, remaining))
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                        remaining -= len(chunk)
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            return

        self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Khong tim thay duong dan"})

    def do_DELETE(self) -> None:
        self._handle_delete()

    def do_POST(self) -> None:
        parsed = urllib.parse.urlsplit(self.path)
        if parsed.path.startswith("/api/delete/"):
            self._handle_delete(prefix="/api/delete/")
            return
        self._send_json(HTTPStatus.METHOD_NOT_ALLOWED, {"ok": False, "error": "Method not allowed"})

    def _handle_delete(self, prefix: str = "/api/files/") -> None:
        state: NasState = self.server.nas_state  # type: ignore[attr-defined]
        parsed = urllib.parse.urlsplit(self.path)
        if not parsed.path.startswith(prefix):
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Invalid delete path"})
            return

        target = self._resolve_media_path(parsed.path[len(prefix) :])
        if target is None:
            self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": "Chi duoc xoa tep LANStream_*.mp4"})
            return

        abs_key = str(target.resolve())
        with state.lock:
            if abs_key in state.active_streams:
                self._send_json(
                    HTTPStatus.CONFLICT,
                    {"ok": False, "error": "Tep dang duoc ghi truc tiep, khong the xoa."},
                )
                return
            if not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Tep khong ton tai"})
                return
            try:
                target.unlink()
            except OSError as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"ok": False, "error": str(exc)})
                return

        self._send_json(HTTPStatus.OK, {"ok": True, "deleted": target.name})


def main() -> int:
    parser = argparse.ArgumentParser(description="LANStream Linux NAS Receiver + Web Replay Portal")
    parser.add_argument("--dir", default="/DATA/LANStream", help="Vault directory for MP4 files")
    parser.add_argument("--host-name", default="NAS-N150", help="Advertised NAS name")
    parser.add_argument("--host-id", default="nas-192-168-1-200", help="Unique host ID")
    parser.add_argument("--tcp-port", type=int, default=48197, help="LSNAS1 TCP receiver port")
    parser.add_argument("--udp-port", type=int, default=48198, help="UDP discovery port")
    parser.add_argument("--http-port", type=int, default=48199, help="HTTP Replay portal port")
    parser.add_argument("--min-free-gb", type=int, default=15, help="Auto-prune threshold in GB (0=off)")
    args = parser.parse_args()

    vault_dir = Path(args.dir)
    vault_dir.mkdir(parents=True, exist_ok=True)

    state = NasState(
        vault_dir=vault_dir,
        host_id=args.host_id,
        host_name=args.host_name,
        tcp_port=args.tcp_port,
        udp_port=args.udp_port,
        http_port=args.http_port,
        min_free_gb=args.min_free_gb,
    )

    tcp_srv = NasTcpServer(("0.0.0.0", args.tcp_port), state)
    http_srv = NasHttpServer(("0.0.0.0", args.http_port), state)

    threads = [
        threading.Thread(target=run_udp_discovery_loop, args=(state,), name="nas-udp", daemon=True),
        threading.Thread(target=tcp_srv.serve_forever, name="nas-tcp", daemon=True),
        threading.Thread(target=http_srv.serve_forever, name="nas-http", daemon=True),
    ]
    for t in threads:
        t.start()

    print(
        f"LANStream NAS listening: dir={state.vault_dir} tcp={args.tcp_port} udp={args.udp_port} http={args.http_port} min_free_gb={args.min_free_gb}",
        flush=True,
    )

    def handle_sig(_signum: int, _frame: Any) -> None:
        state.stop_event.set()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)

    try:
        while not state.stop_event.wait(0.5):
            pass
    finally:
        state.stop_event.set()
        tcp_srv.shutdown()
        tcp_srv.server_close()
        http_srv.shutdown()
        http_srv.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
