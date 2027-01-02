#!/usr/bin/env python3
"""Cross-OS End-to-End (E2E) verification & baseline/after-fix telemetry harness
for Bugs 15.txt (Points 1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13, 14, and -usage).

Runs against a compiled `abyss` / `abyss.exe` binary on Linux, Windows, and macOS
inside isolated temporary directories (`target/test-tmp/`), never touching any
real user profile or live `~/.atoryn/abyssal/` data.

Produces:
  - `<out>/report.json`: structured metrics, timings (ms), and pass/fail checks
  - `<out>/summary.md`: side-by-side readable summary table
  - `<out>/*.png`: truecolor terminal screenshots rendered directly from the VT
    cell & SGR colour grid (stdlib `zlib` + `struct`, zero external deps)

Modes:
  - `--mode baseline`: executes every check to completion, records all timings,
    failures, and PNGs, and exits 0 so CI uploads complete before-fix evidence.
  - `--mode enforce`: exits 1 if any scenario or latency threshold fails.
"""

from __future__ import annotations

import argparse
import collections
import http.server
import json
import os
from pathlib import Path
import platform as py_platform
import re
import shutil
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import zlib

sys.dont_write_bytecode = True
sys.stdout.reconfigure(encoding="utf-8", errors="replace")
sys.stderr.reconfigure(encoding="utf-8", errors="replace")

REPO_ROOT = Path(__file__).resolve().parents[1]
CLI_TESTS = REPO_ROOT / "Cli" / "tests"
sys.path.insert(0, str(CLI_TESTS))

import AbyssalTerminal  # noqa: E402
from AbyssalTerminal import LINUX, WINDOWS  # noqa: E402

MACOS = sys.platform == "darwin"
OS_TAG = "windows" if WINDOWS else ("macos" if MACOS else "linux")


# ─── Pure-stdlib Truecolor Terminal PNG Renderer (8x16 cell bitmap) ──────────

def _glyph_rows(ch: str) -> list[int]:
    """Compact deterministic 8x16 procedural bitmap for ASCII & Abyssal UI glyphs."""
    code = ord(ch) if ch else 32
    if code <= 32 or ch == "\0":
        return [0] * 16
    # Exact procedural shapes for box-drawing & key UI glyphs
    if ch in ("─", "-"):
        return [0] * 7 + [0xFF] + [0] * 8
    if ch in ("━", "="):
        return [0] * 6 + [0xFF, 0xFF, 0xFF] + [0] * 7
    if ch in ("│", "|"):
        return [0x18] * 16
    if ch == "╭":
        return [0] * 7 + [0x1F, 0x18] + [0x18] * 7
    if ch == "╮":
        return [0] * 7 + [0xF8, 0x18] + [0x18] * 7
    if ch == "╰":
        return [0x18] * 7 + [0x1F, 0x00] + [0] * 7
    if ch == "╯":
        return [0x18] * 7 + [0xF8, 0x00] + [0] * 7
    if ch in ("❯", "›", ">"):
        return [0, 0, 0, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x0C, 0x18, 0x30, 0x60, 0, 0, 0, 0]
    if ch in ("●", "✾", "*"):
        return [0, 0, 0, 0, 0x3C, 0x7E, 0xFF, 0xFF, 0xFF, 0x7E, 0x3C, 0, 0, 0, 0, 0]
    if ch in ("·", "."):
        return [0] * 10 + [0x18, 0x18] + [0] * 4
    if ch == "…":
        return [0] * 11 + [0xDB, 0xDB] + [0] * 3
    if ch in ("✓",):
        return [0, 0, 0, 0x02, 0x06, 0x0C, 0x18, 0xB0, 0xE0, 0x40, 0, 0, 0, 0, 0, 0]
    if ch == "×":
        return [0, 0, 0, 0xC3, 0x66, 0x3C, 0x18, 0x18, 0x3C, 0x66, 0xC3, 0, 0, 0, 0, 0]
    if ch == "▀":
        return [0xFF] * 8 + [0x00] * 8
    if ch == "▄":
        return [0x00] * 8 + [0xFF] * 8
    if ch == "↑":
        return [0, 0, 0x18, 0x3C, 0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0, 0, 0, 0, 0]
    if ch == "↓":
        return [0, 0, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x3C, 0x18, 0, 0, 0, 0, 0]
    if ch in ("←", "→"):
        return [0] * 6 + [0x30, 0x7F, 0x7F, 0x30] + [0] * 6

    # Built-in 5x7 crisp hex table for printable ASCII (scaled cleanly into 8x16 cell)
    FONT5X7 = {
        "A": (0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11),
        "B": (0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E),
        "C": (0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E),
        "D": (0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C),
        "E": (0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F),
        "F": (0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10),
        "G": (0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F),
        "H": (0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11),
        "I": (0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E),
        "J": (0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C),
        "K": (0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11),
        "L": (0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F),
        "M": (0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11),
        "N": (0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11),
        "O": (0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E),
        "P": (0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10),
        "Q": (0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D),
        "R": (0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11),
        "S": (0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E),
        "T": (0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04),
        "U": (0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E),
        "V": (0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04),
        "W": (0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11),
        "X": (0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11),
        "Y": (0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04),
        "Z": (0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F),
        "0": (0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E),
        "1": (0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E),
        "2": (0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F),
        "3": (0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E),
        "4": (0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02),
        "5": (0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E),
        "6": (0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E),
        "7": (0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08),
        "8": (0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E),
        "9": (0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C),
        ":": (0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00),
        ";": (0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08),
        ".": (0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06),
        "-": (0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00),
        "/": (0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10),
        "\\": (0x10, 0x08, 0x08, 0x04, 0x02, 0x02, 0x01),
        "#": (0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00),
        "$": (0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04),
        "%": (0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03),
        "(": (0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02),
        ")": (0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08),
        "[": (0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E),
        "]": (0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E),
        "_": (0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F),
        "+": (0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00),
        "?": (0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04),
        "!": (0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04),
        ",": (0x00, 0x00, 0x00, 0x00, 0x06, 0x04, 0x08),
        "'": (0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00),
        '"': (0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00),
    }
    up = ch.upper()
    is_lower = ch.islower() and up in FONT5X7
    pat = FONT5X7.get(up)
    rows = [0] * 16
    if pat is not None:
        top = 4 if is_lower else 2
        for idx, bits in enumerate(pat):
            b = (bits << 1) & 0x7E
            r = top + idx + (0 if is_lower else idx // 3)
            if 0 <= r < 15:
                rows[r] |= b
                if not is_lower and r + 1 < 15 and idx in (0, 3, 6):
                    rows[r + 1] |= b
        return rows
    # Deterministic fallback block glyph for other Unicode symbols
    for r in range(4, 12):
        rows[r] = 0x3C if r in (4, 11) else 0x24
    return rows


def _ink_rgb(ink) -> tuple[int, int, int]:
    if ink is None:
        return (230, 226, 220)
    if isinstance(ink, tuple) and len(ink) == 3 and all(isinstance(v, int) for v in ink):
        return (max(0, min(255, ink[0])), max(0, min(255, ink[1])), max(0, min(255, ink[2])))
    if isinstance(ink, tuple) and len(ink) == 2 and ink[0] == "256":
        n = ink[1]
        if 16 <= n <= 231:
            n -= 16
            return ((n // 36) * 51, ((n // 6) % 6) * 51, (n % 6) * 51)
        if 232 <= n <= 255:
            g = 8 + (n - 232) * 10
            return (g, g, g)
    if isinstance(ink, tuple) and len(ink) == 2 and ink[0] == "basic":
        table = {
            30: (40, 40, 40), 31: (220, 80, 80), 32: (95, 195, 120), 33: (230, 185, 80),
            34: (95, 155, 235), 35: (195, 120, 220), 36: (95, 205, 215), 37: (220, 220, 220),
            90: (130, 130, 130), 91: (250, 110, 110), 92: (125, 230, 145), 93: (250, 215, 110),
            94: (130, 185, 250), 95: (225, 150, 245), 96: (130, 235, 245), 97: (250, 250, 250),
        }
        return table.get(ink[1], (230, 226, 220))
    return (230, 226, 220)


def save_screen_png(screen: "Screen", out_path: Path) -> None:
    """Write a readable Truecolor RGB PNG of `screen` using pure Python stdlib."""
    cw, ch = 8, 16
    width, height = screen.cols * cw, screen.rows * ch
    bg = bytes((17, 16, 15))
    glyph_cache: dict[str, list[int]] = {}

    raw_rows = []
    for ry in range(screen.rows):
        row_chars = screen.grid[ry]
        row_inks = screen.inks[ry]
        cell_bitmaps = []
        cell_fgs = []
        for cx in range(screen.cols):
            ch_val = row_chars[cx]
            bmp = glyph_cache.get(ch_val)
            if bmp is None:
                bmp = _glyph_rows(ch_val)
                glyph_cache[ch_val] = bmp
            cell_bitmaps.append(bmp)
            cell_fgs.append(bytes(_ink_rgb(row_inks[cx])))
        for py in range(ch):
            scan = bytearray(1 + width * 3)  # filter byte 0
            pos = 1
            for cx in range(screen.cols):
                bits = cell_bitmaps[cx][py]
                if bits == 0:
                    scan[pos:pos + 24] = bg * 8
                else:
                    fg = cell_fgs[cx]
                    for px in range(8):
                        scan[pos + px * 3:pos + (px + 1) * 3] = fg if (bits & (0x80 >> px)) else bg
                pos += 24
            raw_rows.append(bytes(scan))

    raw_data = b"".join(raw_rows)

    def chunk(tag: bytes, payload: bytes) -> bytes:
        crc = zlib.crc32(tag + payload) & 0xFFFFFFFF
        return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(raw_data, level=6)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(png)


# ─── Reuse Screen & Provider primitives cleanly per isolated scenario ────────

import importlib.util  # noqa: E402

_LIVE_SPEC = importlib.util.spec_from_file_location("abyssal_live_pty", CLI_TESTS / "AbyssalLiveProviderPTY.py")
_LIVE = importlib.util.module_from_spec(_LIVE_SPEC)
assert _LIVE_SPEC and _LIVE_SPEC.loader
# Prevent import-time sys.argv[1] misuse in AbyssalLiveProviderPTY
_saved_argv = sys.argv[:]
sys.argv = [sys.argv[0]]
try:
    _LIVE_SPEC.loader.exec_module(_LIVE)
finally:
    sys.argv = _saved_argv

Screen = _LIVE.Screen


class ScenarioProvider:
    """Isolated local OpenAI-compatible SSE server with support for main, title,
    and compact requests, plus custom usage fields (`cached_tokens`)."""

    def __init__(self):
        self.plan = collections.deque()
        self.compact_plan = collections.deque()
        self.calls = []
        self.lock = threading.Lock()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                body = json.dumps({"object": "list", "data": [{"id": "fake-model", "object": "model"}]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                body = json.loads(self.rfile.read(length) or b"{}")
                tools = body.get("tools") or []
                names = [t.get("function", {}).get("name") for t in tools]
                if names == ["set_title"]:
                    kind = "title"
                elif not names:
                    kind = "compact"
                else:
                    kind = "main"
                with owner.lock:
                    owner.calls.append({"at": time.monotonic(), "kind": kind, "body": body})
                    if kind == "title":
                        answer = _LIVE.tool("set_title", {"title": "E2E Session Title"})
                    elif kind == "compact":
                        answer = owner.compact_plan.popleft() if owner.compact_plan else _LIVE.text("Compacted summary.")
                    elif owner.plan:
                        answer = owner.plan.popleft()
                    else:
                        answer = _LIVE.text("DEFAULT_OK")
                try:
                    answer(self, bool(body.get("stream")))
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def queue(self, *answers):
        with self.lock:
            self.plan.extend(answers)

    def queue_compact(self, *answers):
        with self.lock:
            self.compact_plan.extend(answers)

    def main_calls(self):
        with self.lock:
            return [c for c in self.calls if c["kind"] == "main"]

    def close(self):
        try:
            self.server.shutdown()
            self.server.server_close()
        except Exception:
            pass


def answer_with_usage(content: str, prompt_tokens: int, completion_tokens: int, cached_tokens: int = 0):
    def run(h, stream):
        usage = {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
            "prompt_tokens_details": {"cached_tokens": cached_tokens},
        }
        if not stream:
            body = json.dumps({
                "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": content}}],
                "usage": usage,
            }).encode()
            h.send_response(200)
            h.send_header("Content-Type", "application/json")
            h.send_header("Content-Length", str(len(body)))
            h.end_headers()
            h.wfile.write(body)
            return
        _LIVE.open_stream(h)
        _LIVE.say(h, _LIVE.delta(role="assistant", content=content))
        _LIVE.say(h, {
            "id": "r",
            "object": "chat.completion.chunk",
            "model": "fake-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": usage,
        })
        _LIVE.close_stream(h)
    return run


class IsoWindow:
    """Interactive PTY/ConPTY window bound to an explicit isolated `home` & `env`,
    with optional synchronized-update (`?2026$p`) / DSR (`5n`) behaviour control
    and high-resolution (`1ms`) frame timestamp telemetry."""

    def __init__(
        self,
        bin_path: str,
        args: list[str],
        home: Path,
        rows: int = 38,
        cols: int = 150,
        extra_env: dict[str, str] | None = None,
        answer_dsr: bool = True,
        answer_dec2026: bool | None = None,
        cwd: Path | None = None,
    ):
        env = dict(os.environ)
        env["ABYSSAL_HOME"] = str(home)
        env["ABYSSAL_NO_UPDATE_CHECK"] = "1"
        env["HOME"] = str(home.parent)
        if WINDOWS:
            env["USERPROFILE"] = str(home.parent)
            env["LOCALAPPDATA"] = str(home.parent / "AppData" / "Local")
        env.pop("RUNE_HOME", None)
        env.pop("ABYSSAL_PROCESS_TREE", None)
        env["TERM"] = "xterm-256color"
        env["COLORTERM"] = "truecolor"
        if extra_env:
            env.update(extra_env)

        self.rows, self.cols = rows, cols
        self.answer_dsr = answer_dsr
        self.answer_dec2026 = answer_dec2026
        self.term = AbyssalTerminal.Terminal([bin_path, *args], env, rows, cols, cwd=str(cwd) if cwd else None)
        self.pid = self.term.pid
        self.screen = Screen(rows, cols)
        self.tail = b""
        self.raw = bytearray()
        self.dsr_queries = 0
        self.dec2026_queries = 0
        self.frame_events: list[tuple[float, str]] = []

    def drain(self) -> bool:
        got_any = False
        while True:
            data = self.term.read()
            if not data:
                return got_any
            got_any = True
            now = time.perf_counter()
            self.raw.extend(data)
            seen = self.tail + data

            asked_2026 = seen.count(b"\x1b[?2026$p") - self.tail.count(b"\x1b[?2026$p")
            if asked_2026 > 0:
                self.dec2026_queries += asked_2026
                if self.answer_dec2026 is True:
                    self.term.write(b"\x1b[?2026;2$y" * asked_2026)
                elif self.answer_dec2026 is False:
                    self.term.write(b"\x1b[?2026;0$y" * asked_2026)

            asked_dsr = seen.count(b"\x1b[5n") - self.tail.count(b"\x1b[5n")
            if asked_dsr > 0:
                self.dsr_queries += asked_dsr
                if self.answer_dsr:
                    self.term.write(b"\x1b[0n" * asked_dsr)

            if b"\x1b]11;?" in seen and b"\x1b]11;?" not in self.tail:
                self.term.write(b"\x1b]11;rgb:1010/1010/1010\x1b\\")

            self.tail = seen[-16:]
            before_txt = self.screen.text()
            self.screen.feed(data)
            after_txt = self.screen.text()
            if after_txt != before_txt:
                self.frame_events.append((now, after_txt))

    def send(self, data: bytes) -> None:
        self.term.write(data)

    def paste(self, text_val: str, submit: bool = False) -> None:
        self.send(b"\x1b[200~" + text_val.encode("utf-8") + b"\x1b[201~")
        if submit:
            self.send(b"\r")

    def shows(self, needle: str) -> bool:
        return needle in self.screen.text()

    def until(self, pred, desc: str, timeout: float = 35.0, poll: float = 0.005) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout
        while time.perf_counter() < deadline:
            self.drain()
            if pred():
                return (time.perf_counter() - t0) * 1000.0
            if not self.term.alive():
                time.sleep(0.05)
                self.drain()
                if pred():
                    return (time.perf_counter() - t0) * 1000.0
                raise AssertionError(f"Process exited early while waiting for {desc}\n--- screen ---\n{self.screen.text()}")
            time.sleep(poll)
        raise AssertionError(f"Timeout ({timeout}s) waiting for {desc}\n--- screen ---\n{self.screen.text()}")

    def settled(self, quiet: float = 0.35, timeout: float = 35.0) -> None:
        spin = set("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
        still = None
        deadline = time.perf_counter() + timeout
        while time.perf_counter() < deadline:
            self.drain()
            rows = self.screen.text().rstrip("\n").split("\n")[-3:]
            if any(ch in spin for r in rows for ch in r):
                still = None
            elif still is None:
                still = time.perf_counter()
            elif time.perf_counter() - still >= quiet:
                return
            time.sleep(0.015)
        raise AssertionError(f"Window never settled\n--- screen ---\n{self.screen.text()}")

    def close(self) -> None:
        if self.term.alive():
            try:
                self.send(b"\x03\x03")
            except OSError:
                pass
            if not self.term.wait(4):
                self.term.kill()


def write_provider_config(home: Path, port: int, extra_toml: str = "", idle_lifetime: str = "1s") -> None:
    home.mkdir(parents=True, exist_ok=True)
    cfg = (
        '[ui]\nmouse = true\nsidebar = true\n'
        f'[host]\nidle_lifetime = "{idle_lifetime}"\n'
        '[classifier]\nenabled = false\n'
        '[retry]\ninitial_delay = "100ms"\nmax_delay = "200ms"\nmax_attempts = 2\n'
        f'{extra_toml}\n'
        '[providers]\ndefault = "fake"\n'
        '[[providers.list]]\nname = "fake"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\n'
        'auth = { header = "Authorization", prefix = "Bearer " }\n'
        '[[providers.list.models]]\nid = "fake-model"\nthinking = false\ncontext = 128000\n'
    )
    (home / "abyssal.toml").write_text(cfg, encoding="utf-8")


def seed_interactive_session(
    bin_path: str,
    home: Path,
    proj: Path,
    prompt_text: str,
    expect_text: str,
    auto_mode: bool = False,
) -> None:
    w = IsoWindow(bin_path, ["-project", str(proj)], home, rows=32, cols=130)
    try:
        w.until(lambda: w.shows("fake-model"), "seed initial paint")
        if auto_mode:
            w.paste("/mode auto", submit=True)
            time.sleep(0.35)
            w.drain()
        w.paste(prompt_text, submit=True)
        w.until(lambda: w.shows(expect_text), f"seed expect {expect_text}")
        w.settled()
        w.paste("/q", submit=True)
        w.term.wait(6.0)
    finally:
        w.close()


def run_cli(
    bin_path: str,
    args: list[str],
    home: Path,
    extra_env: dict[str, str] | None = None,
    timeout: float = 45.0,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    env = dict(os.environ)
    env["ABYSSAL_HOME"] = str(home)
    env["ABYSSAL_NO_UPDATE_CHECK"] = "1"
    env["HOME"] = str(home.parent)
    if WINDOWS:
        env["USERPROFILE"] = str(home.parent)
        env["LOCALAPPDATA"] = str(home.parent / "AppData" / "Local")
    env.pop("RUNE_HOME", None)
    env.pop("ABYSSAL_PROCESS_TREE", None)
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        [bin_path, *args],
        env=env,
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )


def convert_abyssal_home_to_legacy_rune(stage_home: Path, legacy_rune_dir: Path) -> None:
    """Turn a real engine-created Abyssal home into an authentic legacy `.rune` home."""
    if legacy_rune_dir.exists():
        shutil.rmtree(legacy_rune_dir)
    shutil.copytree(stage_home, legacy_rune_dir)
    owner_marker = legacy_rune_dir / ".atoryn-abyssal-owner.json"
    if owner_marker.exists():
        owner_marker.unlink()
    src_db = legacy_rune_dir / "abyssal.db"
    dst_db = legacy_rune_dir / "rune.db"
    for suffix in ("-wal", "-shm"):
        wal = legacy_rune_dir / f"abyssal.db{suffix}"
        if wal.exists():
            wal.rename(legacy_rune_dir / f"rune.db{suffix}")
    if src_db.exists():
        src_db.rename(dst_db)
        conn = sqlite3.connect(str(dst_db))
        try:
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE);")
            conn.execute("PRAGMA application_id = 0;")
            conn.commit()
        finally:
            conn.close()
    src_cfg = legacy_rune_dir / "abyssal.toml"
    if src_cfg.exists():
        src_cfg.rename(legacy_rune_dir / "rune.toml")
    # Rewrite internal paths inside stage_home to legacy_rune_dir so they mirror real Rune data
    old_prefix = str(stage_home)
    new_prefix = str(legacy_rune_dir)
    for jsonl in legacy_rune_dir.rglob("*.jsonl"):
        txt = jsonl.read_text(encoding="utf-8", errors="replace")
        if old_prefix in txt or old_prefix.replace("\\", "\\\\") in txt:
            txt = txt.replace(old_prefix.replace("\\", "\\\\"), new_prefix.replace("\\", "\\\\"))
            txt = txt.replace(old_prefix, new_prefix)
            jsonl.write_text(txt, encoding="utf-8")


# ─── Scenario Runner Infrastructure ──────────────────────────────────────────

class Recorder:
    def __init__(self, out_dir: Path):
        self.out_dir = out_dir
        self.out_dir.mkdir(parents=True, exist_ok=True)
        self.checks: list[dict] = []
        self.metrics: dict[str, object] = {}

    def check(self, scenario: str, name: str, passed: bool, detail: str, **data) -> None:
        status_label = "PASS" if passed else "FAIL"
        print(f"[{status_label}] {scenario} :: {name} — {detail}", flush=True)
        entry = {"scenario": scenario, "name": name, "passed": bool(passed), "detail": detail}
        if data:
            entry["data"] = data
        self.checks.append(entry)

    def metric(self, key: str, value: object) -> None:
        self.metrics[key] = value
        print(f"[METRIC] {key} = {json.dumps(value)}", flush=True)


# ─── S01, S03, S04: Migration, ID Collision, Config & JSONL Paths, Usage Sync ─

def run_migration_and_rebrand_suite(bin_path: str, base_tmp: Path, rec: Recorder) -> None:
    root = Path(tempfile.mkdtemp(prefix="S01_Migrate.", dir=base_tmp))
    proj_rune = root / "proj_rune"
    proj_abyss = root / "proj_abyss"
    proj_rune.mkdir()
    proj_abyss.mkdir()
    stage_rune = root / "stage_rune_build"
    legacy_rune = root / ".rune"
    dst_home = root / "atoryn" / "abyssal"

    prov = ScenarioProvider()
    try:
        # 1. Build authentic legacy `.rune` home with real session #1 + background log + memory
        write_provider_config(stage_rune, prov.port)
        bg_cmd = "Write-Output 'LEGACY_BG_OUT_1'" if WINDOWS else "echo LEGACY_BG_OUT_1"
        prov.queue(
            _LIVE.tool("terminal_use", {
                "action": "Start a background command to create background.jsonl.",
                "command": bg_cmd,
                "run_in_background": True,
            }),
            answer_with_usage("RUNE_LEGACY_SESSION_ONE_REPLY", 200, 50, cached_tokens=50),
        )
        seed_interactive_session(
            bin_path,
            stage_rune,
            proj_rune,
            "RUNE_LEGACY_COLLIDING_PROMPT",
            "RUNE_LEGACY_SESSION_ONE_REPLY",
            auto_mode=True,
        )
        time.sleep(1.5)  # Allow 1s host idle_lifetime to release flock cleanly
        convert_abyssal_home_to_legacy_rune(stage_rune, legacy_rune)

        # Add legacy config paths (S03) & legacy project memory (S04 / B7)
        legacy_cfg = legacy_rune / "rune.toml"
        cfg_txt = legacy_cfg.read_text(encoding="utf-8")
        abs_rule_path = str(legacy_rune / "custom_classifier.md").replace("\\", "\\\\")
        cfg_txt += (
            '\n# Legacy path rewrite probe\n'
            'legacy_tilde_comment = "~/.rune/custom.toml"\n'
            f'legacy_abs_comment = "{abs_rule_path}"\n'
        )
        legacy_cfg.write_text(cfg_txt, encoding="utf-8")
        for proj_dir in (legacy_rune / "projects").glob("*"):
            mem_dir = proj_dir / "memory"
            mem_dir.mkdir(parents=True, exist_ok=True)
            (mem_dir / "MEMORY.md").write_text("# Legacy Rune Memory Sync Probe\n", encoding="utf-8")

        # 2. Test fresh migration config rewrite first into an isolated fresh_dst (S03)
        fresh_dst = root / "fresh_dst_home"
        m_fresh = run_cli(
            bin_path,
            ["-migrate", "--from", str(legacy_rune), "--yes", "--json"],
            fresh_dst,
        )
        migrated_toml = (fresh_dst / "abyssal.toml").read_text(encoding="utf-8") if (fresh_dst / "abyssal.toml").exists() else ""
        has_stale_tilde = "~/.rune" in migrated_toml
        has_stale_abs = str(legacy_rune) in migrated_toml or str(legacy_rune).replace("\\", "\\\\") in migrated_toml
        wrong_win_tilde = WINDOWS and ("~/.atoryn/abyssal" in migrated_toml)
        rec.check(
            "S03_config_rewrite",
            "os_aware_config_path_rewrite",
            (m_fresh.returncode == 0) and (not has_stale_tilde) and (not has_stale_abs) and (not wrong_win_tilde),
            f"rc={m_fresh.returncode}, stale_tilde={has_stale_tilde}, stale_abs={has_stale_abs}, wrong_win_tilde={wrong_win_tilde}",
        )

        # 3. Build native destination `dst_home` with its OWN native session #1 & #2 (different project -> ID collision!)
        write_provider_config(dst_home, prov.port)
        prov.queue(answer_with_usage("ABYSSAL_NATIVE_ONE_REPLY", 120, 30, cached_tokens=20))
        seed_interactive_session(bin_path, dst_home, proj_abyss, "ABYSSAL_NATIVE_PROMPT_1", "ABYSSAL_NATIVE_ONE_REPLY")
        prov.queue(answer_with_usage("ABYSSAL_NATIVE_TWO_REPLY", 140, 35, cached_tokens=20))
        seed_interactive_session(bin_path, dst_home, proj_abyss, "ABYSSAL_NATIVE_PROMPT_2", "ABYSSAL_NATIVE_TWO_REPLY")
        time.sleep(1.5)  # Allow 1s host idle_lifetime to release flock before sync

        # Warm GlobalUsageCache BEFORE `--sync` (S04 / B5)
        u_before = run_cli(bin_path, ["-usage", "all", "--json"], dst_home)
        before_json = json.loads(u_before.stdout) if u_before.returncode == 0 and u_before.stdout.strip() else {}
        sessions_before = len(before_json.get("sessions", []))

        # 4. Run `--sync --yes` where legacy session #1 collides with native session #1 -> remaps to #3
        sync_res = run_cli(
            bin_path,
            ["-migrate", "--from", str(legacy_rune), "--sync", "--yes", "--json"],
            dst_home,
        )
        remapped_meta_files = list((dst_home / "projects").glob("*/sessions/3/meta.json"))
        meta_id_val = None
        if remapped_meta_files:
            meta_id_val = json.loads(remapped_meta_files[0].read_text(encoding="utf-8")).get("id")

        # Verify through real CLI `-usage 1 --json` and `-usage 3 --json` + `JsonlStore` view
        u_s1 = run_cli(bin_path, ["-usage", "1", "--json"], dst_home)
        u_s3 = run_cli(bin_path, ["-usage", "3", "--json"], dst_home)
        rec.check(
            "S01_sync_id_collision",
            "remapped_session_meta_id_updated",
            (sync_res.returncode == 0) and (meta_id_val == 3) and (u_s1.returncode == 0) and (u_s3.returncode == 0),
            f"sync_rc={sync_res.returncode}, sessions/3/meta.json id={meta_id_val} (expected 3), usage_1_rc={u_s1.returncode}, usage_3_rc={u_s3.returncode}",
            meta_id=meta_id_val,
        )

        # Check stale legacy paths inside remapped session #3 JSONL files (S04 / B5)
        stale_jsonl_refs = []
        for jf in (dst_home / "projects").glob("*/sessions/3/*.jsonl"):
            content = jf.read_text(encoding="utf-8", errors="replace")
            if str(legacy_rune) in content or str(legacy_rune).replace("\\", "\\\\") in content or "/sessions/1/" in content or "\\\\sessions\\\\1\\\\" in content:
                stale_jsonl_refs.append(jf.name)
        rec.check(
            "S04_jsonl_and_cache",
            "migrated_jsonl_paths_rewritten",
            len(stale_jsonl_refs) == 0,
            f"stale_jsonl_files={stale_jsonl_refs}",
        )

        # Check GlobalUsageCache invalidation immediately after `--sync`
        u_after = run_cli(bin_path, ["-usage", "all", "--json"], dst_home)
        after_json = json.loads(u_after.stdout) if u_after.returncode == 0 and u_after.stdout.strip() else {}
        sessions_after = len(after_json.get("sessions", []))
        rec.check(
            "S04_jsonl_and_cache",
            "global_usage_cache_refreshes_after_sync",
            sessions_after == sessions_before + 1,
            f"sessions_before={sessions_before}, sessions_after={sessions_after} (expected {sessions_before + 1})",
        )

        # Check project memory synced on `--sync` (B7)
        synced_memories = list((dst_home / "projects").glob("*/memory/MEMORY.md"))
        rec.check(
            "S04_jsonl_and_cache",
            "project_memory_synced",
            any("Legacy Rune Memory Sync Probe" in m.read_text(encoding="utf-8", errors="replace") for m in synced_memories),
            f"synced_memory_files={len(synced_memories)}",
        )
    finally:
        prov.close()


# ─── S02: Cross-OS Lock-Holder Detection, Fallback `abyssal` Binary, & Safety ─

def run_lock_holder_suite(bin_path: str, base_tmp: Path, rec: Recorder) -> None:
    root = Path(tempfile.mkdtemp(prefix="S02_Locks.", dir=base_tmp))
    home_target = root / "home_target"
    home_foreign = root / "home_foreign"
    proj_a = root / "proj_a"
    proj_b = root / "proj_b"
    proj_a.mkdir()
    proj_b.mkdir()

    # Copy binary to anti-collision fallback name `abyssal` / `abyssal.exe`
    fallback_bin = root / ("abyssal.exe" if WINDOWS else "abyssal")
    shutil.copy2(bin_path, fallback_bin)
    if not WINDOWS:
        os.chmod(fallback_bin, 0o755)

    prov = ScenarioProvider()
    win_target = None
    win_foreign = None
    win_mig = None
    try:
        write_provider_config(home_target, prov.port, idle_lifetime="30s")
        write_provider_config(home_foreign, prov.port, idle_lifetime="30s")

        # Prepare a valid legacy `.rune` home so `abyss -migrate` can inspect & force-kill locks on `home_target`
        stage_src = root / "stage_src"
        legacy_src = root / ".rune"
        write_provider_config(stage_src, prov.port)
        prov.queue(_LIVE.text("SEED_SRC"))
        seed_interactive_session(bin_path, stage_src, proj_a, "seed legacy", "SEED_SRC")
        time.sleep(1.5)
        convert_abyssal_home_to_legacy_rune(stage_src, legacy_src)

        # Start an active TUI session holding lock on `legacy_src` (via RUNE_HOME/ABYSSAL_HOME copy)
        # AND an active TUI session using fallback binary `abyssal` on `dst_fresh` skeleton, plus `win_foreign`!
        dst_fresh = root / "dst_fresh"
        # Start fallback `abyssal` holding an active lock inside `legacy_src_live` (a real locked source home)
        legacy_live = root / "legacy_live_rune"
        shutil.copytree(legacy_src, legacy_live)
        # Also create an empty skeleton destination with an active fallback `abyssal` process holding lock!
        write_provider_config(dst_fresh, prov.port, idle_lifetime="30s")
        # Remove config/db content markers after opening? Easier: hold active session lock on `home_target` AND test fresh migrate where `legacy_src` has active `rune` / fallback `abyssal`!
        rune_bin = root / ("rune.exe" if WINDOWS else "rune")
        shutil.copy2(bin_path, rune_bin)
        if not WINDOWS:
            os.chmod(rune_bin, 0o755)

        # Hold an active session lock inside `home_target` using fallback binary `abyssal`
        win_target = IsoWindow(str(fallback_bin), ["-project", str(proj_a)], home_target, rows=30, cols=120)
        win_target.until(lambda: win_target.shows("fake-model"), "target TUI ready")
        prov.queue(_LIVE.text("ACTIVE_TARGET_SESSION"))
        win_target.paste("open session lock", submit=True)
        win_target.until(lambda: win_target.shows("ACTIVE_TARGET_SESSION"), "target session lock held")

        # Start a completely separate TUI session in `home_foreign` using `abyss`
        win_foreign = IsoWindow(bin_path, ["-project", str(proj_b)], home_foreign, rows=30, cols=120)
        win_foreign.until(lambda: win_foreign.shows("fake-model"), "foreign TUI ready")
        prov.queue(_LIVE.text("ACTIVE_FOREIGN_SESSION"))
        win_foreign.paste("foreign session lock", submit=True)
        win_foreign.until(lambda: win_foreign.shows("ACTIVE_FOREIGN_SESSION"), "foreign session lock held")

        # Measure `-migrate --check --json` lock detection speed (catches macOS `lsof` DNS stall)
        t0 = time.perf_counter()
        chk = run_cli(bin_path, ["-migrate", "--from", str(legacy_src), "--check", "--json"], home_target)
        check_ms = (time.perf_counter() - t0) * 1000.0
        chk_json = json.loads(chk.stdout) if chk.returncode == 0 and chk.stdout.strip() else {}
        dst_busy = bool((chk_json.get("destination_locks") or {}).get("session_ids") or (chk_json.get("destination_locks") or {}).get("host_locked"))
        rec.metric("s02_migrate_check_ms", round(check_ms, 2))
        rec.check(
            "S02_lock_holders",
            "detect_active_locks_fast",
            chk.returncode == 0 and dst_busy and check_ms < 4000.0,
            f"check_ms={check_ms:.1f}ms (threshold <4000ms), dst_busy={dst_busy}, rc={chk.returncode}",
            check_ms=round(check_ms, 2),
        )

        # S02a: Fresh `abyss -migrate` when empty-skeleton destination has active fallback `abyssal` process!
        skel_home = root / "skel_home"
        win_skel = IsoWindow(str(fallback_bin), ["-project", str(proj_a)], skel_home, rows=30, cols=120)
        try:
            win_skel.until(lambda: win_skel.shows("fake-model"), "skeleton TUI ready")
            win_mig_fresh = IsoWindow(
                bin_path,
                ["-migrate", "--from", str(legacy_src)],
                skel_home,
                rows=32,
                cols=130,
            )
            saw_fresh_lock_prompt = False
            try:
                win_mig_fresh.until(
                    lambda: "active" in win_mig_fresh.screen.text().lower()
                    or "force" in win_mig_fresh.screen.text().lower()
                    or "kill" in win_mig_fresh.screen.text().lower()
                    or "stop" in win_mig_fresh.screen.text().lower(),
                    "fresh migrate active lock prompt",
                    timeout=8.0,
                )
                saw_fresh_lock_prompt = True
                win_mig_fresh.send(b"\r")
                time.sleep(1.5)
            except AssertionError:
                pass
            finally:
                win_mig_fresh.close()

            skel_stopped = not win_skel.term.alive()
            foreign_survived_fresh = win_foreign.term.alive()
            rec.check(
                "S02_lock_holders",
                "fallback_abyssal_binary_detected_and_stopped_on_fresh_migrate",
                saw_fresh_lock_prompt and skel_stopped,
                f"saw_fresh_lock_prompt={saw_fresh_lock_prompt}, fallback_abyssal_stopped={skel_stopped}",
            )
            rec.check(
                "S02_lock_holders",
                "foreign_abyssal_home_process_unharmed",
                foreign_survived_fresh,
                f"foreign_abyssal_home_alive={foreign_survived_fresh} (must NOT kill unrelated ABYSSAL_HOME processes)",
            )
        finally:
            win_skel.close()

        # S02b (Temuan Baru T2): Interactive `abyss -migrate --sync` on initialized `home_target` with active lock
        win_mig = IsoWindow(
            bin_path,
            ["-migrate", "--from", str(legacy_src), "--sync"],
            home_target,
            rows=32,
            cols=130,
        )
        saw_sync_lock_prompt = False
        try:
            win_mig.until(
                lambda: "force" in win_mig.screen.text().lower()
                or "kill" in win_mig.screen.text().lower()
                or "stop" in win_mig.screen.text().lower(),
                "sync active lock resolution prompt",
                timeout=6.0,
            )
            saw_sync_lock_prompt = True
            win_mig.send(b"\r")
            time.sleep(1.5)
        except AssertionError:
            pass
        target_stopped = not win_target.term.alive()
        rec.check(
            "S02_lock_holders",
            "interactive_sync_offers_force_kill_lock_resolution",
            saw_sync_lock_prompt and target_stopped,
            f"saw_sync_lock_prompt={saw_sync_lock_prompt}, target_stopped={target_stopped}",
        )
    finally:
        for w in (win_mig, win_target, win_foreign):
            if w is not None:
                w.close()
        prov.close()


# ─── S05 & S06: Point 8 — Terminal Timeout, Post-Exit Drain, ConPTY Flush, WMI ─

def run_terminal_and_sandbox_suite(bin_path: str, base_tmp: Path, rec: Recorder) -> None:
    root = Path(tempfile.mkdtemp(prefix="S05_Term.", dir=base_tmp))
    home = root / "home"
    proj = root / "project"
    proj.mkdir()

    prov = ScenarioProvider()
    win = None
    try:
        # Set a tight 3s command_timeout so pre-spawn overhead & post-exit trickle bypass are obvious
        write_provider_config(home, prov.port, '[terminal]\ncommand_timeout = "3s"\n')
        win = IsoWindow(bin_path, ["-project", str(proj)], home, rows=36, cols=140)
        win.until(lambda: win.shows("fake-model"), "S05 initial paint")
        win.paste("/mode auto", submit=True)
        time.sleep(0.35)
        win.drain()

        # S05a: Exact wall-clock bound from ToolCall to completion/background-move
        sleep_cmd = "Start-Sleep -Seconds 9" if WINDOWS else "sleep 9"
        t_holder: dict[str, float] = {}

        def send_sleep_tool(h, stream):
            t_holder["tool_sent"] = time.perf_counter()
            _LIVE.tool("terminal_use", {
                "action": "Sleep past the 3s foreground timeout.",
                "command": sleep_cmd,
            })(h, stream)

        def capture_sleep_result(h, stream):
            t_holder["result_received"] = time.perf_counter()
            _LIVE.text("S05A_DONE")(h, stream)

        prov.queue(send_sleep_tool, capture_sleep_result)
        win.paste("run timeout test", submit=True)
        win.until(lambda: win.shows("S05A_DONE"), "S05a finished", timeout=45.0)
        win.settled()
        wall_ms = (t_holder["result_received"] - t_holder["tool_sent"]) * 1000.0
        rec.metric("s05a_timeout_3s_actual_wall_ms", round(wall_ms, 1))
        # 3000ms timeout + reasonable IPC/HTTP round-trip margin (<= 4500ms; >4500ms means pre-spawn was uncounted)
        rec.check(
            "S05_terminal_timeout",
            "wallclock_includes_spawn_and_respects_timeout",
            wall_ms <= 4500.0,
            f"configured=3000ms, actual_wall={wall_ms:.1f}ms (threshold <=4500ms)",
            wall_ms=round(wall_ms, 1),
        )

        # S05b: Post-exit child trickle (<100ms intervals) bypassing BOTH drain_after_exit (200ms) AND 3s timeout!
        if WINDOWS:
            trickle_cmd = (
                "Start-Job -ScriptBlock { 1..120 | ForEach-Object { Write-Output $_; Start-Sleep -Milliseconds 40 } } | Out-Null; "
                "powershell -NoLogo -NoProfile -Command \"1..110 | ForEach-Object { [Console]::Out.WriteLine('T' + $_); Start-Sleep -Milliseconds 45 }\" &"
            )
            # Reliable background child sharing ConPTY handle on Windows PowerShell while parent exits:
            py_exe = sys.executable.replace("\\", "\\\\")
            trickle_cmd = (
                f'Start-Process -NoNewWindow -FilePath "{py_exe}" '
                '-ArgumentList "-c","import time,sys;[print(i,flush=True) or time.sleep(0.04) for i in range(130)]"; '
                'Write-Output "PARENT_EXITED_EARLY"; exit 0'
            )
        else:
            trickle_cmd = (
                '(for i in $(seq 1 130); do echo "TRICKLE_$i"; sleep 0.04; done) &\n'
                'echo "PARENT_EXITED_EARLY"\n'
                'exit 0'
            )

        t_trickle: dict[str, float] = {}

        def send_trickle_tool(h, stream):
            t_trickle["sent"] = time.perf_counter()
            _LIVE.tool("terminal_use", {
                "action": "Exit parent shell immediately while child trickles every 40ms.",
                "command": trickle_cmd,
            })(h, stream)

        def capture_trickle_result(h, stream):
            t_trickle["recv"] = time.perf_counter()
            _LIVE.text("S05B_DONE")(h, stream)

        prov.queue(send_trickle_tool, capture_trickle_result)
        win.paste("run post-exit trickle test", submit=True)
        win.until(lambda: win.shows("S05B_DONE"), "S05b finished", timeout=35.0)
        win.settled()
        trickle_ms = (t_trickle["recv"] - t_trickle["sent"]) * 1000.0
        rec.metric("s05b_post_exit_trickle_wall_ms", round(trickle_ms, 1))
        # Parent exited at ~100ms, drain_after_exit is 200ms, timeout is 3000ms.
        # Before-fix runs the full ~5500-6500ms! After-fix finishes within drain (<1800ms) or at worst <=3500ms.
        rec.check(
            "S05_terminal_timeout",
            "post_exit_child_trickle_bounded_by_drain_and_timeout",
            trickle_ms <= 2200.0,
            f"trickle_wall={trickle_ms:.1f}ms (parent exited at ~0.1s, drain=200ms, timeout=3000ms)",
            trickle_ms=round(trickle_ms, 1),
        )

        # S06a: Fast-exit heavy output tail flush (ConPTY ClosePseudoConsole ordering)
        if WINDOWS:
            burst_cmd = '1..120 | ForEach-Object { [Console]::Out.WriteLine("LINE_BURST_" + $_) }; [Console]::Out.WriteLine("FINAL_TAIL_MARKER_83"); exit 0'
        else:
            burst_cmd = 'for i in $(seq 1 120); do echo "LINE_BURST_$i"; done; echo "FINAL_TAIL_MARKER_83"; exit 0'

        prov.queue(
            _LIVE.tool("terminal_use", {
                "action": "Print 120 lines and exit immediately to verify tail flush.",
                "command": burst_cmd,
            }),
            _LIVE.text("S06A_DONE"),
        )
        before_idx = len(prov.main_calls())
        win.paste("run burst tail flush", submit=True)
        win.until(lambda: win.shows("S06A_DONE"), "S06a finished", timeout=30.0)
        win.settled()
        new_calls = prov.main_calls()[before_idx:]
        tail_payload = json.dumps(new_calls[-1]["body"]) if new_calls else ""
        has_tail = "FINAL_TAIL_MARKER_83" in tail_payload
        rec.check(
            "S06_tail_and_sysinfo",
            "fast_exit_tail_output_preserved",
            has_tail,
            f"FINAL_TAIL_MARKER_83 present={has_tail}",
        )

        # S06b: Real sandbox system specification check
        win.close()
        win = None
        write_provider_config(home, prov.port, '[terminal]\ncommand_timeout = "15s"\n')
        win = IsoWindow(bin_path, ["-project", str(proj)], home, rows=36, cols=140)
        win.until(lambda: win.shows("fake-model"), "S06b paint")
        win.paste("/mode auto", submit=True)
        time.sleep(0.35)
        win.drain()

        if WINDOWS:
            # Test both WMI (`Get-CimInstance`) and direct Registry/Environment under Windows sandbox!
            wmi_probe_cmd = (
                'Write-Output "===ECHO_HEADER==="; '
                '$t0 = [Diagnostics.Stopwatch]::StartNew(); '
                'try { $cpu = (Get-CimInstance Win32_Processor -ErrorAction Stop | Select-Object -First 1 -ExpandProperty Name); '
                'Write-Output ("WMI_CPU=" + $cpu) } catch { Write-Output ("WMI_ERR=" + $_.Exception.Message) }; '
                'Write-Output ("WMI_MS=" + $t0.ElapsedMilliseconds); '
                '$regCpu = (Get-ItemProperty "HKLM:\\HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0").ProcessorNameString; '
                'Write-Output ("REG_CPU=" + $regCpu); '
                'Write-Output ("CORES=" + [Environment]::ProcessorCount)'
            )
        elif MACOS:
            wmi_probe_cmd = 'echo "===ECHO_HEADER==="; sysctl -n machdep.cpu.brand_string || uname -m; sysctl -n hw.ncpu'
        else:
            wmi_probe_cmd = 'echo "===ECHO_HEADER==="; uname -srm; nproc'

        t_sys0 = time.perf_counter()
        before_sys = len(prov.main_calls())
        prov.queue(
            _LIVE.tool("terminal_use", {
                "action": "Inspect host CPU and system specs inside sandbox.",
                "command": wmi_probe_cmd,
            }),
            _LIVE.text("S06B_SYS_DONE"),
        )
        win.paste("inspect system specs", submit=True)
        win.until(lambda: win.shows("S06B_SYS_DONE"), "S06b sysinfo done", timeout=40.0)
        sys_ms = (time.perf_counter() - t_sys0) * 1000.0
        sys_calls = prov.main_calls()[before_sys:]
        sys_result_dump = json.dumps(sys_calls[-1]["body"].get("messages", [])[-2:]) if sys_calls else ""
        rec.metric("s06b_sandbox_sysinfo_wall_ms", round(sys_ms, 1))
        rec.metric("s06b_sandbox_sysinfo_excerpt", sys_result_dump[:900])
        if WINDOWS:
            has_reg_cpu = "REG_CPU=" in sys_result_dump and "CORES=" in sys_result_dump
            rec.check(
                "S06_tail_and_sysinfo",
                "windows_sandbox_sysinfo_non_empty_and_bounded",
                has_reg_cpu and sys_ms < 16000.0,
                f"sys_ms={sys_ms:.1f}ms, has_reg_cpu={has_reg_cpu}, excerpt={sys_result_dump[:260]}",
            )
        else:
            rec.check(
                "S06_tail_and_sysinfo",
                "unix_sandbox_sysinfo_non_empty",
                "===ECHO_HEADER===" in sys_result_dump,
                f"sys_ms={sys_ms:.1f}ms",
            )
    finally:
        if win is not None:
            win.close()
        prov.close()


# ─── S07: Point 9 — Settings Hold-Down Frame Pacing & Latency + PNGs ─────────

def _selected_settings_line(screen_text: str) -> str:
    for line in screen_text.splitlines():
        if "❯" in line or "›" in line:
            return line.strip()
    return ""


def run_frame_pacing_suite(bin_path: str, base_tmp: Path, rec: Recorder, out_dir: Path) -> None:
    root = Path(tempfile.mkdtemp(prefix="S07_Pacing.", dir=base_tmp))
    home = root / "home"
    proj = root / "project"
    proj.mkdir()

    prov = ScenarioProvider()
    win = None
    try:
        write_provider_config(home, prov.port)
        # Mode: DSR answered (`\x1b[5n` -> `\x1b[0n`), DEC 2026 NOT answered (`answer_dec2026=None`)
        # This reproduces exact Windows ConHost / non-2026 ConPTY / Konsole pacing!
        win = IsoWindow(
            bin_path,
            ["-project", str(proj)],
            home,
            rows=38,
            cols=150,
            answer_dsr=True,
            answer_dec2026=None,
        )
        win.until(lambda: win.shows("fake-model"), "S07 initial paint")
        win.paste("/settings", submit=True)
        win.until(lambda: win.shows("SETTINGS") or win.shows("Appearance") or win.shows("Tools"), "S07 settings open")
        # Enter TOOLS section directly via Tab (focus section bar) + Right x5 + Enter + Down (into list)
        win.send(b"\t")
        time.sleep(0.05)
        for _ in range(5):
            win.send(b"\x1b[C")
            time.sleep(0.04)
            win.drain()
        win.send(b"\r")
        time.sleep(0.12)
        win.send(b"\x1b[B")
        time.sleep(0.15)
        win.drain()
        save_screen_png(win.screen, out_dir / f"s07_settings_start_{OS_TAG}.png")

        # Subtest 7a: Key-release inside `QUIET` (12ms) freeze measurement!
        # Send 1st Down so a frame paints & gets `\x1b[0n` (`self.answered = now`), then 3ms later send 2nd Down and STOP.
        before_sel = _selected_settings_line(win.screen.text())
        win.send(b"\x1b[B")
        win.until(lambda: _selected_settings_line(win.screen.text()) != before_sel, "first Down painted", timeout=5.0, poll=0.001)
        mid_sel = _selected_settings_line(win.screen.text())
        time.sleep(0.003)  # Right inside the 12ms QUIET window!
        t_rel0 = time.perf_counter()
        win.send(b"\x1b[B")
        win.until(lambda: _selected_settings_line(win.screen.text()) != mid_sel, "second Down painted after release", timeout=5.0, poll=0.001)
        release_settle_ms = (time.perf_counter() - t_rel0) * 1000.0
        rec.metric("s07a_quiet_window_key_release_ms", round(release_settle_ms, 2))
        rec.check(
            "S07_frame_pacing",
            "no_250ms_stall_on_key_release_during_quiet_window",
            release_settle_ms < 80.0,
            f"release_settle_ms={release_settle_ms:.2f}ms (before-fix stalls ~240-260ms in recv_timeout(250ms); threshold <80ms)",
            release_settle_ms=round(release_settle_ms, 2),
        )

        # Subtest 7b: 48x continuous held-Down repeat at 30 Hz (every 33ms, mixing standard & Kitty `:2` repeat)
        win.frame_events.clear()
        distinct_selections: list[tuple[float, str]] = []
        last_sel = _selected_settings_line(win.screen.text())
        t_burst0 = time.perf_counter()
        steps = 36
        for i in range(steps):
            # Alternate Down and Up blocks of 12 so we never clamp at bottom of list
            going_down = (i // 12) % 2 == 0
            seq = (b"\x1b[1;1:2B" if i % 2 == 1 else b"\x1b[B") if going_down else (b"\x1b[1;1:2A" if i % 2 == 1 else b"\x1b[A")
            win.send(seq)
            step_end = time.perf_counter() + 0.033
            while time.perf_counter() < step_end:
                if win.drain():
                    cur_sel = _selected_settings_line(win.screen.text())
                    if cur_sel and cur_sel != last_sel:
                        distinct_selections.append((time.perf_counter(), cur_sel))
                        last_sel = cur_sel
                time.sleep(0.002)
            if i == steps // 2:
                save_screen_png(win.screen, out_dir / f"s07_settings_mid_{OS_TAG}.png")

        # Drain trailing frames up to 400ms after release
        tail_end = time.perf_counter() + 0.4
        while time.perf_counter() < tail_end:
            if win.drain():
                cur_sel = _selected_settings_line(win.screen.text())
                if cur_sel and cur_sel != last_sel:
                    distinct_selections.append((time.perf_counter(), cur_sel))
                    last_sel = cur_sel
            time.sleep(0.002)
        save_screen_png(win.screen, out_dir / f"s07_settings_end_{OS_TAG}.png")

        gaps_ms = [
            (distinct_selections[k][0] - distinct_selections[k - 1][0]) * 1000.0
            for k in range(1, len(distinct_selections))
        ]
        p50 = statistics.median(gaps_ms) if gaps_ms else 999.0
        p95 = sorted(gaps_ms)[int(0.95 * (len(gaps_ms) - 1))] if gaps_ms else 999.0
        max_gap = max(gaps_ms) if gaps_ms else 999.0
        rendered_ratio = len(distinct_selections) / float(steps)

        rec.metric("s07b_hold_down_distinct_frames", len(distinct_selections))
        rec.metric("s07b_hold_down_steps_sent", steps)
        rec.metric("s07b_hold_down_rendered_ratio", round(rendered_ratio, 3))
        rec.metric("s07b_hold_down_p50_ms", round(p50, 2))
        rec.metric("s07b_hold_down_p95_ms", round(p95, 2))
        rec.metric("s07b_hold_down_max_gap_ms", round(max_gap, 2))
        rec.metric("s07_dec2026_queries_observed", win.dec2026_queries)
        rec.metric("s07_dsr_queries_observed", win.dsr_queries)

        rec.check(
            "S07_frame_pacing",
            "smooth_30hz_hold_down_without_frame_starvation",
            rendered_ratio >= 0.70 and p95 <= 75.0 and max_gap <= 140.0,
            f"frames={len(distinct_selections)}/{steps} ({rendered_ratio:.0%}), p50={p50:.1f}ms, p95={p95:.1f}ms, max={max_gap:.1f}ms",
            frames=len(distinct_selections),
            p50_ms=round(p50, 2),
            p95_ms=round(p95, 2),
            max_gap_ms=round(max_gap, 2),
        )
    finally:
        if win is not None:
            win.close()
        prov.close()


# ─── S08: Cross-OS Verification of Yesterday's Linux-Only Changes & `-usage` ─

def run_yesterday_batch_and_usage_suite(bin_path: str, base_tmp: Path, rec: Recorder, out_dir: Path) -> None:
    root = Path(tempfile.mkdtemp(prefix="S08_UsageBatch.", dir=base_tmp))
    home = root / "home"
    proj = root / "project_alpha"
    proj.mkdir()

    prov = ScenarioProvider()
    win = None
    usage_win = None
    try:
        write_provider_config(home, prov.port)

        # 1. Verify bare `abyss -usage` prints help & `-subagent inspect` is removed
        u_bare = run_cli(bin_path, ["-usage"], home)
        u_sub_removed = run_cli(bin_path, ["-subagent", "inspect", "1"], home)
        rec.check(
            "S08_usage_and_batch",
            "bare_usage_shows_help_and_subagent_removed",
            (u_bare.returncode == 0 and "-usage all" in u_bare.stdout)
            and (u_sub_removed.returncode != 0 and "unknown command" in (u_sub_removed.stdout + u_sub_removed.stderr).lower()),
            f"bare_rc={u_bare.returncode}, subagent_rc={u_sub_removed.returncode}",
        )

        # 2. Interactive session: Point 10 (TokIn separated from CacheIn), Point 11 (/rewind restore),
        #    Point 12 (Shift+Enter newline), Point 14 (cancelling compact without ellipsis), Point 3 (/q matrix)
        win = IsoWindow(bin_path, ["-project", str(proj)], home, rows=36, cols=150)
        win.until(lambda: win.shows("fake-model"), "S08 initial paint")

        # Point 12: Shift+Enter (`\x1b[13;2u`) inserts newline without submitting!
        win.send(b"LINE_ONE_SHIFT")
        win.until(lambda: win.shows("LINE_ONE_SHIFT"), "typed line one")
        win.send(b"\x1b[13;2u")
        win.send(b"LINE_TWO_SHIFT")
        win.until(lambda: win.shows("LINE_TWO_SHIFT"), "typed line two after Shift+Enter")
        time.sleep(0.25)
        win.drain()
        no_premature_submit = len(prov.main_calls()) == 0
        rec.check(
            "S08_usage_and_batch",
            "point12_shift_enter_inserts_newline_without_submit",
            no_premature_submit and win.shows("LINE_ONE_SHIFT") and win.shows("LINE_TWO_SHIFT"),
            f"calls_before_enter={len(prov.main_calls())}",
        )

        # Submit Turn 1 with prompt_tokens=100, completion_tokens=25, cached_tokens=40 -> fresh TokIn MUST be 60!
        prov.queue(answer_with_usage("TURN_ONE_ANSWER", prompt_tokens=100, completion_tokens=25, cached_tokens=40))
        win.send(b"\r")
        win.until(lambda: win.shows("TURN_ONE_ANSWER"), "Turn 1 answered")
        win.settled()

        # Check Point 10 via `abyss -usage 1 --json` (`orchestrator` role has fresh tok_in=60, cache_in=40)
        u_one = run_cli(bin_path, ["-usage", "1", "--json"], home)
        u_one_data = json.loads(u_one.stdout) if u_one.returncode == 0 and u_one.stdout.strip() else {}
        orch_row = {}
        for r in u_one_data.get("roles", []):
            if str(r.get("role", "")).lower() in ("agent", "orchestrator"):
                orch_row = r
                break
        if not orch_row:
            orch_row = u_one_data.get("orchestrator") or u_one_data.get("combined") or {}
        tok_in_val = orch_row.get("tok_in")
        cache_in_val = orch_row.get("cache_in")
        rec.check(
            "S08_usage_and_batch",
            "point10_tok_in_separated_from_cache_in",
            u_one.returncode == 0 and tok_in_val == 60 and cache_in_val == 40,
            f"rc={u_one.returncode}, orchestrator tok_in={tok_in_val} (expected 60), cache_in={cache_in_val} (expected 40)",
            raw_usage=u_one_data,
        )

        # Submit Turn 2, then test Point 14 (`/compact` cancel shows `"cancelling compact"` without `…`)
        prov.queue(answer_with_usage("TURN_TWO_ANSWER", prompt_tokens=150, completion_tokens=30, cached_tokens=50))
        win.paste("SECOND_TURN_REWIND_PROBE", submit=True)
        win.until(lambda: win.shows("TURN_TWO_ANSWER"), "Turn 2 answered")
        win.settled()

        # Slow compact response (streams partial tokens while waiting so Esc x2 cancels mid-flight cleanly)
        compact_gate = threading.Event()

        def slow_compact(h, stream):
            if stream:
                _LIVE.open_stream(h)
                _LIVE.say(h, _LIVE.delta(role="assistant", content="Compacting summary in progress... "))
                deadline = time.monotonic() + 10.0
                while not compact_gate.is_set() and time.monotonic() < deadline:
                    try:
                        h.wfile.write(b": keep-alive\n\n")
                        h.wfile.flush()
                    except OSError:
                        return
                    time.sleep(0.15)
                try:
                    _LIVE.say(h, _LIVE.finish("stop"))
                    _LIVE.close_stream(h)
                except OSError:
                    pass
                return
            compact_gate.wait(timeout=10.0)
            _LIVE.text("Compacted summary.")(h, False)

        prov.queue_compact(slow_compact, slow_compact)
        win.paste("/compact", submit=True)
        try:
            win.until(lambda: win.shows("Compacting"), "compact started", timeout=10.0)
            win.send(b"\x1b")
            time.sleep(0.22)
            win.send(b"\x1b")
            saw_clean_cancel = False
            saw_ellipsis_cancel = False
            t_c0 = time.perf_counter()
            while time.perf_counter() - t_c0 < 3.5:
                win.drain()
                txt = win.screen.text()
                if "cancelling compact…" in txt or "cancelling compact..." in txt:
                    saw_ellipsis_cancel = True
                if "cancelling compact" in txt:
                    saw_clean_cancel = True
                    break
                time.sleep(0.02)
        finally:
            compact_gate.set()
        win.settled(timeout=15.0)
        rec.check(
            "S08_usage_and_batch",
            "point14_cancelling_compact_no_ellipsis",
            (not saw_ellipsis_cancel),
            f"saw_clean_cancel={saw_clean_cancel}, saw_ellipsis_cancel={saw_ellipsis_cancel}",
        )

        # Point 11: `/rewind` to Turn 2 restores `"SECOND_TURN_REWIND_PROBE"` back into composer!
        win.paste("/rewind", submit=True)
        win.until(lambda: win.shows("Enter twice within 3s to rewind") and win.shows("SECOND_TURN_REWIND_PROBE"), "/rewind opened")
        win.send(b"\r")
        time.sleep(0.15)
        win.send(b"\r")
        win.until(
            lambda: not win.shows("Enter twice within 3s to rewind") and win.shows("SECOND_TURN_REWIND_PROBE"),
            "rewound prompt restored to composer",
        )
        rec.check(
            "S08_usage_and_batch",
            "point11_rewind_restores_prompt_to_composer",
            win.shows("SECOND_TURN_REWIND_PROBE") and not win.shows("TURN_TWO_ANSWER"),
            "Turn 2 removed from transcript and restored into composer",
        )
        # Clear restored composer text before `/q`
        win.send(b"\x15")  # Ctrl+U
        time.sleep(0.1)
        win.drain()

        # Point 3: `/q` exit matrix (6 roles, NO `Other` when no preceding notice!)
        win.paste("/q", submit=True)
        exited_ok = win.term.wait(8.0)
        win.drain()
        save_screen_png(win.screen, out_dir / f"s08_farewell_q_{OS_TAG}.png")
        raw_exit_txt = win.raw.decode("utf-8", errors="replace")
        has_orchestrator = "Orchestrator" in raw_exit_txt and "Combined" in raw_exit_txt
        has_spurious_other = "\nOther\n" in raw_exit_txt or "\r\nOther\r\n" in raw_exit_txt
        rec.check(
            "S08_usage_and_batch",
            "point3_q_exit_matrix_clean_without_spurious_other",
            exited_ok and has_orchestrator and (not has_spurious_other),
            f"exited={exited_ok}, has_orchestrator={has_orchestrator}, spurious_other={has_spurious_other}",
        )
        win = None

        # 3. Point 5 & 6: Seed 80-turn session in SQLite + JSONL and measure `-resume 1` startup & typing echo ms
        sess_folder = next((home / "projects").glob("*/sessions/1"), None)
        if sess_folder is not None:
            s_jsonl = sess_folder / "session.jsonl"
            existing_lines = s_jsonl.read_text(encoding="utf-8").splitlines()
            extra_rows = []
            base_id = 50
            for idx in range(80):
                extra_rows.append(json.dumps({
                    "id": base_id + idx * 2,
                    "turn": idx + 3,
                    "role": "user",
                    "content": f"Synthetic benchmark user prompt number {idx} for cross-OS resume speed measurement.",
                    "created_at": 1700000000000 + idx * 1000,
                }))
                extra_rows.append(json.dumps({
                    "id": base_id + idx * 2 + 1,
                    "turn": idx + 3,
                    "role": "assistant",
                    "content": (f"Synthetic assistant response {idx}: " + ("palabra " * 45) + "\n") * 3,
                    "created_at": 1700000000500 + idx * 1000,
                }))
            s_jsonl.write_text("\n".join(existing_lines + extra_rows) + "\n", encoding="utf-8")

        t_res0 = time.perf_counter()
        win = IsoWindow(bin_path, ["-project", str(proj), "-resume", "1"], home, rows=36, cols=150)
        resume_ms = win.until(lambda: win.shows("fake-model") and win.shows("Synthetic assistant response 79"), "80-turn resume first paint")
        rec.metric("s08_point5_resume_80turns_first_paint_ms", round(resume_ms, 2))

        # Measure 25-character typing echo latency in composer on large session (Point 6)
        char_latencies = []
        probe_str = "typinglatencyprobe12345"
        accum = ""
        for ch in probe_str:
            accum += ch
            tc0 = time.perf_counter()
            win.send(ch.encode("ascii"))
            win.until(lambda: win.shows(accum), f"echo {accum}", timeout=5.0, poll=0.001)
            char_latencies.append((time.perf_counter() - tc0) * 1000.0)
        type_p50 = statistics.median(char_latencies)
        type_p95 = sorted(char_latencies)[int(0.95 * (len(char_latencies) - 1))]
        type_max = max(char_latencies)
        rec.metric("s08_point6_typing_p50_ms", round(type_p50, 2))
        rec.metric("s08_point6_typing_p95_ms", round(type_p95, 2))
        rec.metric("s08_point6_typing_max_ms", round(type_max, 2))
        rec.check(
            "S08_usage_and_batch",
            "point5_and_6_large_session_resume_and_typing_fast",
            resume_ms < 5000.0 and type_p95 < 60.0,
            f"resume_ms={resume_ms:.1f}ms, typing p50={type_p50:.2f}ms p95={type_p95:.2f}ms max={type_max:.2f}ms",
        )

        # Keep `win` alive while launching `abyss -usage all` so `Active 1` tab is genuinely populated!
        u_models = run_cli(bin_path, ["-usage", "models"], home)
        u_projects = run_cli(bin_path, ["-usage", "projects"], home)
        u_plain = run_cli(bin_path, ["-usage", "all", "--plain"], home)
        rec.check(
            "S08_usage_and_batch",
            "usage_cli_subcommands_models_projects_plain",
            u_models.returncode == 0 and u_projects.returncode == 0 and u_plain.returncode == 0
            and "fake:fake-model" in u_models.stdout,
            f"models_rc={u_models.returncode}, projects_rc={u_projects.returncode}, plain_rc={u_plain.returncode}",
        )

        usage_win = IsoWindow(bin_path, ["-usage", "all"], home, rows=34, cols=150)
        usage_win.until(
            lambda: usage_win.shows("Sessions") and usage_win.shows("Projects") and usage_win.shows("Models") and usage_win.shows("Active"),
            "interactive `-usage all` live monitor",
            timeout=25.0,
        )
        save_screen_png(usage_win.screen, out_dir / f"s08_usage_sessions_{OS_TAG}.png")

        # Cycle tabs: Sessions -> Projects -> Models -> Active
        usage_win.send(b"\t")
        time.sleep(0.15)
        usage_win.drain()
        usage_win.send(b"\t")
        usage_win.until(lambda: usage_win.shows("fake:fake-model"), "Models tab shows provider:model")
        save_screen_png(usage_win.screen, out_dir / f"s08_usage_models_{OS_TAG}.png")

        usage_win.send(b"\t")
        time.sleep(0.2)
        usage_win.drain()
        save_screen_png(usage_win.screen, out_dir / f"s08_usage_active_{OS_TAG}.png")
        shows_active_one = "Active 1" in usage_win.screen.text()

        # Test `p` period switch responsiveness & `q` clean exit
        tp0 = time.perf_counter()
        before_p = usage_win.screen.text()
        usage_win.send(b"p")
        usage_win.until(lambda: usage_win.screen.text() != before_p, "period switch paint", timeout=5.0, poll=0.002)
        period_ms = (time.perf_counter() - tp0) * 1000.0
        rec.metric("s08_usage_period_switch_ms", round(period_ms, 2))

        tq0 = time.perf_counter()
        usage_win.send(b"q")
        q_ok = usage_win.term.wait(5.0)
        quit_ms = (time.perf_counter() - tq0) * 1000.0
        rec.metric("s08_usage_quit_ms", round(quit_ms, 2))
        rec.check(
            "S08_usage_and_batch",
            "usage_live_monitor_tabs_active_period_and_quit",
            shows_active_one and period_ms < 500.0 and q_ok,
            f"active_1={shows_active_one}, period_switch_ms={period_ms:.1f}ms, q_exited={q_ok} ({quit_ms:.1f}ms)",
        )
        usage_win = None
    finally:
        if usage_win is not None:
            usage_win.close()
        if win is not None:
            win.close()
        prov.close()


# ─── Main Entrypoint ─────────────────────────────────────────────────────────

def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", help="Path to compiled abyss / abyss.exe binary")
    parser.add_argument("--out", default="target/bugs15-e2e", help="Output artifact directory")
    parser.add_argument("--mode", choices=("baseline", "enforce"), default="baseline")
    args = parser.parse_args()

    default_bin = REPO_ROOT / "target" / "release" / ("abyss.exe" if WINDOWS else "abyss")
    bin_path = Path(args.binary).resolve() if args.binary else default_bin.resolve()
    if not bin_path.is_file():
        print(f"ERROR: binary not found at {bin_path}", file=sys.stderr)
        return 2

    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    test_tmp = REPO_ROOT / "target" / "test-tmp"
    test_tmp.mkdir(parents=True, exist_ok=True)
    suite_tmp = Path(tempfile.mkdtemp(prefix=f"Bugs15CrossOS_{OS_TAG}_", dir=test_tmp))

    ver = subprocess.run([str(bin_path), "--version"], capture_output=True, text=True, encoding="utf-8", errors="replace")
    version_line = (ver.stdout.strip().splitlines() or ["unknown"])[0]
    print(f"=== Bugs 15 Cross-OS E2E ({args.mode.upper()}) ===", flush=True)
    print(f"OS      : {OS_TAG} ({py_platform.platform()})", flush=True)
    print(f"Binary  : {bin_path} ({bin_path.stat().st_size} bytes)", flush=True)
    print(f"Version : {version_line}", flush=True)
    print(f"Out Dir : {out_dir}", flush=True)

    rec = Recorder(out_dir)
    rec.metric("os", OS_TAG)
    rec.metric("platform", py_platform.platform())
    rec.metric("binary_size_bytes", bin_path.stat().st_size)
    rec.metric("version_line", version_line)
    rec.metric("mode", args.mode)

    suites = [
        ("S01_S03_S04_Migration_Rebrand", lambda: run_migration_and_rebrand_suite(str(bin_path), suite_tmp, rec)),
        ("S02_Lock_Holders", lambda: run_lock_holder_suite(str(bin_path), suite_tmp, rec)),
        ("S05_S06_Terminal_And_Sandbox", lambda: run_terminal_and_sandbox_suite(str(bin_path), suite_tmp, rec)),
        ("S07_Frame_Pacing_And_PNG", lambda: run_frame_pacing_suite(str(bin_path), suite_tmp, rec, out_dir)),
        ("S08_Yesterday_Batch_And_Usage", lambda: run_yesterday_batch_and_usage_suite(str(bin_path), suite_tmp, rec, out_dir)),
    ]

    t_suite0 = time.perf_counter()
    for suite_name, fn in suites:
        print(f"\n--- Running {suite_name} ---", flush=True)
        try:
            fn()
        except Exception as exc:
            tb = traceback.format_exc()
            print(f"[SUITE_EXCEPTION] {suite_name}: {exc}\n{tb}", flush=True)
            rec.check(suite_name, "unhandled_suite_exception", False, f"{type(exc).__name__}: {exc}", traceback=tb[-2000:])

    total_sec = time.perf_counter() - t_suite0
    rec.metric("suite_elapsed_seconds", round(total_sec, 2))

    passed_count = sum(1 for c in rec.checks if c["passed"])
    failed_count = len(rec.checks) - passed_count

    report = {
        "os": OS_TAG,
        "mode": args.mode,
        "version": version_line,
        "passed": passed_count,
        "failed": failed_count,
        "total": len(rec.checks),
        "metrics": rec.metrics,
        "checks": rec.checks,
    }
    (out_dir / f"report-{OS_TAG}.json").write_text(json.dumps(report, indent=2), encoding="utf-8")

    md_lines = [
        f"# Bugs 15 Cross-OS E2E Report — `{OS_TAG}` (`{args.mode}`)",
        "",
        f"- **Binary:** `{version_line}` (`{bin_path.stat().st_size:,}` bytes)",
        f"- **Platform:** `{py_platform.platform()}`",
        f"- **Checks:** `{passed_count} PASS` / `{failed_count} FAIL` (`{len(rec.checks)}` total, `{total_sec:.1f}s`)",
        "",
        "## Key Metrics",
    ]
    for k, v in rec.metrics.items():
        md_lines.append(f"- `{k}`: `{json.dumps(v)}`")
    md_lines.extend(["", "## Check Results", "| Status | Scenario | Check | Detail |", "| --- | --- | --- | --- |"])
    for c in rec.checks:
        st = "PASS" if c["passed"] else "FAIL"
        det = str(c["detail"]).replace("|", "\\|").replace("\n", " ")
        md_lines.append(f"| {st} | `{c['scenario']}` | `{c['name']}` | {det} |")

    summary_md = "\n".join(md_lines) + "\n"
    (out_dir / f"summary-{OS_TAG}.md").write_text(summary_md, encoding="utf-8")

    shutil.rmtree(suite_tmp, ignore_errors=True)
    print(f"\n=== SUMMARY ({OS_TAG}, {args.mode}): {passed_count}/{len(rec.checks)} PASS, {failed_count} FAIL in {total_sec:.1f}s ===", flush=True)

    if args.mode == "enforce" and failed_count > 0:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
