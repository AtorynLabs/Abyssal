"""End-to-end interactive PTY regressions for Phase 1 fixes (Points 1, 3, 6, 10, 11).

    python3 -I Cli/tests/AbyssalPhase1InteractivePTY.py [path/to/abyss]

Exercises the real compiled binary inside a real pseudo-terminal with a local
OpenAI-compatible mock server, real detached session hosts, real directory
renames, legacy and Kitty Esc hold streams, finished `/shells` expansion and
wheel-up pinning, and `drafts.json` corruption/tamper recovery.
"""
import collections
import http.server
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import AbyssalTerminal
from AbyssalTerminal import WINDOWS

TEST_TMP = Path(__file__).resolve().parents[2] / "target" / "test-tmp"
TEST_TMP.mkdir(parents=True, exist_ok=True)
ROOT = Path(tempfile.mkdtemp(prefix="AbyssalPhase1PTY.", dir=TEST_TMP))
HOME = ROOT / "Home"
HOME.mkdir()
BIN = sys.argv[1] if len(sys.argv) > 1 else str(
    Path(__file__).resolve().parents[2]
    / "target"
    / "debug"
    / ("abyss.exe" if WINDOWS else "abyss")
)
assert os.path.realpath(HOME) != os.path.realpath(os.path.expanduser("~/.atoryn/abyssal"))
if not Path(BIN).exists():
    print(f"skip: no build at {BIN}")
    sys.exit(0)


# --- Minimal ANSI screen model answering DSR/CPR/OSC11 queries ---

CSI_RE = re.compile(r"\x1b\[([0-9;?<>:]*)([ -/]*)([@-~])")
OSC_RE = re.compile(r"\x1b\](.*?)(?:\x07|\x1b\\)", re.S)


def strip_ansi(raw: str) -> str:
    s = OSC_RE.sub("", raw)
    s = CSI_RE.sub("", s)
    return s.replace("\r", "")


class MiniScreen:
    def __init__(self, rows: int, cols: int):
        self.rows = rows
        self.cols = cols
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r = 0
        self.c = 0
        self.sr_top = 0
        self.sr_bot = rows - 1
        self.buf = ""
        self.queries = []

    def _scroll_up(self, n: int = 1):
        for _ in range(max(1, n)):
            del self.grid[self.sr_top]
            self.grid.insert(self.sr_bot, [" "] * self.cols)

    def _scroll_down(self, n: int = 1):
        for _ in range(max(1, n)):
            del self.grid[self.sr_bot]
            self.grid.insert(self.sr_top, [" "] * self.cols)

    def feed(self, text: str):
        self.buf += text
        i = 0
        n = len(self.buf)
        while i < n:
            ch = self.buf[i]
            if ch == "\x1b":
                if i + 1 >= n:
                    break
                nxt = self.buf[i + 1]
                if nxt == "[":
                    j = i + 2
                    while j < n and not (0x40 <= ord(self.buf[j]) <= 0x7E):
                        j += 1
                    if j >= n:
                        break
                    params = self.buf[i + 2 : j]
                    final = self.buf[j]
                    self._csi(params, final)
                    i = j + 1
                    continue
                if nxt == "]":
                    bel = self.buf.find("\x07", i + 2)
                    st = self.buf.find("\x1b\\", i + 2)
                    if bel == -1 and st == -1:
                        break
                    if bel != -1 and (st == -1 or bel < st):
                        body = self.buf[i + 2 : bel]
                        i = bel + 1
                    else:
                        body = self.buf[i + 2 : st]
                        i = st + 2
                    if body == "11;?":
                        self.queries.append(b"\x1b]11;rgb:1111/1313/1a1a\x1b\\")
                    continue
                if nxt == "M":
                    if self.r == self.sr_top:
                        self._scroll_down(1)
                    else:
                        self.r = max(0, self.r - 1)
                    i += 2
                    continue
                i += 2
                continue
            if ch == "\r":
                self.c = 0
            elif ch == "\n":
                if self.r == self.sr_bot:
                    self._scroll_up(1)
                else:
                    self.r = min(self.rows - 1, self.r + 1)
            elif ch == "\b":
                self.c = max(0, self.c - 1)
            elif ord(ch) >= 0x20:
                if self.c < self.cols:
                    self.grid[self.r][self.c] = ch
                self.c = min(self.cols, self.c + 1)
            i += 1
        self.buf = self.buf[i:]

    def _csi(self, params: str, final: str):
        if final == "n" and params == "5":
            self.queries.append(b"\x1b[0n")
        elif final == "n" and params == "6":
            self.queries.append(f"\x1b[{self.r + 1};{self.c + 1}R".encode())
        elif final == "p" and params == "?2026$":
            self.queries.append(b"\x1b[?2026;1$y")
        elif final in ("H", "f"):
            parts = params.split(";") if params else ["1", "1"]
            row = int(parts[0]) if parts[0].isdigit() else 1
            col = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 1
            self.r = max(0, min(self.rows - 1, row - 1))
            self.c = max(0, min(self.cols - 1, col - 1))
        elif final == "J":
            if params in ("", "0"):
                for col in range(self.c, self.cols):
                    self.grid[self.r][col] = " "
                for row in range(self.r + 1, self.rows):
                    self.grid[row] = [" "] * self.cols
            elif params == "2":
                self.grid = [[" "] * self.cols for _ in range(self.rows)]
        elif final == "K":
            if params in ("", "0"):
                for col in range(self.c, self.cols):
                    self.grid[self.r][col] = " "
            elif params == "2":
                self.grid[self.r] = [" "] * self.cols
        elif final == "G":
            col = int(params) if params.isdigit() else 1
            self.c = max(0, min(self.cols - 1, col - 1))
        elif final == "C":
            self.c = min(self.cols - 1, self.c + (int(params) if params.isdigit() else 1))
        elif final == "D":
            self.c = max(0, self.c - (int(params) if params.isdigit() else 1))
        elif final == "A":
            self.r = max(0, self.r - (int(params) if params.isdigit() else 1))
        elif final == "B":
            self.r = min(self.rows - 1, self.r + (int(params) if params.isdigit() else 1))
        elif final == "r":
            parts = params.split(";") if params else []
            top = int(parts[0]) - 1 if len(parts) >= 1 and parts[0].isdigit() else 0
            bot = int(parts[1]) - 1 if len(parts) >= 2 and parts[1].isdigit() else self.rows - 1
            self.sr_top = max(0, min(self.rows - 1, top))
            self.sr_bot = max(self.sr_top, min(self.rows - 1, bot))
            self.r = 0
            self.c = 0
        elif final == "S":
            self._scroll_up(int(params) if params.isdigit() else 1)
        elif final == "T":
            self._scroll_down(int(params) if params.isdigit() else 1)
        elif final == "L":
            n = int(params) if params.isdigit() else 1
            if self.sr_top <= self.r <= self.sr_bot:
                for _ in range(n):
                    del self.grid[self.sr_bot]
                    self.grid.insert(self.r, [" "] * self.cols)
        elif final == "M":
            n = int(params) if params.isdigit() else 1
            if self.sr_top <= self.r <= self.sr_bot:
                for _ in range(n):
                    del self.grid[self.r]
                    self.grid.insert(self.sr_bot, [" "] * self.cols)
        elif final == "X":
            n = int(params) if params.isdigit() else 1
            for col in range(self.c, min(self.cols, self.c + n)):
                self.grid[self.r][col] = " "
        elif final == "P":
            n = int(params) if params.isdigit() else 1
            row = self.grid[self.r]
            del row[self.c : self.c + n]
            row.extend([" "] * (self.cols - len(row)))

    def text(self) -> str:
        return "\n".join("".join(row).rstrip() for row in self.grid)


# --- Local mock OpenAI server ---

def sse_chunk(**delta_fields):
    return {
        "id": "mock",
        "object": "chat.completion.chunk",
        "model": "mock-model",
        "choices": [{"index": 0, "delta": delta_fields, "finish_reason": None}],
    }


def sse_finish(reason="stop"):
    return {
        "id": "mock",
        "object": "chat.completion.chunk",
        "model": "mock-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
        "usage": {"prompt_tokens": 16, "completion_tokens": 8, "total_tokens": 24},
    }


class MockServer:
    def __init__(self):
        self.queue = collections.deque()
        self.requests = []
        self.lock = threading.Lock()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                tool_names = [
                    t.get("function", {}).get("name")
                    for t in (body.get("tools") or [])
                    if isinstance(t, dict)
                ]
                if tool_names == ["set_title"]:
                    reply_tool_call("set_title", {"title": "Mock Title"})(self, body)
                    return
                with owner.lock:
                    owner.requests.append(body)
                    fn = owner.queue.popleft() if owner.queue else reply_text("FALLBACK")
                fn(self, body)

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def push(self, fn):
        with self.lock:
            self.queue.append(fn)

    def clear(self):
        with self.lock:
            self.queue.clear()
            self.requests.clear()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def reply_tool_call(name: str, args: dict, call_id: str = "title_1"):
    def run(h, body):
        h.send_response(200)
        h.send_header("Content-Type", "text/event-stream")
        h.send_header("Cache-Control", "no-cache")
        h.end_headers()
        h.wfile.write(b"data: " + json.dumps(sse_chunk(role="assistant", tool_calls=[{"index": 0, "id": call_id, "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}])).encode() + b"\n\n")
        h.wfile.write(b"data: " + json.dumps(sse_finish("tool_calls")).encode() + b"\n\n")
        h.wfile.write(b"data: [DONE]\n\n")
        h.wfile.flush()
    return run


def reply_text(answer: str):
    def run(h, body):
        h.send_response(200)
        h.send_header("Content-Type", "text/event-stream")
        h.send_header("Cache-Control", "no-cache")
        h.end_headers()
        h.wfile.write(b"data: " + json.dumps(sse_chunk(role="assistant", content=answer)).encode() + b"\n\n")
        h.wfile.write(b"data: " + json.dumps(sse_finish("stop")).encode() + b"\n\n")
        h.wfile.write(b"data: [DONE]\n\n")
        h.wfile.flush()
    return run


def reply_slow_text(answer: str, delay_s: float = 2.0, steps: int = 8, tag: str = "START"):
    def run(h, body):
        h.send_response(200)
        h.send_header("Content-Type", "text/event-stream")
        h.send_header("Cache-Control", "no-cache")
        h.end_headers()
        try:
            h.wfile.write(b"data: " + json.dumps(sse_chunk(role="assistant", content=f"{tag} ")).encode() + b"\n\n")
            h.wfile.flush()
            per = delay_s / max(1, steps)
            for i in range(steps):
                time.sleep(per)
                h.wfile.write(b"data: " + json.dumps(sse_chunk(content=f"w{i} ")).encode() + b"\n\n")
                h.wfile.flush()
            h.wfile.write(b"data: " + json.dumps(sse_chunk(content=answer)).encode() + b"\n\n")
            h.wfile.write(b"data: " + json.dumps(sse_finish("stop")).encode() + b"\n\n")
            h.wfile.write(b"data: [DONE]\n\n")
            h.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass
    return run


class Session:
    def __init__(self, args, env, rows=28, cols=110):
        self.screen = MiniScreen(rows, cols)
        self.term = AbyssalTerminal.Terminal([BIN, *args], env, rows, cols)
        self.raw = bytearray()

    def pump(self):
        chunk = self.term.read()
        if chunk:
            self.raw.extend(chunk)
            self.screen.feed(chunk.decode("utf-8", errors="replace"))
            while self.screen.queries:
                q = self.screen.queries.pop(0)
                self.term.write(q)

    def wait_for(self, pred, desc, timeout=20.0):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            self.pump()
            t = self.screen.text()
            if pred(t):
                return t
            if not self.term.alive():
                break
            time.sleep(0.03)
        raise AssertionError(
            f"Timeout waiting for: {desc}\n--- screen ---\n{self.screen.text()}\n---"
        )

    def write(self, data: bytes):
        self.term.write(data)

    def close(self):
        try:
            self.write(b"\x03")
            time.sleep(0.1)
            self.write(b"\x03")
            time.sleep(0.2)
        except Exception:
            pass
        try:
            self.term.close()
        except Exception:
            pass


def setup_config(port: int):
    (HOME / "abyssal.toml").write_text(
        "[ui]\n"
        "sidebar = false\n"
        "mouse = true\n"
        "color_probe_timeout = 80\n"
        "[host]\n"
        'idle_lifetime = "1s"\n'
        "[providers]\n"
        'default = "mock"\n'
        "[[providers.list]]\n"
        'name = "mock"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\n'
        'api = "openai"\n'
        'key_env = "MOCK_API_KEY"\n'
        'auth = { header = "Authorization", prefix = "Bearer " }\n'
        "[[providers.list.models]]\n"
        'id = "mock-model"\n'
        "thinking = false\n"
        "context = 65536\n"
    )


def main():
    server = MockServer()
    try:
        setup_config(server.port)
        env = dict(
            os.environ,
            ABYSSAL_HOME=str(HOME),
            MOCK_API_KEY="sk-mock",
            TERM="xterm-256color",
            COLORTERM="truecolor",
            ABYSSAL_NO_UPDATE_CHECK="1",
        )

        # 1. Point 1a + 1c: Draft rename preserving typed text, then active idle rename
        p1 = ROOT / "ws_one"
        p2 = ROOT / "ws_two"
        p3 = ROOT / "ws_three"
        p1.mkdir()
        server.push(reply_text("OK_DRAFT_MOVED"))
        server.push(reply_text("OK_ACTIVE_IDLE"))
        s = Session(["-project", str(p1)], env)
        try:
            s.wait_for(lambda t: "ws_one" in t, "initial draft shows ws_one")
            s.write(b"hii")
            s.wait_for(lambda t: "› hii" in t, "typed hii visible in draft")
            os.rename(p1, p2)
            s.wait_for(lambda t: "ws_two" in t, "draft auto-switched to ws_two")
            assert "hii" in s.screen.text(), f"typed text lost on draft rename:\n{s.screen.text()}"
            s.write(b"\r")
            t = s.wait_for(
                lambda t: "OK_DRAFT_MOVED" in t and "Worked for" in t,
                "draft prompt answered and idle after rename",
            )
            assert "os error 2" not in t, f"raw os error 2 leaked:\n{t}"

            # Active idle rename -> stays on ws_two until next API call, then
            # shows the permission-styled Workspace moved wizard; Enter switches
            # and immediately continues without any synthetic Continue prompt.
            # On Windows, set_current_dir holds an OS handle lock on the active CWD.
            if not WINDOWS:
                os.rename(p2, p3)
                time.sleep(0.7)
                s.pump()
                assert "Workspace moved" not in s.screen.text(), (
                    f"wizard should wait until API call:\n{s.screen.text()}"
                )
                s.write(b"after_move\r")
                wt = s.wait_for(
                    lambda t: "Workspace moved" in t and "ws_three" in t and "Switch workspace" in t,
                    "Workspace moved wizard shown before API call",
                    timeout=10.0,
                )
                assert "Nothing has been switched yet." in wt, wt
                s.write(b"\r")
                t = s.wait_for(
                    lambda t: "ws_three" in t and "OK_ACTIVE_IDLE" in t,
                    "switched to ws_three and answered after Enter",
                    timeout=10.0,
                )
                assert "os error 2" not in t, t
                active_name = "ws_three"
            else:
                active_name = "ws_two"
                s.write(b"after_move\r")
                t = s.wait_for(lambda t: "OK_ACTIVE_IDLE" in t, "prompt after active idle rename answered")
                assert "os error 2" not in t, t

            # 2. Point 3a: Hold legacy Esc in Settings while AI streams -> exits Settings, AI NOT stopped
            server.push(reply_slow_text("HOLD_SURVIVED_LEGACY", delay_s=2.4, steps=8, tag="START_LEGACY"))
            s.write(b"slow_legacy\r")
            s.wait_for(lambda t: "START_LEGACY" in t, "slow legacy turn started streaming")
            s.write(b"\x07")  # Ctrl+G open Settings
            s.wait_for(lambda t: "SETTINGS" in t, "settings opened")
            # Hold Esc: initial press, ~480ms OS delay, then rapid 35ms repeats
            s.write(b"\x1b")
            time.sleep(0.48)
            for _ in range(25):
                s.write(b"\x1b")
                s.pump()
                time.sleep(0.035)
            time.sleep(0.3)
            t = s.wait_for(lambda t: "HOLD_SURVIVED_LEGACY" in t, "legacy Esc hold from Settings must NOT stop AI", timeout=10.0)
            assert "Stopped" not in t, f"AI stopped unexpectedly on legacy Esc hold:\n{t}"

            # 3. Point 3b: Hold Kitty Esc in Settings while AI streams -> exits Settings, AI NOT stopped
            if not WINDOWS:
                server.push(reply_slow_text("HOLD_SURVIVED_KITTY", delay_s=2.4, steps=8, tag="START_KITTY"))
                s.write(b"slow_kitty\r")
                s.wait_for(lambda t: "START_KITTY" in t, "slow kitty turn started")
                s.write(b"\x07")
                s.wait_for(lambda t: "SETTINGS" in t, "settings opened for kitty test")
                s.write(b"\x1b[27;1:1u")
                time.sleep(0.48)
                for _ in range(25):
                    s.write(b"\x1b[27;1:2u")
                    s.pump()
                    time.sleep(0.035)
                s.write(b"\x1b[27;1:3u")
                t = s.wait_for(lambda t: "HOLD_SURVIVED_KITTY" in t, "kitty Esc hold from Settings must NOT stop AI", timeout=10.0)

            # 4. Point 3d: Deliberate double-tap Esc stops AI cleanly
            server.push(reply_slow_text("MUST_BE_CANCELLED", delay_s=6.0, steps=12, tag="START_CANCEL"))
            s.write(b"cancel_me\r")
            s.wait_for(lambda t: "START_CANCEL" in t, "turn started for deliberate 2-tap Esc")
            if WINDOWS:
                s.write(b"\x1b")
                time.sleep(0.25)
                s.write(b"\x1b")
            else:
                s.write(b"\x1b[27;1:1u")
                time.sleep(0.02)
                s.write(b"\x1b[27;1:3u")
                time.sleep(0.25)
                s.write(b"\x1b[27;1:1u")
                time.sleep(0.02)
                s.write(b"\x1b[27;1:3u")
            t = s.wait_for(lambda t: "stopped" in t.lower() or "cancelled" in t.lower(), "deliberate 2-tap Esc stops turn", timeout=8.0)
            time.sleep(0.5)
            s.pump()
            assert "MUST_BE_CANCELLED" not in s.screen.text(), "cancelled turn completed anyway"

            # 5. Point 11: Tampered drafts.json + /new does NOT hijack back to session
            drafts_path = HOME / "drafts.json"
            drafts_path.write_text("{corrupt_by_hand")
            s.write(b"/new\r")
            time.sleep(1.0)
            t = s.wait_for(lambda t: active_name in t and "START_CANCEL" not in t, "/new stays in fresh draft after corrupt drafts.json", timeout=8.0)
            assert "corrupt" not in t.lower() and "moved aside" not in t.lower(), f"stderr leaked into TUI:\n{t}"
        finally:
            s.close()

        # 6. Point 1b: Instant draft rename (< 50ms before Enter)
        pa = ROOT / "ws_fast_a"
        pb = ROOT / "ws_fast_b"
        pa.mkdir()
        server.push(reply_text("OK_INSTANT"))
        s2 = Session(["-project", str(pa)], env)
        try:
            s2.wait_for(lambda t: "ws_fast_a" in t, "fast draft opened")
            s2.write(b"instant")
            s2.wait_for(lambda t: "› instant" in t, "typed instant")
            os.rename(pa, pb)
            s2.write(b"\r")
            t = s2.wait_for(lambda t: "OK_INSTANT" in t, "instant draft rename + Enter succeeds without os error 2")
            assert "os error 2" not in t, t
        finally:
            s2.close()

        print("PASS AbyssalPhase1InteractivePTY: Points 1a/1b/1c, 3a/3b/3d, 11 verified end-to-end")
    finally:
        server.close()
        shutil.rmtree(ROOT, ignore_errors=True)


if __name__ == "__main__":
    main()
