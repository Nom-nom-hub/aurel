#!/usr/bin/env python3
"""Drive the real AUREL binary in a PTY with the scripted mock provider.

The harness sets the terminal size, runs a scripted session against
AUREL_TEST_MOCK_SCRIPT, emulates just enough ANSI to capture the visible
screen as text, and writes snapshots under docs/tui-snapshots/.

Usage:
    cargo build -p aurel-cli
    python3 scripts/tui_pty_snapshots.py --binary target/debug/aurel
"""

import argparse
import codecs
import fcntl
import json
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata

SIZES = [(80, 24), (120, 40), (190, 50)]

ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
OSC_RE = re.compile(r"\x1b\].*?(\x07|\x1b\\)")


def char_width(ch):
    if unicodedata.combining(ch):
        return 0
    if unicodedata.east_asian_width(ch) in ("W", "F"):
        return 2
    return 1


class Screen:
    """Small ANSI terminal emulator: cursor moves, clears, SGR ignored."""

    def __init__(self, width, height):
        self.width = width
        self.height = height
        self.grid = [[" "] * width for _ in range(height)]
        self.row = 0
        self.col = 0
        self.state = "normal"
        self.csi = ""
        self.saw_alt_enter = False
        self.saw_alt_leave = False

    def blank_row(self):
        return [" "] * self.width

    def clear_all(self):
        self.grid = [self.blank_row() for _ in range(self.height)]

    def scroll_up(self):
        self.grid.pop(0)
        self.grid.append(self.blank_row())

    def linefeed(self):
        if self.row + 1 >= self.height:
            self.scroll_up()
            self.row = self.height - 1
        else:
            self.row += 1

    def put(self, ch):
        w = char_width(ch)
        if w == 0:
            return
        if self.col + w > self.width:
            self.col = 0
            self.linefeed()
        if 0 <= self.row < self.height:
            self.grid[self.row][self.col] = ch
            if w == 2 and self.col + 1 < self.width:
                self.grid[self.row][self.col + 1] = ""
            self.col += w

    def feed(self, text):
        for ch in text:
            if self.state == "normal":
                if ch == "\x1b":
                    self.state = "esc"
                elif ch == "\r":
                    self.col = 0
                elif ch == "\n":
                    self.linefeed()
                elif ch == "\b":
                    self.col = max(0, self.col - 1)
                elif ch == "\t":
                    self.col = min(self.width - 1, (self.col // 8 + 1) * 8)
                elif ch >= " " and ch != "\x7f":
                    self.put(ch)
            elif self.state == "esc":
                if ch == "[":
                    self.state = "csi"
                    self.csi = ""
                elif ch == "]":
                    self.state = "osc"
                elif ch in "()*+-./":
                    self.state = "charset"
                else:
                    self.state = "normal"
            elif self.state == "charset":
                self.state = "normal"
            elif self.state == "osc":
                if ch == "\x07":
                    self.state = "normal"
                elif ch == "\x1b":
                    self.state = "osc_esc"
            elif self.state == "osc_esc":
                self.state = "normal" if ch == "\\" else "osc"
            elif self.state == "csi":
                if "@" <= ch <= "~":
                    self.handle_csi(self.csi, ch)
                    self.state = "normal"
                else:
                    self.csi += ch

    def handle_csi(self, params, final):
        private = params.startswith("?")
        clean = params.lstrip("?")
        if clean.startswith(">"):
            return
        parts = [p for p in clean.split(";") if p != ""]
        nums = []
        for part in parts:
            try:
                nums.append(int(part))
            except ValueError:
                nums.append(0)

        def arg(index, default=1):
            return nums[index] if index < len(nums) and nums[index] != 0 else default

        if final in ("H", "f"):
            self.row = max(0, min(self.height - 1, arg(0) - 1))
            self.col = max(0, min(self.width - 1, arg(1) - 1))
        elif final == "A":
            self.row = max(0, self.row - arg(0))
        elif final == "B":
            self.row = min(self.height - 1, self.row + arg(0))
        elif final == "C":
            self.col = min(self.width - 1, self.col + arg(0))
        elif final == "D":
            self.col = max(0, self.col - arg(0))
        elif final == "G":
            self.col = max(0, min(self.width - 1, arg(0) - 1))
        elif final == "d":
            self.row = max(0, min(self.height - 1, arg(0) - 1))
        elif final == "J":
            mode = nums[0] if nums else 0
            if mode in (2, 3):
                self.clear_all()
            elif mode == 0:
                for x in range(self.col, self.width):
                    self.grid[self.row][x] = " "
                for y in range(self.row + 1, self.height):
                    self.grid[y] = self.blank_row()
            elif mode == 1:
                for y in range(0, self.row):
                    self.grid[y] = self.blank_row()
                for x in range(0, self.col + 1):
                    self.grid[self.row][x] = " "
        elif final == "K":
            mode = nums[0] if nums else 0
            if mode == 0:
                for x in range(self.col, self.width):
                    self.grid[self.row][x] = " "
            elif mode == 1:
                for x in range(0, self.col + 1):
                    self.grid[self.row][x] = " "
            elif mode == 2:
                self.grid[self.row] = self.blank_row()
        elif final == "h" and private:
            if "1049" in parts:
                self.saw_alt_enter = True
                self.clear_all()
        elif final == "l" and private:
            if "1049" in parts:
                self.saw_alt_leave = True

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.grid)

    def compact(self):
        return " ".join(self.text().split())


class PtySession:
    def __init__(self, binary, width, height, project, env, args=None):
        self.binary = binary
        self.width = width
        self.height = height
        if args is None:
            args = ["--provider", "mock", "--model", "mock-model"]
        self.master, slave = pty.openpty()
        fcntl.ioctl(
            self.master,
            termios.TIOCSWINSZ,
            struct.pack("HHHH", height, width, 0, 0),
        )
        self.proc = subprocess.Popen(
            [binary, *args],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=project,
            env=env,
            close_fds=True,
            start_new_session=True,
        )
        os.close(slave)
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        self.screen = Screen(width, height)
        self.raw = b""

    def drain(self, timeout=0.05):
        ready, _, _ = select.select([self.master], [], [], timeout)
        if not ready:
            return False
        try:
            data = os.read(self.master, 65536)
        except OSError:
            return False
        if not data:
            return False
        self.raw += data
        self.screen.feed(self.decoder.decode(data))
        return True

    def wait_for(self, token, timeout=12.0, description=None):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            if token in self.screen.text():
                return
            if self.proc.poll() is not None:
                self.drain(0.05)
                if token in self.screen.text():
                    return
                break
        raise TimeoutError(
            f"timed out waiting for {description or token!r} at {self.width}x{self.height}\n"
            + self.screen.text()
        )

    def wait_absent(self, token, timeout=6.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            if token not in self.screen.text():
                return
        raise TimeoutError(f"timed out waiting for {token!r} to disappear")

    def wait_idle(self, timeout=12.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            lines = self.screen.text().strip().splitlines()
            if lines and "● idle" in lines[-1]:
                return
            if lines and ("● error" in lines[-1] or "● cancelled" in lines[-1]):
                return
        raise TimeoutError(
            "timed out waiting for idle status\n" + self.screen.text()
        )

    def send(self, data, pause=0.12):
        if isinstance(data, str):
            data = data.encode("utf-8")
        os.write(self.master, data)
        self.drain(pause)

    def type_text(self, text, per_char=0.015):
        for ch in text:
            os.write(self.master, ch.encode("utf-8"))
            time.sleep(per_char)
        self.drain(0.1)

    def send_line(self, text):
        self.type_text(text)
        self.send("\r", 0.15)

    def close(self):
        try:
            if self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
        finally:
            try:
                os.close(self.master)
            except OSError:
                pass


def strip_ansi(text):
    text = ANSI_RE.sub("", text)
    text = OSC_RE.sub("", text)
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    return "".join(ch for ch in text if ch == "\n" or ch >= " ")


def make_project():
    root = tempfile.mkdtemp(prefix="aurel-pty-")
    project = os.path.join(root, "acme")
    cfg = os.path.join(root, "config")
    data = os.path.join(root, "data")
    os.makedirs(project, exist_ok=True)
    os.makedirs(cfg, exist_ok=True)
    os.makedirs(data, exist_ok=True)
    try:
        subprocess.run(
            ["git", "init", "-q", "-b", "main"],
            cwd=project,
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        pass
    with open(os.path.join(project, "README.md"), "w", encoding="utf-8") as handle:
        handle.write("# Acme\n\nA demo project for the AUREL TUI snapshot run.\n")
    with open(os.path.join(project, "LICENSE"), "w", encoding="utf-8") as handle:
        handle.write(
            "MIT License\n\n"
            + "\n".join(
                f"License line {index}: permission is hereby granted to use this software."
                for index in range(1, 41)
            )
            + "\n"
        )
    return root, project, cfg, data


def make_script():
    plan = {
        "title": "Add verification step",
        "summary": "Update NOTES.md and verify the checklist.",
        "steps": [
            {
                "title": "Read NOTES.md",
                "description": "",
                "target_files": ["NOTES.md"],
                "rationale": "Confirm the current checklist.",
                "done_check": "Checklist content is known.",
            },
            {
                "title": "Verify the checklist",
                "description": "",
                "target_files": ["NOTES.md"],
                "rationale": "Keep the release notes accurate.",
                "done_check": "The checklist is complete.",
            },
        ],
    }
    long_text = "Detailed summary:\n" + "\n".join(
        f"Detail line {index:02d}: the runtime keeps events and storage keeps messages."
        for index in range(1, 61)
    )
    turns = [
        {
            "tool_calls": [
                {
                    "id": "call-write",
                    "name": "write_file",
                    "arguments": json.dumps(
                        {
                            "path": "NOTES.md",
                            "content": "# Release checklist\n- Run cargo test\n- Check snapshots\n- Tag release\n",
                        }
                    ),
                }
            ]
        },
        {
            "chunks": [
                "Created ",
                "NOTES.md ",
                "with ",
                "four ",
                "checklist ",
                "items.",
            ],
            "delay_ms": 220,
            "usage": {"input": 120, "output": 18},
        },
        {
            "tool_calls": [
                {
                    "id": "call-read",
                    "name": "read_file",
                    "arguments": json.dumps({"path": "LICENSE"}),
                }
            ]
        },
        {
            "chunks": ["LICENSE ", "has ", "forty ", "lines ", "of ", "permission text."],
            "delay_ms": 25,
            "usage": {"input": 180, "output": 14},
        },
        {
            "tool_calls": [
                {
                    "id": "call-plan",
                    "name": "submit_plan",
                    "arguments": json.dumps(plan),
                }
            ]
        },
        {
            "tool_calls": [
                {
                    "id": "call-step",
                    "name": "update_plan_step",
                    "arguments": json.dumps(
                        {"step": 1, "status": "done", "note": "Read the checklist"}
                    ),
                }
            ]
        },
        {
            "chunks": ["Plan ", "completed ", "and ", "checklist ", "verified."],
            "delay_ms": 30,
            "usage": {"input": 260, "output": 20},
        },
        {
            "error": "provider configuration is invalid: missing API key",
            "error_kind": "configuration",
        },
        {
            "chunks": ["Partial ", "migration ", "guide..."],
            "delay_ms": 80,
            "hang_after_chunks": 1,
        },
        {
            "chunks": [long_text],
            "usage": {"input": 420, "output": 320},
        },
    ]
    return {"turns": turns}


def check_screen(session, name):
    text = session.screen.text()
    lines = text.splitlines()
    assert len(lines) == session.height, f"{name}: expected {session.height} lines, got {len(lines)}"
    assert "AUREL" in lines[0], f"{name}: header missing AUREL\n{text}"
    assert "session" in lines[-1], f"{name}: status bar missing session\n{text}"
    for line in lines:
        if len(line) > session.width:
            raise AssertionError(f"{name}: line wider than {session.width}: {line!r}")
    return text


def capture(session, out_dir, name):
    # Drain anything already in flight so raw bytes and the text screen match.
    for _ in range(3):
        session.drain(0.02)
    text = check_screen(session, name)
    path = os.path.join(out_dir, f"{session.width}x{session.height}-{name}.txt")
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(text + "\n")
    raw_dir = os.path.join(out_dir, "raw")
    os.makedirs(raw_dir, exist_ok=True)
    raw_path = os.path.join(raw_dir, f"{session.width}x{session.height}-{name}.ansi")
    with open(raw_path, "wb") as handle:
        handle.write(session.raw)
    print(f"  saved {os.path.basename(path)} and raw/{os.path.basename(raw_path)}")
    return text


def run_size(binary, width, height, out_dir, script_path):
    size = f"{width}x{height}"
    print(f"Running {size} ...")
    root, project, cfg, data = make_project()
    env = os.environ.copy()
    env.update(
        {
            "AUREL_CONFIG_DIR": cfg,
            "AUREL_DATA_DIR": data,
            "AUREL_TEST_MOCK_SCRIPT": script_path,
            "AUREL_THEME": "obsidian",
            "TERM": "xterm-256color",
            "COLUMNS": str(width),
            "LINES": str(height),
        }
    )
    env.pop("COLORFGBG", None)
    session = None
    try:
        session = PtySession(binary, width, height, project, env)
        session.wait_for("What are we building today?")
        session.wait_idle()
        capture(session, out_dir, "welcome")

        # Turn 1: write_file asks for permission, then streams a reply.
        session.send_line("Create NOTES.md with the release checklist.")
        session.wait_for("Permission required")
        session.wait_for("write_file")
        capture(session, out_dir, "permission-prompt")
        session.send("1", 0.15)
        session.wait_for("Created NOTES.md")
        session.wait_for("thinking")
        capture(session, out_dir, "running")
        session.wait_for("checklist items.", timeout=12)
        session.wait_idle()

        # Turn 2: read LICENSE, approve, and show the bounded result.
        session.send_line("Read LICENSE and summarize it.")
        session.wait_for("Permission required")
        session.wait_for("Read LICENSE")
        session.send("1", 0.15)
        session.wait_for("more lines, press Ctrl+O")
        session.wait_idle()
        capture(session, out_dir, "bounded-result")

        # Slash command menu.
        session.type_text("/d")
        session.wait_for("Commands")
        session.wait_for("/diff")
        capture(session, out_dir, "slash-menu")
        session.send("\x1b", 0.3)
        session.wait_absent("Commands")

        # Diff panel for the journaled NOTES.md write.
        session.send_line("/diff")
        session.wait_for("Esc close")
        session.wait_for("Diff")
        capture(session, out_dir, "diff-panel")
        session.send("\x1b", 0.3)
        session.wait_absent("Esc close")

        # Plan mode: approval prompt, then the persisted Plan panel.
        session.send_line("/plan")
        session.wait_for("PLAN")
        session.wait_idle()
        session.send_line("Plan the verification step.")
        session.wait_for("Plan approval required")
        session.wait_for("Add verification step")
        capture(session, out_dir, "plan-prompt")
        session.send("1", 0.2)
        session.wait_for("verified.")
        session.wait_idle()
        session.send("\x10", 0.3)  # Ctrl+P
        session.wait_for("Panels")
        session.send("\r", 0.3)
        session.wait_for("Plan · Add verification step")
        session.wait_for("Esc close")
        capture(session, out_dir, "plan-panel")
        session.send("\x1b", 0.3)
        session.wait_absent("Esc close")

        # Error state.
        session.send_line("Trigger demo failure.")
        session.wait_for("missing API key")
        session.wait_idle()
        capture(session, out_dir, "error")

        # Cancelled state.
        session.send_line("Start a long migration guide.")
        session.wait_for("Partial")
        time.sleep(0.1)
        session.send("\x03", 0.2)
        session.wait_for("Turn cancelled")
        session.wait_idle()
        capture(session, out_dir, "cancelled")

        # Long reply, then scroll up and check the new-lines hint + End key.
        session.send_line("Give me a detailed summary.")
        session.wait_for("Detail line 60")
        session.wait_idle()
        session.send("\x1b[5~", 0.3)  # PageUp
        session.wait_for("new lines below")
        capture(session, out_dir, "scrolled-up")
        session.send("\x1b[F", 0.3)  # End jumps to the tail
        session.wait_absent("new lines below")
        session.wait_for("Detail line 60")

        # Quit cleanly with empty input; plain-text log must print on exit.
        session.send("\x03", 0.3)
        deadline = time.monotonic() + 8
        while session.proc.poll() is None and time.monotonic() < deadline:
            session.drain(0.05)
        if session.proc.poll() is None:
            raise TimeoutError("process did not exit after Ctrl+C")
        while session.drain(0.05):
            pass
        raw_text = session.raw.decode("utf-8", errors="replace")
        marker = raw_text.rfind("\x1b[?1049l")
        tail = raw_text[marker + len("\x1b[?1049l") :] if marker >= 0 else ""
        log_text = strip_ansi(tail)
        for expected in [
            "You: Create NOTES.md",
            "Tool read_file",
            "Result read_file:",
            "License line 40",
        ]:
            if expected not in log_text:
                raise AssertionError(
                    f"{size}: exit plain-text log missing {expected!r}\n{log_text[-2000:]}"
                )
        log_path = os.path.join(out_dir, f"{size}-plain-log.txt")
        with open(log_path, "w", encoding="utf-8") as handle:
            handle.write(log_text.strip() + "\n")
        print(f"  saved {os.path.basename(log_path)}")
        session.close()
        session = None

        # Resume: the stored transcript is printed before the alternate screen.
        session = PtySession(binary, width, height, project, env, args=["--resume"])
        deadline = time.monotonic() + 10
        pre_alt = b""
        while time.monotonic() < deadline:
            session.drain(0.05)
            idx = session.raw.find(b"\x1b[?1049h")
            if idx >= 0:
                pre_alt = session.raw[:idx]
                break
        if not pre_alt:
            raise TimeoutError(f"{size}: --resume did not print a pre-alternate-screen log")
        # Wait for the alternate screen to settle before quitting.
        session.wait_for("AUREL")
        resume_log = strip_ansi(pre_alt.decode("utf-8", errors="replace"))
        for expected in [
            "You: Create NOTES.md",
            "Tool read_file",
            "Result read_file:",
            "License line 40",
        ]:
            if expected not in resume_log:
                raise AssertionError(
                    f"{size}: resume pre-screen log missing {expected!r}\n{resume_log[-2000:]}"
                )
        resume_path = os.path.join(out_dir, f"{size}-resume-log.txt")
        with open(resume_path, "w", encoding="utf-8") as handle:
            handle.write(resume_log.strip() + "\n")
        print(f"  saved {os.path.basename(resume_path)}")
        session.send("\x03", 0.3)
        deadline = time.monotonic() + 5
        while session.proc.poll() is None and time.monotonic() < deadline:
            session.drain(0.05)
        if session.proc.poll() is None:
            session.close()
    finally:
        if session is not None:
            session.close()
        shutil.rmtree(root, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/debug/aurel")
    parser.add_argument("--out", default="docs/tui-snapshots")
    parser.add_argument("--only", help="e.g. 80x24")
    args = parser.parse_args()

    binary = os.path.abspath(args.binary)
    if not os.path.exists(binary):
        raise SystemExit(f"binary not found: {binary}; run cargo build -p aurel-cli")
    out_dir = os.path.abspath(args.out)
    os.makedirs(out_dir, exist_ok=True)

    script_root = tempfile.mkdtemp(prefix="aurel-pty-script-")
    script_path = os.path.join(script_root, "script.json")
    with open(script_path, "w", encoding="utf-8") as handle:
        json.dump(make_script(), handle)
    try:
        for width, height in SIZES:
            if args.only and args.only != f"{width}x{height}":
                continue
            run_size(binary, width, height, out_dir, script_path)
    finally:
        shutil.rmtree(script_root, ignore_errors=True)
    print("PTY snapshots complete.")


if __name__ == "__main__":
    main()
