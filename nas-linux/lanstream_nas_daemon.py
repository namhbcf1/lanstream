#!/usr/bin/env python3
"""LANStream Linux NAS Receiver Daemon, DDR RAM Cache, and QuickSync Replay Portal.

Protocols:
- UDP discovery (default 48198): answers `lanstream-v1` `NAS_DISCOVER` with `NAS_HERE`.
- TCP ingest (default 48197): handles `PING` and `LSNAS1 <filename>` with a 64 MB in-RAM async
  write-behind queue + sequential NVMe flusher so up to 500 Mbps Wi-Fi/LAN streams never stall.
- HTTP replay portal (default 48199): serves Graphite Anti-AI Web UI, `/api/files`, RAM-cached
  Intel N150 QuickSync 6 Mbps proxies (`/preview/<name>`), real-time QuickSync VAAPI streams
  (`/live-lite/<name>`), HTTP Range `/media/<name>`, and `/api/files/<name>` DELETE.
"""

from __future__ import annotations

import argparse
from collections import deque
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
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

DISCOVERY_PROTO = "lanstream-v1"
VAAPI_DEVICE = "/dev/dri/renderD128"
SAFE_NAME_RE = re.compile(r'[<>:"/\\|?*\x00-\x1f]')

INGEST_RECV_BYTES = 262_144
INGEST_RAM_MAX_BYTES = 64 * 1024 * 1024
INGEST_FLUSH_BYTES = 2 * 1024 * 1024
DEFAULT_RAM_CACHE_MB = 1500
RAM_HOT_MAX_SINGLE_BYTES = 512 * 1024 * 1024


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


def read_tcp_congestion_control() -> str:
    try:
        return Path("/proc/sys/net/ipv4/tcp_congestion_control").read_text(encoding="utf-8").strip()
    except OSError:
        return "cubic"


def has_ffmpeg_cli() -> bool:
    return shutil.which("ffmpeg") is not None


def has_vaapi_transcode() -> bool:
    return has_ffmpeg_cli() and os.path.exists(VAAPI_DEVICE)


def is_fragmented_mp4(src_path: Path) -> bool:
    try:
        sz = src_path.stat().st_size
        if sz < 64:
            return False
        with open(src_path, "rb") as fh:
            pos = 0
            checked = 0
            while pos + 8 <= sz and checked < 32:
                hdr = fh.read(8)
                if len(hdr) < 8:
                    break
                bsz, btype = struct.unpack(">I4s", hdr)
                if btype == b"moof":
                    return True
                if bsz == 1:
                    ext = fh.read(8)
                    if len(ext) < 8:
                        break
                    bsz = struct.unpack(">Q", ext)[0]
                    if bsz < 16:
                        break
                elif bsz == 0:
                    break
                elif bsz < 8:
                    break
                pos += bsz
                checked += 1
                fh.seek(pos)
    except OSError:
        return False
    return False


def preview_filename_for(master_name: str) -> str:
    stem = master_name[:-4] if master_name.endswith(".mp4") else master_name
    return f"{stem}.preview.mp4"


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
        ram_cache_dir: Path,
        ram_cache_limit_mb: int,
        library_dir: Path | None = None,
    ) -> None:
        self.vault_dir = vault_dir.resolve()
        self.preview_dir = self.vault_dir / ".preview"
        # Dedicated video library root (separate disk/share on the NAS when available).
        # `Unedited` receives raw LANStream captures via LANSAS2; `Edited` is for exports.
        self.library_dir = Path(library_dir).resolve() if library_dir else None
        self.ram_cache_root = ram_cache_dir.resolve()
        self.ram_hot_dir = self.ram_cache_root / "hot"
        self.ram_work_dir = self.ram_cache_root / "work"
        self.ram_cache_limit_bytes = max(128, int(ram_cache_limit_mb)) * 1024 * 1024
        self.host_id = host_id
        self.host_name = host_name
        self.tcp_port = tcp_port
        self.udp_port = udp_port
        self.http_port = http_port
        self.min_free_gb = max(0, int(min_free_gb))
        self.min_free_bytes = self.min_free_gb * 1024 * 1024 * 1024
        self.ffmpeg_ready = has_ffmpeg_cli()
        self.hw_transcode = has_vaapi_transcode()
        self.tcp_cc = read_tcp_congestion_control()
        self.lock = threading.Lock()
        self.active_streams: dict[str, dict[str, Any]] = {}
        self.preview_cond = threading.Condition()
        self.preview_queue: deque[str] = deque()
        self.preview_pending: set[str] = set()
        self.preview_building_name: str | None = None
        self.stop_event = threading.Event()

        self.preview_dir.mkdir(parents=True, exist_ok=True)
        self.ram_hot_dir.mkdir(parents=True, exist_ok=True)
        self.ram_work_dir.mkdir(parents=True, exist_ok=True)

    def master_path(self, master_name: str) -> Path:
        return self.vault_dir / master_name

    def library_root(self, category: str) -> Path:
        """Returns the `Unedited` or `Edited` library root on the dedicated video volume."""
        base = self.library_dir if self.library_dir is not None else self.vault_dir
        return base / _safe_transfer_category(category)

    def library_snapshot(self) -> dict[str, Any]:
        base = self.library_dir if self.library_dir is not None else self.vault_dir
        free_b, total_b = query_disk_space(base if base.exists() else self.vault_dir)
        cats: dict[str, Any] = {}
        for name in ("Unedited", "Edited"):
            root = base / name
            count = 0
            bytes_total = 0
            try:
                for entry in os.scandir(root):
                    if entry.is_file() and is_lanstream_mp4_name(entry.name):
                        count += 1
                        try:
                            bytes_total += entry.stat().st_size
                        except OSError:
                            pass
            except OSError:
                pass
            cats[name] = {"path": str(root), "files": count, "bytes": bytes_total}
        return {
            "ok": True,
            "library_dir": str(base),
            "free_bytes": free_b,
            "total_bytes": total_b,
            "categories": cats,
        }

    def disk_preview_path(self, master_name: str) -> Path:
        return self.preview_dir / preview_filename_for(master_name)

    def ram_hot_path(self, master_name: str) -> Path:
        return self.ram_hot_dir / preview_filename_for(master_name)

    def remove_preview_artifacts(self, master_name: str) -> None:
        pname = preview_filename_for(master_name)
        for p in (
            self.vault_dir / f".{master_name}.faststart.part",
            self.preview_dir / pname,
            self.preview_dir / f"{pname}.part",
            self.ram_hot_dir / pname,
            self.ram_hot_dir / f"{pname}.part",
            self.ram_work_dir / f"{pname}.part",
        ):
            try:
                p.unlink(missing_ok=True)
            except OSError:
                pass

    def ram_cache_usage_bytes(self) -> int:
        total = 0
        try:
            for entry in os.scandir(self.ram_hot_dir):
                if entry.is_file():
                    try:
                        total += entry.stat().st_size
                    except OSError:
                        pass
        except OSError:
            pass
        return total

    def evict_ram_cache_if_needed(self, reserve_bytes: int = 0) -> None:
        limit = self.ram_cache_limit_bytes
        if limit <= 0:
            return
        candidates: list[tuple[float, int, Path]] = []
        total = 0
        try:
            for entry in os.scandir(self.ram_hot_dir):
                if not entry.is_file():
                    continue
                try:
                    st = entry.stat()
                    total += st.st_size
                    candidates.append((st.st_mtime, st.st_size, Path(entry.path)))
                except OSError:
                    continue
        except OSError:
            return

        if total + reserve_bytes <= limit:
            return
        candidates.sort(key=lambda item: item[0])
        for _, sz, path in candidates:
            if total + reserve_bytes <= limit:
                break
            try:
                path.unlink(missing_ok=True)
                total = max(0, total - sz)
            except OSError:
                pass

    def promote_preview_to_ram(self, master_name: str) -> Path | None:
        ram_path = self.ram_hot_path(master_name)
        if ram_path.is_file():
            try:
                os.utime(ram_path, None)
            except OSError:
                pass
            return ram_path
        disk_path = self.disk_preview_path(master_name)
        if not disk_path.is_file():
            return None
        try:
            sz = disk_path.stat().st_size
        except OSError:
            return None
        if sz <= 0 or sz > RAM_HOT_MAX_SINGLE_BYTES or sz > self.ram_cache_limit_bytes:
            return None

        self.evict_ram_cache_if_needed(reserve_bytes=sz)
        self.ram_hot_dir.mkdir(parents=True, exist_ok=True)
        part = self.ram_hot_dir / f"{preview_filename_for(master_name)}.part"
        try:
            shutil.copy2(disk_path, part)
            os.replace(part, ram_path)
            os.chmod(ram_path, 0o664)
            return ram_path
        except OSError:
            try:
                part.unlink(missing_ok=True)
            except OSError:
                pass
            return None

    def enqueue_preview(self, master_name: str, urgent: bool = False) -> None:
        if (not self.hw_transcode and not self.ffmpeg_ready) or not is_lanstream_mp4_name(master_name):
            return
        with self.preview_cond:
            if master_name in self.preview_pending:
                return
            self.preview_pending.add(master_name)
            if urgent:
                self.preview_queue.appendleft(master_name)
            else:
                self.preview_queue.append(master_name)
            self.preview_cond.notify_all()

    def scan_and_queue_missing_previews(self) -> None:
        if (not self.hw_transcode and not self.ffmpeg_ready) or not self.vault_dir.exists():
            return
        items: list[tuple[float, str]] = []
        with self.lock:
            active_paths = set(self.active_streams.keys())
        try:
            for entry in os.scandir(self.vault_dir):
                if not entry.is_file() or not is_lanstream_mp4_name(entry.name):
                    continue
                src_p = Path(entry.path)
                resolved = str(src_p.resolve())
                if resolved in active_paths:
                    continue
                try:
                    st = entry.stat()
                except OSError:
                    continue
                if st.st_size < 65_536:
                    continue
                needs_faststart = self.ffmpeg_ready and is_fragmented_mp4(src_p)
                prev_ready = False
                if self.hw_transcode:
                    prev = self.disk_preview_path(entry.name)
                    if prev.is_file():
                        try:
                            if prev.stat().st_size > 8_192 and prev.stat().st_mtime >= st.st_mtime - 2:
                                self.promote_preview_to_ram(entry.name)
                                prev_ready = True
                        except OSError:
                            pass
                else:
                    prev_ready = True
                if not needs_faststart and prev_ready:
                    continue
                items.append((st.st_mtime, entry.name))
        except OSError:
            return

        items.sort(key=lambda pair: pair[0], reverse=True)
        for _, name in items:
            self.enqueue_preview(name)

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
                    self.remove_preview_artifacts(path.name)
                    removed += 1
                except OSError:
                    continue
        return removed

    def list_files_snapshot(self) -> dict[str, Any]:
        free_b, total_b = query_disk_space(self.vault_dir)
        with self.lock:
            active_copy = {k: dict(v) for k, v in self.active_streams.items()}
        with self.preview_cond:
            building_now = self.preview_building_name
            pending_set = set(self.preview_pending)

        ram_used = self.ram_cache_usage_bytes()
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
                ram_p = self.ram_hot_path(entry.name)
                disk_p = self.disk_preview_path(entry.name)
                in_ram = ram_p.is_file()
                prev_sz = 0
                prev_ready = False
                if in_ram:
                    try:
                        prev_sz = int(ram_p.stat().st_size)
                        prev_ready = prev_sz > 4096
                    except OSError:
                        pass
                elif disk_p.is_file():
                    try:
                        prev_sz = int(disk_p.stat().st_size)
                        prev_ready = prev_sz > 4096
                    except OSError:
                        pass
                files.append(
                    {
                        "name": entry.name,
                        "size": int(st.st_size),
                        "mtime_ms": int(st.st_mtime * 1000),
                        "active": act is not None,
                        "peer_ip": act["peer_ip"] if act else "",
                        "preview_ready": prev_ready,
                        "preview_size": prev_sz,
                        "in_ram_cache": in_ram,
                        "preview_building": (
                            building_now == entry.name or entry.name in pending_set
                        ),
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
            "hw_transcode": self.hw_transcode,
            "tcp_cc": self.tcp_cc,
            "ram_cache_bytes": ram_used,
            "ram_cache_limit_bytes": self.ram_cache_limit_bytes,
            "files": files,
        }


def build_vaapi_proxy_cmd(src_path: Path, out_part_path: Path, hw_decode: bool) -> list[str]:
    base = ["nice", "-n", "15", "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-y"]
    if hw_decode:
        return base + [
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            VAAPI_DEVICE,
            "-hwaccel_output_format",
            "vaapi",
            "-i",
            str(src_path),
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-vf",
            "scale_vaapi=w=1920:h=1080:format=nv12",
            "-r",
            "60",
            "-c:v",
            "h264_vaapi",
            "-rc_mode",
            "VBR",
            "-b:v",
            "6M",
            "-maxrate",
            "8M",
            "-bufsize",
            "12M",
            "-g",
            "60",
            "-bf",
            "0",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
            str(out_part_path),
        ]
    return base + [
        "-vaapi_device",
        VAAPI_DEVICE,
        "-i",
        str(src_path),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-vf",
        "format=nv12,hwupload,scale_vaapi=w=1920:h=1080",
        "-r",
        "60",
        "-c:v",
        "h264_vaapi",
        "-rc_mode",
        "VBR",
        "-b:v",
        "6M",
        "-maxrate",
        "8M",
        "-bufsize",
        "12M",
        "-g",
        "60",
        "-bf",
        "0",
        "-c:a",
        "copy",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        str(out_part_path),
    ]


def build_vaapi_live_stream_cmd(src_path: Path, start_sec: float) -> list[str]:
    cmd = ["nice", "-n", "10", "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error"]
    if start_sec > 0.05:
        cmd += ["-ss", f"{start_sec:.2f}"]
    cmd += [
        "-vaapi_device",
        VAAPI_DEVICE,
        "-i",
        str(src_path),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-vf",
        "format=nv12,hwupload,scale_vaapi=w=1920:h=1080",
        "-r",
        "60",
        "-c:v",
        "h264_vaapi",
        "-rc_mode",
        "VBR",
        "-b:v",
        "6M",
        "-maxrate",
        "8M",
        "-bufsize",
        "12M",
        "-g",
        "60",
        "-bf",
        "0",
        "-c:a",
        "copy",
        "-f",
        "mp4",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
        "pipe:1",
    ]
    return cmd


def remux_master_faststart_if_fragmented(state: NasState, master_name: str) -> bool:
    """Losslessly flattens fragmented fMP4 (hundreds of moof+mdat boxes) into a standard +faststart MP4
    with a single moov index at byte 32 so SMB Explorer thumbnails, video players, and NLE editors open instantly."""
    if not state.ffmpeg_ready:
        return False
    src_path = state.master_path(master_name)
    if not src_path.is_file():
        return False
    resolved = str(src_path.resolve())
    with state.lock:
        if resolved in state.active_streams:
            return False
    try:
        orig_st = src_path.stat()
    except OSError:
        return False
    if orig_st.st_size < 65_536 or not is_fragmented_mp4(src_path):
        return False

    free_b, _ = query_disk_space(state.vault_dir)
    if free_b > 0 and free_b < orig_st.st_size + 256 * 1024 * 1024:
        return False

    tmp_part = state.vault_dir / f".{master_name}.faststart.part"
    try:
        tmp_part.unlink(missing_ok=True)
    except OSError:
        pass

    cmd = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-y"]
    if shutil.which("nice") is not None:
        cmd = ["nice", "-n", "10"] + cmd
    cmd += [
        "-i",
        str(src_path),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        str(tmp_part),
    ]

    ok = False
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        while proc.poll() is None:
            if state.stop_event.is_set():
                proc.terminate()
                break
            time.sleep(0.15)
        if proc.returncode == 0 and tmp_part.is_file():
            new_sz = tmp_part.stat().st_size
            if new_sz >= int(orig_st.st_size * 0.90) and not is_fragmented_mp4(tmp_part):
                ok = True
    except OSError:
        ok = False

    if not ok or state.stop_event.is_set():
        try:
            tmp_part.unlink(missing_ok=True)
        except OSError:
            pass
        return False

    with state.lock:
        if resolved in state.active_streams:
            try:
                tmp_part.unlink(missing_ok=True)
            except OSError:
                pass
            return False

    try:
        cur_st = src_path.stat()
        if cur_st.st_size != orig_st.st_size:
            tmp_part.unlink(missing_ok=True)
            return False
        os.chmod(tmp_part, 0o664)
        os.utime(tmp_part, ns=(orig_st.st_atime_ns, orig_st.st_mtime_ns))
        os.replace(tmp_part, src_path)
        try:
            os.utime(state.vault_dir, None)
        except OSError:
            pass
        return True
    except OSError:
        try:
            tmp_part.unlink(missing_ok=True)
        except OSError:
            pass
        return False


def transcode_preview_proxy(state: NasState, master_name: str) -> None:
    if not state.hw_transcode:
        return
    src_path = state.master_path(master_name)
    if not src_path.is_file():
        return
    resolved = str(src_path.resolve())
    with state.lock:
        if resolved in state.active_streams:
            return
    try:
        src_st = src_path.stat()
        if src_st.st_size < 65_536:
            return
    except OSError:
        return

    disk_prev = state.disk_preview_path(master_name)
    if disk_prev.is_file():
        try:
            if disk_prev.stat().st_size > 8_192 and disk_prev.stat().st_mtime >= src_st.st_mtime - 2:
                state.promote_preview_to_ram(master_name)
                return
        except OSError:
            pass

    state.preview_dir.mkdir(parents=True, exist_ok=True)
    state.ram_hot_dir.mkdir(parents=True, exist_ok=True)
    state.ram_work_dir.mkdir(parents=True, exist_ok=True)
    pname = preview_filename_for(master_name)
    ram_work_part = state.ram_work_dir / f"{pname}.part"
    disk_part = state.preview_dir / f"{pname}.part"

    success = False
    for hw_decode in (True, False):
        if state.stop_event.is_set():
            break
        try:
            ram_work_part.unlink(missing_ok=True)
        except OSError:
            pass
        cmd = build_vaapi_proxy_cmd(src_path, ram_work_part, hw_decode=hw_decode)
        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            while proc.poll() is None:
                if state.stop_event.is_set():
                    proc.terminate()
                    break
                time.sleep(0.2)
            if proc.returncode == 0 and ram_work_part.is_file() and ram_work_part.stat().st_size > 4096:
                success = True
                break
        except OSError:
            break

    if not success or not src_path.is_file():
        try:
            ram_work_part.unlink(missing_ok=True)
        except OSError:
            pass
        return

    try:
        shutil.copyfile(ram_work_part, disk_part)
        os.replace(disk_part, disk_prev)
        os.chmod(disk_prev, 0o664)
        sz = ram_work_part.stat().st_size
        if sz <= RAM_HOT_MAX_SINGLE_BYTES and sz <= state.ram_cache_limit_bytes:
            state.evict_ram_cache_if_needed(reserve_bytes=sz)
            os.replace(ram_work_part, state.ram_hot_path(master_name))
            os.chmod(state.ram_hot_path(master_name), 0o664)
        else:
            ram_work_part.unlink(missing_ok=True)
    except OSError:
        for p in (ram_work_part, disk_part):
            try:
                p.unlink(missing_ok=True)
            except OSError:
                pass


def run_preview_worker(state: NasState) -> None:
    if state.hw_transcode or state.ffmpeg_ready:
        state.scan_and_queue_missing_previews()
    while not state.stop_event.is_set():
        next_name: str | None = None
        with state.preview_cond:
            while not state.stop_event.is_set() and not state.preview_queue:
                state.preview_cond.wait(timeout=1.0)
            if state.stop_event.is_set():
                break
            if state.preview_queue:
                next_name = state.preview_queue.popleft()
                state.preview_building_name = next_name
        if next_name is None:
            continue
        try:
            remux_master_faststart_if_fragmented(state, next_name)
            transcode_preview_proxy(state, next_name)
        finally:
            with state.preview_cond:
                state.preview_building_name = None
                state.preview_pending.discard(next_name)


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


def tune_nas_tcp_socket(sock: socket.socket) -> None:
    for opt, val in (
        (socket.SO_RCVBUF, 8 * 1024 * 1024),
        (socket.SO_SNDBUF, 4 * 1024 * 1024),
    ):
        try:
            sock.setsockopt(socket.SOL_SOCKET, opt, val)
        except OSError:
            pass
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    except OSError:
        pass


class AsyncRamIngestWriter:
    """64 MB DDR RAM ring buffer decoupling network TCP recv from NVMe SSD writes."""

    def __init__(self, state: NasState, dest_path: Path, abs_key: str) -> None:
        self.state = state
        self.dest_path = dest_path
        self.abs_key = abs_key
        self.cond = threading.Condition()
        self.queue: deque[bytes] = deque()
        self.queued_bytes = 0
        self.bytes_received = 0
        self.closed = False
        self.write_error: OSError | None = None
        self.fh = open(dest_path, "wb", buffering=2 * 1024 * 1024)
        self.worker = threading.Thread(target=self._run, name="nas-nvme-flush", daemon=True)
        self.worker.start()

    def push(self, chunk: bytes) -> bool:
        n = len(chunk)
        with self.cond:
            while (
                self.queued_bytes >= INGEST_RAM_MAX_BYTES
                and self.write_error is None
                and not self.state.stop_event.is_set()
            ):
                self.cond.wait(timeout=0.1)
            if self.write_error is not None or self.state.stop_event.is_set():
                return False
            self.queue.append(chunk)
            self.queued_bytes += n
            self.bytes_received += n
            self.cond.notify_all()
            return True

    def finish(self) -> int:
        with self.cond:
            self.closed = True
            self.cond.notify_all()
        self.worker.join()
        return self.bytes_received

    def _run(self) -> None:
        since_flush = 0
        since_prune = 0
        last_flush_ts = time.monotonic()
        try:
            while True:
                batch: list[bytes] = []
                batch_bytes = 0
                with self.cond:
                    while not self.queue and not self.closed:
                        self.cond.wait(timeout=0.25)
                    while self.queue and batch_bytes < 4 * 1024 * 1024:
                        pkt = self.queue.popleft()
                        self.queued_bytes -= len(pkt)
                        batch_bytes += len(pkt)
                        batch.append(pkt)
                    should_exit = self.closed and not self.queue
                    self.cond.notify_all()

                if batch:
                    payload = batch[0] if len(batch) == 1 else b"".join(batch)
                    self.fh.write(payload)
                    since_flush += len(payload)
                    since_prune += len(payload)
                    with self.state.lock:
                        if self.abs_key in self.state.active_streams:
                            self.state.active_streams[self.abs_key]["bytes"] = self.bytes_received

                now_mono = time.monotonic()
                if since_flush >= INGEST_FLUSH_BYTES or (
                    since_flush > 0 and (now_mono - last_flush_ts >= 0.25 or should_exit)
                ):
                    self.fh.flush()
                    since_flush = 0
                    last_flush_ts = now_mono

                if since_prune >= 64 * 1024 * 1024:
                    self.state.prune_if_needed()
                    since_prune = 0

                if should_exit:
                    break
        except OSError as exc:
            with self.cond:
                self.write_error = exc
                self.cond.notify_all()
        finally:
            try:
                self.fh.flush()
            except OSError:
                pass
            try:
                self.fh.close()
            except OSError:
                pass


class NasTcpServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], state: NasState) -> None:
        self.nas_state = state
        super().__init__(server_address, NasTcpHandler)


def _safe_transfer_category(raw: str) -> str:
    """Only `Unedited` / `Edited` (case-insensitive input) are valid NAS library roots."""
    cleaned = (raw or "").strip()
    if cleaned.lower() == "edited":
        return "Edited"
    return "Unedited"


def _library_root(state: NasState, category: str) -> Path:
    return state.library_root(category)


class NasTcpHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        sock: socket.socket = self.request
        state: NasState = self.server.nas_state  # type: ignore[attr-defined]
        peer_ip = str(self.client_address[0])
        tune_nas_tcp_socket(sock)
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

        if cmd.startswith("LANSAS2 "):
            self._handle_library_transfer(sock, state, peer_ip, cmd)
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
                ingest = AsyncRamIngestWriter(state, dest_path, abs_key)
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
        try:
            sock.sendall(b"OK\n")
            sock.settimeout(2.0)
            while not state.stop_event.is_set():
                try:
                    chunk = sock.recv(INGEST_RECV_BYTES)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                if not ingest.push(chunk):
                    break
        finally:
            bytes_written = ingest.finish()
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
                if bytes_written >= 65_536:
                    state.enqueue_preview(dest_path.name)
            try:
                sock.sendall(f"DONE {bytes_written} {dest_path.name}\n".encode("utf-8"))
            except OSError:
                pass

    def _handle_library_transfer(self, sock: socket.socket, state: NasState, peer_ip: str, cmd: str) -> None:
        """LANSAS2 library transfer: `<file> <total_bytes> <sha256> <Unedited|Edited>`.

        Written into the dedicated NAS video library (never into the legacy auto-pruned
        `/DATA/LANStream` vault). Bytes go to a `.part` file, are flushed + fsync'd, the
        on-disk SHA-256 is verified against the header, and only then is the final name
        atomically linked/renamed into place. The client only learns DONE when all that
        succeeded.
        """
        import hashlib

        parts = cmd[len("LANSAS2 ") :].strip().split()
        if len(parts) < 3:
            try:
                sock.sendall(b"ERR invalid LANSAS2 header\n")
            except OSError:
                pass
            return
        raw_name = parts[0]
        try:
            expected_size = int(parts[1])
        except ValueError:
            expected_size = -1
        expected_sha = parts[2].strip().lower()
        category = _safe_transfer_category(parts[3] if len(parts) > 3 else "Unedited")
        if expected_size <= 0 or len(expected_sha) != 64:
            try:
                sock.sendall(b"ERR invalid size or sha256\n")
            except OSError:
                pass
            return
        clean_name = sanitize_vault_filename(raw_name)
        root = state.library_root(category)
        try:
            root.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            try:
                sock.sendall(f"ERR cannot create library dir: {exc}\n".encode("utf-8"))
            except OSError:
                pass
            return

        free_b, _ = query_disk_space(root)
        reserve_b = max(0, state.min_free_gb) * 1024 * 1024 * 1024
        if free_b > 0 and free_b - reserve_b < expected_size:
            try:
                sock.sendall(b"ERR not enough space in library volume\n")
            except OSError:
                pass
            return

        # Never overwrite an existing library file: pick the first unique final name but keep
        # the same `.part` staging path derived from it.
        dest_path = unique_dest_path(root, clean_name)
        part_path = root / f".{dest_path.name}.part"
        try:
            with open(part_path, "wb") as fh:
                sock.sendall(b"OK\n")
                received = 0
                hasher = hashlib.sha256()
                sock.settimeout(10.0)
                while received < expected_size and not state.stop_event.is_set():
                    try:
                        chunk = sock.recv(512 * 1024)
                    except socket.timeout:
                        continue
                    except OSError:
                        break
                    if not chunk:
                        break
                    remaining = expected_size - received
                    if len(chunk) > remaining:
                        chunk = chunk[:remaining]
                    fh.write(chunk)
                    hasher.update(chunk)
                    received += len(chunk)
                fh.flush()
                os.fsync(fh.fileno())
            if received != expected_size:
                raise OSError(f"short upload: got {received} of {expected_size} bytes")
            actual_sha = hasher.hexdigest().lower()
            if actual_sha != expected_sha:
                raise OSError("sha256 mismatch between sender and NAS disk copy")
            # Re-hash from disk once to make sure what fsync wrote is what we claim.
            disk_hash = hashlib.sha256()
            with open(part_path, "rb") as rf:
                while True:
                    blk = rf.read(1024 * 1024)
                    if not blk:
                        break
                    disk_hash.update(blk)
            if disk_hash.hexdigest().lower() != expected_sha:
                raise OSError("sha256 mismatch after reading back staged file")
            os.chmod(part_path, 0o664)
            os.replace(part_path, dest_path)
            # fsync the directory so the rename itself survives a power loss.
            try:
                dfd = os.open(str(root), os.O_RDONLY)
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
            except OSError:
                pass
        except (OSError, ValueError) as exc:
            try:
                part_path.unlink(missing_ok=True)
            except OSError:
                pass
            try:
                sock.sendall(f"ERR {exc}\n".encode("utf-8"))
            except OSError:
                pass
            return

        try:
            sock.sendall(
                f"DONE {received} {dest_path.name} {actual_sha}\n".encode("utf-8")
            )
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
  .btn-rate.active, .btn-mode.active {
    border-top: 2px solid var(--accent-bar);
    color: var(--fg);
    background: var(--well);
  }
  .wrap {
    max-width: 1440px;
    margin: 0 auto;
    padding: 12px 14px;
    display: grid;
    grid-template-columns: minmax(0, 1.35fr) minmax(360px, 1fr);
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
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 10px;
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
    max-width: 560px;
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
      <span id="ramTag" class="meta-tag">RAM Cache: --</span>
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
        <video id="player" controls preload="none" style="display:none;"></video>
        <div id="emptyPlayer" class="empty-well">
          <div id="idleMsg">Chọn tệp MP4 ở bảng bên phải hoặc bấm Phát Replay để xem mượt 6 Mbps (QuickSync RAM Cache) mà không tốn băng thông Wi-Fi.</div>
          <div style="margin-top:10px;">
            <button id="playNowBtn" class="btn btn-sm" type="button" style="display:none;">Phát Replay ngay</button>
          </div>
        </div>
      </div>
      <div class="ctrl-bar">
        <div class="ctrl-group">
          <button id="modeLiteBtn" class="btn btn-sm btn-mode active" type="button">Nhẹ mạng (6M RAM/QuickSync)</button>
          <button id="modeMasterBtn" class="btn btn-sm btn-mode" type="button">Bản gốc (Master 100%)</button>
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
        <span id="hwStatusText">QuickSync VAAPI: -- | TCP BBR: --</span>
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
  const idleMsg = document.getElementById("idleMsg");
  const playNowBtn = document.getElementById("playNowBtn");
  const curTitle = document.getElementById("curTitle");
  const curMeta = document.getElementById("curMeta");
  const dlBtn = document.getElementById("dlBtn");
  const delBtn = document.getElementById("delBtn");
  const seekBackBtn = document.getElementById("seekBackBtn");
  const seekFwdBtn = document.getElementById("seekFwdBtn");
  const modeLiteBtn = document.getElementById("modeLiteBtn");
  const modeMasterBtn = document.getElementById("modeMasterBtn");
  const filterInput = document.getElementById("filterInput");
  const fileRows = document.getElementById("fileRows");
  const fileCountTag = document.getElementById("fileCountTag");
  const hostTag = document.getElementById("hostTag");
  const ramTag = document.getElementById("ramTag");
  const diskTag = document.getElementById("diskTag");
  const streamTag = document.getElementById("streamTag");
  const topLed = document.getElementById("topLed");
  const vaultPathText = document.getElementById("vaultPathText");
  const hwStatusText = document.getElementById("hwStatusText");
  const prunePolicyText = document.getElementById("prunePolicyText");
  const errBanner = document.getElementById("errBanner");
  const refreshBtn = document.getElementById("refreshBtn");
  const rateBtns = Array.from(document.querySelectorAll(".btn-rate"));

  let latestFiles = [];
  let selectedName = null;
  let qualityMode = "lite";
  let currentRate = 1;
  let hwTranscode = false;
  let liveLiteOffsetSec = 0;
  let activeStreamMode = "";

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

  function buildMetaLine(f) {
    const base = `${fmtBytes(f.size)} | ${fmtTime(f.mtime_ms)}`;
    if (f.active) return `${base} | ĐANG GHI TRỰC TIẾP`;
    if (f.preview_ready) {
      const cacheTag = f.in_ram_cache ? "RAM Cache" : "NVMe";
      return `${base} | 6M: ${fmtBytes(f.preview_size)} (${cacheTag})`;
    }
    if (f.preview_building) return `${base} | Đang tạo bản nhẹ 6M...`;
    return base;
  }

  function loadSelectedVideo(autoplay, seekSec) {
    const f = latestFiles.find((item) => item.name === selectedName);
    if (!f) return;

    const enc = encodeURIComponent(f.name);
    let url = `/media/${enc}`;
    activeStreamMode = "master";
    if (qualityMode === "lite") {
      if (f.preview_ready) {
        url = `/preview/${enc}`;
        activeStreamMode = "preview";
        player.preload = "metadata";
      } else if (hwTranscode) {
        liveLiteOffsetSec = Math.max(0, Number(seekSec || 0));
        url = `/live-lite/${enc}?start=${liveLiteOffsetSec.toFixed(1)}`;
        activeStreamMode = "live-lite";
        player.preload = "none";
      }
    } else {
      player.preload = "metadata";
    }

    player.style.display = "block";
    emptyPlayer.style.display = "none";
    playNowBtn.style.display = "none";
    player.src = url;
    player.playbackRate = currentRate;
    if (autoplay) {
      player.play().catch(() => {});
    }
  }

  function selectFile(file, loadVideo) {
    if (!file) {
      selectedName = null;
      player.pause();
      player.removeAttribute("src");
      player.load();
      player.style.display = "none";
      emptyPlayer.style.display = "flex";
      playNowBtn.style.display = "none";
      idleMsg.textContent = "Chưa có bản ghi được chọn. Khi Máy 2 bắt đầu thu, file MP4 chuẩn FHD sẽ tự động hiện tại đây.";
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
    curMeta.textContent = buildMetaLine(file);
    dlBtn.href = `/media/${encodeURIComponent(file.name)}?download=1`;
    dlBtn.setAttribute("download", file.name);
    dlBtn.style.pointerEvents = "auto";
    dlBtn.style.opacity = "1";
    delBtn.disabled = Boolean(file.active);
    seekBackBtn.disabled = false;
    seekFwdBtn.disabled = false;

    if (loadVideo) {
      loadSelectedVideo(true, 0);
    } else if (nameChanged) {
      player.pause();
      player.removeAttribute("src");
      player.load();
      player.style.display = "none";
      emptyPlayer.style.display = "flex";
      playNowBtn.style.display = "inline-flex";
      idleMsg.textContent = file.preview_ready
        ? `Sẵn sàng phát bản nhẹ 6 Mbps (${fmtBytes(file.preview_size)}) từ ${file.in_ram_cache ? "DDR RAM Cache" : "ổ SSD NAS"}. Bấm Phát Replay ngay để xem mà không kéo file gốc ${fmtBytes(file.size)}.`
        : `Đã chọn ${file.name} (${fmtBytes(file.size)}). Bấm Phát Replay ngay để xem luồng QuickSync 6 Mbps (không kéo nặng Wi-Fi).`;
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
      led.className = f.active || f.preview_building ? "led warn" : "led";
      const lbl = document.createElement("span");
      if (f.active) {
        lbl.textContent = "ĐANG GHI";
      } else if (f.preview_ready) {
        lbl.textContent = f.in_ram_cache ? "6M RAM CACHE" : "6M SẴN SÀNG";
      } else if (f.preview_building) {
        lbl.textContent = "ĐANG TẠO 6M";
      } else {
        lbl.textContent = "HOÀN TẤT";
      }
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

      hwTranscode = Boolean(data.hw_transcode);
      hostTag.textContent = `${data.host_name} :${data.nas_port}`;
      ramTag.textContent = `RAM Cache: ${fmtBytes(data.ram_cache_bytes || 0)} / ${fmtBytes(data.ram_cache_limit_bytes || 0)}`;
      diskTag.textContent = `Trống: ${fmtBytes(data.free_bytes)} / ${fmtBytes(data.total_bytes)}`;
      vaultPathText.textContent = `Thư mục NAS: ${data.vault_dir}`;
      hwStatusText.textContent = `QuickSync VAAPI: ${hwTranscode ? "Bật (6 Mbps)" : "Tắt"} | TCP: ${data.tcp_cc || "--"}`;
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
          curMeta.textContent = buildMetaLine(cur);
          delBtn.disabled = Boolean(cur.active);
        } else {
          selectFile(latestFiles[0] || null, false);
          return;
        }
      } else if (latestFiles.length > 0) {
        selectFile(latestFiles[0], false);
        return;
      }
      renderTable();
    } catch (err) {
      topLed.className = "led err";
      showErr("Không kết nối được tới dịch vụ NAS: " + err.message);
    }
  }

  modeLiteBtn.addEventListener("click", () => {
    qualityMode = "lite";
    modeLiteBtn.classList.add("active");
    modeMasterBtn.classList.remove("active");
    if (selectedName) loadSelectedVideo(true, 0);
  });
  modeMasterBtn.addEventListener("click", () => {
    qualityMode = "master";
    modeMasterBtn.classList.add("active");
    modeLiteBtn.classList.remove("active");
    if (selectedName) loadSelectedVideo(true, 0);
  });
  playNowBtn.addEventListener("click", () => {
    if (selectedName) loadSelectedVideo(true, 0);
  });

  seekBackBtn.addEventListener("click", () => {
    if (activeStreamMode === "live-lite") {
      const curPos = liveLiteOffsetSec + (Number(player.currentTime) || 0);
      loadSelectedVideo(true, Math.max(0, curPos - 10));
      return;
    }
    if (!Number.isNaN(player.currentTime)) {
      player.currentTime = Math.max(0, player.currentTime - 10);
    }
  });
  seekFwdBtn.addEventListener("click", () => {
    if (activeStreamMode === "live-lite") {
      const curPos = liveLiteOffsetSec + (Number(player.currentTime) || 0);
      loadSelectedVideo(true, curPos + 10);
      return;
    }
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

    def _serve_range_file(
        self,
        target: Path,
        send_body: bool,
        is_download: bool,
        download_name: str,
        max_bytes_per_sec: int | None,
    ) -> None:
        try:
            total_size = target.stat().st_size
        except OSError:
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Tep khong kha dung"})
            return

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
            safe_disp = html.escape(download_name, quote=True)
            self.send_header("Content-Disposition", f'attachment; filename="{safe_disp}"')
        self.send_header("Cache-Control", "no-store")
        self.end_headers()

        if not send_body or content_len == 0:
            return

        sent_bytes = 0
        burst_free = 1024 * 1024
        t_start = time.monotonic()
        try:
            with open(target, "rb") as fh:
                fh.seek(start)
                remaining = content_len
                while remaining > 0:
                    chunk = fh.read(min(65536, remaining))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    n = len(chunk)
                    remaining -= n
                    sent_bytes += n
                    if max_bytes_per_sec and sent_bytes > burst_free:
                        expected_elapsed = (sent_bytes - burst_free) / float(max_bytes_per_sec)
                        actual_elapsed = time.monotonic() - t_start
                        if expected_elapsed > actual_elapsed:
                            time.sleep(min(0.05, expected_elapsed - actual_elapsed))
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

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

        if path == "/api/library":
            self._send_json(HTTPStatus.OK, state.library_snapshot())
            return

        if path.startswith("/preview/"):
            rel = path[len("/preview/") :]
            master = self._resolve_media_path(rel)
            if master is None or not master.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Khong tim thay ban goc"})
                return
            ram_p = state.promote_preview_to_ram(master.name)
            disk_p = state.disk_preview_path(master.name)
            target = ram_p if (ram_p and ram_p.is_file()) else disk_p
            if not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Ban nhe 6M chua san sang"})
                return
            self._serve_range_file(target, send_body, False, master.name, None)
            return

        if path.startswith("/live-lite/"):
            rel = path[len("/live-lite/") :]
            master = self._resolve_media_path(rel)
            if master is None or not master.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Khong tim thay tep MP4"})
                return
            if not state.hw_transcode:
                self._serve_range_file(master, send_body, False, master.name, 24 * 1024 * 1024)
                return

            qs = urllib.parse.parse_qs(parsed.query)
            try:
                start_sec = max(0.0, float(qs.get("start", ["0"])[0]))
            except (ValueError, TypeError):
                start_sec = 0.0

            self.send_response(HTTPStatus.OK)
            self.send_header("Content-Type", "video/mp4")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.end_headers()
            if not send_body:
                return

            cmd = build_vaapi_live_stream_cmd(master, start_sec)
            proc: subprocess.Popen[bytes] | None = None
            try:
                proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
                assert proc.stdout is not None
                while not state.stop_event.is_set():
                    chunk = proc.stdout.read(32768)
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            finally:
                if proc is not None and proc.poll() is None:
                    try:
                        proc.terminate()
                        proc.wait(timeout=1.5)
                    except (OSError, subprocess.TimeoutExpired):
                        try:
                            proc.kill()
                        except OSError:
                            pass
            return

        if path.startswith("/media/"):
            rel = path[len("/media/") :]
            target = self._resolve_media_path(rel)
            if target is None or not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "Khong tim thay tep MP4"})
                return
            qs = urllib.parse.parse_qs(parsed.query)
            is_download = qs.get("download", ["0"])[0] == "1"
            max_rate = None if is_download else (24 * 1024 * 1024)
            self._serve_range_file(target, send_body, is_download, target.name, max_rate)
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
                state.remove_preview_artifacts(target.name)
            except OSError as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"ok": False, "error": str(exc)})
                return

        self._send_json(HTTPStatus.OK, {"ok": True, "deleted": target.name})


def default_ram_cache_dir(vault_dir: Path) -> Path:
    tmp_root = Path("/tmp")
    if tmp_root.is_dir() and os.access(tmp_root, os.W_OK):
        return tmp_root / "lanstream-cache"
    shm_root = Path("/dev/shm")
    if shm_root.is_dir() and os.access(shm_root, os.W_OK):
        return shm_root / "lanstream-cache"
    return vault_dir / ".preview-ram"


def main() -> int:
    parser = argparse.ArgumentParser(description="LANStream Linux NAS Receiver, RAM Cache + QuickSync Replay Portal")
    parser.add_argument("--dir", default="/DATA/LANStream", help="Vault directory for MP4 files")
    parser.add_argument(
        "--library-dir",
        default="",
        help="Dedicated video library volume (contains Unedited/ and Edited/). Empty = inside --dir",
    )
    parser.add_argument("--host-name", default="NAS-N150", help="Advertised NAS name")
    parser.add_argument("--host-id", default="nas-192-168-1-200", help="Unique host ID")
    parser.add_argument("--tcp-port", type=int, default=48197, help="LSNAS1 TCP receiver port")
    parser.add_argument("--udp-port", type=int, default=48198, help="UDP discovery port")
    parser.add_argument("--http-port", type=int, default=48199, help="HTTP Replay portal port")
    parser.add_argument("--min-free-gb", type=int, default=15, help="Auto-prune threshold in GB (0=off)")
    parser.add_argument("--ram-cache-dir", default="", help="RAM cache tmpfs dir (default /dev/shm/lanstream-cache)")
    parser.add_argument("--ram-cache-mb", type=int, default=DEFAULT_RAM_CACHE_MB, help="RAM hot cache limit in MB")
    args = parser.parse_args()

    vault_dir = Path(args.dir)
    vault_dir.mkdir(parents=True, exist_ok=True)
    ram_dir = Path(args.ram_cache_dir) if args.ram_cache_dir.strip() else default_ram_cache_dir(vault_dir)

    state = NasState(
        vault_dir=vault_dir,
        host_id=args.host_id,
        host_name=args.host_name,
        tcp_port=args.tcp_port,
        udp_port=args.udp_port,
        http_port=args.http_port,
        min_free_gb=args.min_free_gb,
        ram_cache_dir=ram_dir,
        ram_cache_limit_mb=args.ram_cache_mb,
        library_dir=Path(args.library_dir) if args.library_dir.strip() else None,
    )
    for _cat in ("Unedited", "Edited"):
        try:
            state.library_root(_cat).mkdir(parents=True, exist_ok=True)
        except OSError:
            pass

    tcp_srv = NasTcpServer(("0.0.0.0", args.tcp_port), state)
    http_srv = NasHttpServer(("0.0.0.0", args.http_port), state)

    threads = [
        threading.Thread(target=run_udp_discovery_loop, args=(state,), name="nas-udp", daemon=True),
        threading.Thread(target=tcp_srv.serve_forever, name="nas-tcp", daemon=True),
        threading.Thread(target=http_srv.serve_forever, name="nas-http", daemon=True),
        threading.Thread(target=run_preview_worker, args=(state,), name="nas-vaapi-preview", daemon=True),
    ]
    for t in threads:
        t.start()

    print(
        f"LANStream NAS listening: dir={state.vault_dir} ram_cache={state.ram_cache_root} hw_vaapi={state.hw_transcode} tcp_cc={state.tcp_cc} tcp={args.tcp_port} udp={args.udp_port} http={args.http_port}",
        flush=True,
    )

    def handle_sig(_signum: int, _frame: Any) -> None:
        state.stop_event.set()
        with state.preview_cond:
            state.preview_cond.notify_all()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)

    try:
        while not state.stop_event.wait(0.5):
            pass
    finally:
        state.stop_event.set()
        with state.preview_cond:
            state.preview_cond.notify_all()
        tcp_srv.shutdown()
        tcp_srv.server_close()
        http_srv.shutdown()
        http_srv.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
