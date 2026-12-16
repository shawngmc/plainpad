#!/usr/bin/env python3
"""Long-session soak test: drives the release build with random (seeded) user
actions for a long time and checks that memory returns to its starting level.

Every few minutes the app is brought back to the same state (checkpoint):
extra windows are emptied back into the main one, untitled tabs are discarded,
file tabs are saved and their files rewritten with the original text (so the
tabs reload, which also clears their undo history), zoom, word wrap and window
size are reset, and the clipboard is handed to another program. Then these are
recorded: memory still allocated (from glibc's malloc_stats, through gdb), the
process's own memory (RssAnon), its total memory, its CPU use while idle and
how fast it responds. The baseline is the second checkpoint, after a warm-up
round (the first shows every tab, which can load fallback fonts).

It fails if the app crashes or stops responding, if it uses CPU while idle, or
if memory ends up higher than early in the session: memory still allocated by
more than 20% (at least 4 MB), which shows a leak, or the process's own memory
by more than 50% (at least 10 MB), which also counts what the allocator holds on
to and wanders by several MB. "Early" is the median of the first half of the
checkpoints (caches fill up at first); "the end" is the lowest of the last three
(one checkpoint can catch a big paste still landing, but leaked memory never
comes back). See judge().

When a checkpoint's memory in use jumps (or the run fails on memory), it saves
evidence of what is holding it in target/soak/evidence-*/: see
collect_evidence(). SOAK_EVIDENCE_EVERY_CHECKPOINT=1 collects it at every
checkpoint, for testing that.

Needs gdb for the leak check (with passwordless sudo when not root, as on CI
runners); without it, only the process's memory is checked.

Usage: tests/soak/soak.py [--minutes 60] [--round-minutes 5] [--seed N]

Needs Xvfb, xdotool and xclip. Writes target/soak/ (results.json, the action
log, the app's log, and a screenshot on failure) and a Markdown summary to
$GITHUB_STEP_SUMMARY in GitHub Actions.
"""

import argparse
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
APP = Path(os.environ.get("APP", ROOT / "target/release/plainpad"))
OUT = ROOT / "target/soak"
DISPLAY = os.environ.get("SOAK_DISPLAY", ":94")
TICK_MS = 1000 / os.sysconf("SC_CLK_TCK")
W, H = 1000, 640  # main window size; click positions below assume it

WORDS = ("the quick brown fox jumps over the lazy dog lorem ipsum dolor sit amet "
         "https://example.com/a?b=c www.rust-lang.org").split()
UNICODE = ["é", "naïve", "Ünïcödé", "日本語", "中文字", "مرحبا", "שלום", "😀", "ﬁ", "Ελληνικά", "русский"]


class Failure(Exception):
    pass


def sh(*args, input=None):
    return subprocess.run(list(map(str, args)), capture_output=True, text=True, input=input)


def x(*args):
    sh("xdotool", *map(str, args))


def wait(pred, timeout, step=0.02):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        v = pred()
        if v:
            return v
        time.sleep(step)
    return None


def proc_status(pid):
    out = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        k, _, v = line.partition(":")
        if k in ("VmRSS", "RssAnon", "VmHWM"):
            out[k] = int(v.split()[0])
    return out


def live_kb(pid, log):
    """Bytes the app has allocated and not freed (all arenas, plus large mapped
    blocks), from glibc's malloc_stats, called in the app through gdb. Unlike
    the process's memory, this doesn't depend on fragmentation, so it shows a
    real leak. None if gdb can't attach."""
    gdb = ["gdb", "-p", str(pid), "-batch", "-ex", "set language c", "-ex", "call (void) malloc_stats()"]
    if os.geteuid() != 0 and shutil.which("sudo"):
        gdb = ["sudo", "-n", *gdb]  # attaching to a non-child needs privileges on Ubuntu
    try:
        subprocess.run(gdb, capture_output=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    time.sleep(0.3)
    text = log.read_text(errors="replace")
    total = text.rfind("Total (incl. mmap):")
    for line in text[total:].splitlines() if total >= 0 else []:
        if line.startswith("in use bytes"):
            return int(line.split("=")[1]) // 1024
    return None


def backtraces(pid, path):
    """Every thread's stack, via gdb, saved to `path`; returns a short version
    for the log (each thread's frames, function names only, up to the first
    of Plainpad's own), or None if gdb can't attach."""
    gdb = ["gdb", "-p", str(pid), "-batch", "-ex", "set pagination off", "-ex", "thread apply all bt"]
    if os.geteuid() != 0 and shutil.which("sudo"):
        gdb = ["sudo", "-n", *gdb]
    try:
        text = subprocess.run(gdb, capture_output=True, text=True, timeout=120).stdout
    except (OSError, subprocess.TimeoutExpired):
        return None
    path.write_text(text)
    out, frames, ours = [], 0, False
    for line in text.splitlines():
        if line.startswith("Thread "):
            m = re.search(r'"([^"]*)"\)?:?$', line)
            out.append(f"  thread {m.group(1) if m else line.split()[1]}:")
            frames, ours = 0, False
        elif line.startswith("#") and not ours and frames < 16:
            m = re.match(r"#\d+\s+(?:0x\w+ in )?(.+?) \(.*?\)(?: at (\S+))?", line)
            if m:
                func = re.sub(r"<.*>", "<..>", m.group(1))[:90]
                at = "/".join(m.group(2).split("/")[-2:]) if m.group(2) else ""
                out.append(f"    {func}{' at ' + at if at else ''}")
                frames += 1
                ours = func.startswith("plainpad::")
    return "\n".join(out)


def big_mappings(pid, n=15):
    """The largest anonymous memory mappings by resident size: [(size_kb, rss_kb, name)]."""
    out, cur = [], None
    for line in Path(f"/proc/{pid}/smaps").read_text().splitlines():
        f = line.split()
        if f and "-" in f[0] and ":" not in f[0]:
            a, b = (int(v, 16) for v in f[0].split("-"))
            name = f[5] if len(f) > 5 else "[anon]"
            cur = [(b - a) // 1024, 0, name] if name in ("[anon]", "[heap]") or name.startswith("[stack") else None
            if cur:
                out.append(cur)
        elif cur and f[0] == "Rss:":
            cur[1] = int(f[1])
    return sorted(out, key=lambda m: -m[1])[:n]


def malloc_info(pid, log):
    """glibc's malloc_info XML (per arena, plus large mapped blocks), via gdb."""
    gdb = ["gdb", "-p", str(pid), "-batch", "-ex", "set language c", "-ex", "call (int) malloc_info(0, stderr)"]
    if os.geteuid() != 0 and shutil.which("sudo"):
        gdb = ["sudo", "-n", *gdb]
    try:
        subprocess.run(gdb, capture_output=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    time.sleep(0.3)
    text = log.read_text(errors="replace")
    start = text.rfind("<malloc version")
    end = text.find("</malloc>", start)
    return text[start:end + len("</malloc>")] if start >= 0 and end > start else None


def summarize_evidence(ev, actions):
    """A few lines on what an evidence folder found, for the job log."""
    out = [f"    evidence: {len(ev['windows'])} window(s): " + ", ".join(w["title"] for w in ev["windows"])]
    for t in ev["tabs"]:
        flags = [f"{t['bytes']} bytes" if t["bytes"] is not None else "size unknown"]
        if t["original_bytes"] is not None and t["bytes"] != t["original_bytes"]:
            flags.append(f"original {t['original_bytes']}")
        if t["modified"]:
            flags.append("modified")
        if t["has_undo_history"]:
            flags.append("STILL HAS UNDO HISTORY")
        out.append(f"      tab {t['name']}: " + ", ".join(flags))
    out.append("      threads: " + ", ".join(f"{n} x{c}" for n, c in sorted(ev["threads"].items())))
    out.append("      largest memory blocks (MB resident): " + ", ".join(
        f"{rss / 1024:.1f} {name}" for _, rss, name in ev["largest_anonymous_mappings_kb"][:6]))
    # The process-wide totals are the last of each in malloc_info's report.
    info = ev.get("malloc_info") or ""
    mmaps = re.findall(r'<total type="mmap" count="(\d+)" size="(\d+)"/>', info)
    system = re.findall(r'<system type="current" size="(\d+)"/>', info)
    if mmaps and system:
        count, size = mmaps[-1]
        out.append(f"      allocator: {count} large blocks ({int(size) / 1048576:.1f} MB), "
                   f"{int(system[-1]) / 1048576:.1f} MB taken from the OS in all")
    counts = {}
    for line in actions:
        a = line.split(" ", 1)[-1]
        counts[a] = counts.get(a, 0) + 1
    out.append("      actions since the previous checkpoint: " + ", ".join(
        f"{a.removeprefix('a_')} {n}" for a, n in sorted(counts.items(), key=lambda kv: -kv[1])))
    return "\n".join(out)


def jumped(points):
    """Whether the newest checkpoint's memory in use is well above the run so far."""
    live = [p["live_kb"] for p in points]
    if len(live) < 2 or None in live:
        return False
    before = sorted(live[:-1])
    median = before[len(before) // 2]
    return live[-1] > median + max(median * 0.3, 8192)


HEAPTRACK = bool(os.environ.get("SOAK_HEAPTRACK"))


def app_descendant(root):
    """The process under `root` (heaptrack's script) running the app binary."""
    target = os.path.realpath(APP)
    children = {}
    for d in Path("/proc").iterdir():
        if d.name.isdigit():
            try:
                ppid = int((d / "stat").read_text().rsplit(")", 1)[1].split()[1])
            except (OSError, IndexError, ValueError):
                continue
            children.setdefault(ppid, []).append(int(d.name))
    todo = [root]
    while todo:
        pid = todo.pop()
        try:
            if os.path.realpath(f"/proc/{pid}/exe") == target:
                return pid
        except OSError:
            pass
        todo.extend(children.get(pid, []))
    return None


def heaptrack_summary(out_dir, top=15):
    """The allocation sites holding the most memory when the app stopped, as
    readable call chains (file:line, outside the standard library). The full
    report is saved next to the recording."""
    rec = sorted(out_dir.glob("heaptrack.*"), key=lambda p: p.stat().st_size)
    if not rec:
        return "heaptrack: no recording found"
    r = subprocess.run(["heaptrack_print", "-f", str(rec[-1]), "--print-leaks", "1", "--print-peaks", "0",
                        "--print-allocators", "0", "--print-temporary", "0", "--merge-backtraces", "0",
                        "-n", "200"], capture_output=True, text=True, timeout=1800)
    (out_dir / "heaptrack-still-allocated.txt").write_text(r.stdout)
    entry = re.compile(r"^([\d.]+)([KMG]?)B? leaked over (\d+) calls from")
    units = {"": 1, "K": 1024, "M": 1024 ** 2, "G": 1024 ** 3}
    sites, cur, total = {}, None, None

    def flush(e):
        if e:
            key = " <- ".join(e[2]) or "(standard library only)"
            size, calls = sites.get(key, (0, 0))
            sites[key] = (size + e[0], calls + e[1])

    for line in r.stdout.splitlines():
        m = entry.match(line)
        if m:
            flush(cur)
            cur = [float(m.group(1)) * units[m.group(2)], int(m.group(3)), []]
            continue
        if line.startswith("total memory leaked"):
            total = line.split(":", 1)[1].strip()
        s = line.strip()
        if cur is not None and s.startswith("at ") and "/rustc/" not in s and "library/" not in s:
            # Dependencies as "crate-version/src/file.rs:line"; our own code as "src/file.rs:line".
            loc = re.sub(r"^.*/registry/src/[^/]+/", "", s[3:])
            # Some dependency frames are recorded with a bare relative path: mark
            # those that aren't files of this repository.
            if loc.startswith("src/") and not (ROOT / loc.rsplit(":", 1)[0]).exists():
                loc = "(dep) " + loc
            loc = loc.replace("/home/runner/work/plainpad/plainpad/", "").replace(str(ROOT) + "/", "")
            ours = loc.startswith("src/")
            if len(cur[2]) < 4:
                if not cur[2] or cur[2][-1] != loc:
                    cur[2].append(loc)
                if ours:  # reached Plainpad's own code: that's the useful end of the chain
                    flush(cur)
                    cur = None
            elif ours:
                # Dependency frames filled the chain: skip to the first Plainpad frame.
                cur[2] += ["...", loc]
                flush(cur)
                cur = None
    flush(cur)
    lines = [f"heaptrack: still allocated when the app stopped: {total or '?'}; largest sites:"]
    for key, (size, calls) in sorted(sites.items(), key=lambda kv: -kv[1][0])[:top]:
        lines.append(f"  {size / 1048576:7.2f} MB in {calls:>9,} allocations  {key}")
    return "\n".join(lines)


def cpu_ms(pid):
    f = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) * TICK_MS


def make_files(d):
    files = {
        "notes.txt": "".join(f"line {i}: {' '.join(WORDS[i % 7:i % 7 + 6])}\n" for i in range(300)),
        "mixed.txt": "".join(f"{i} {' '.join(UNICODE)} {' '.join(WORDS[:5])}\n" for i in range(200)),
        "big.txt": "The quick brown fox jumps over the lazy dog, https://example.com/path and more.\n" * 75_000,
        "long.txt": "abc def; ghi, " * 22_000,
    }
    for name, text in files.items():
        (d / name).write_text(text)
    return files


class Soak:
    def __init__(self, args, work):
        self.rng = random.Random(args.seed)
        self.work = work
        self.originals = make_files(work)
        self.files = list(self.originals)
        self.cfg = tempfile.mkdtemp(prefix="soak-cfg-")
        self.log = open(OUT / "actions.log", "w")
        env = dict(os.environ, XDG_CONFIG_HOME=self.cfg, DISPLAY=DISPLAY)
        env.pop("WAYLAND_DISPLAY", None)
        self.applog = open(OUT / "app.log", "w")
        # A second instance, only for moving focus away and back (which makes the
        # main instance check its files on disk). Started first, so its window is
        # known and can be told apart (the app doesn't set _NET_WM_PID), and parked
        # in a corner where it never overlaps.
        self.sink = subprocess.Popen([str(APP)], env=dict(env, XDG_CONFIG_HOME=tempfile.mkdtemp()),
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.sink_win = wait(lambda: self.all_windows()[:1], 15)
        if not self.sink_win:
            raise Failure("the helper window never appeared")
        self.sink_win = self.sink_win[0]
        x("windowsize", self.sink_win, 200, 150)
        x("windowmove", self.sink_win, 1500, 950)
        cmd = [str(APP), *(str(work / f) for f in self.files)]
        if HEAPTRACK:
            # heaptrack records every allocation; the summary of what's still
            # allocated at the end goes in the log (see heaptrack_summary).
            cmd = ["heaptrack", "-o", str(OUT / "heaptrack"), *cmd]
        self._pid = None
        self.p = subprocess.Popen(cmd, env=env,
                                  stdout=self.applog, stderr=subprocess.STDOUT)
        self.main = wait(lambda: self.windows()[:1], 15)
        if not self.main:
            raise Failure("the app's window never appeared")
        self.main = self.main[0]
        self.wrap_flips = 0
        self.actions = 0
        self.new_tabs = 0  # untitled tabs opened since the last checkpoint, at most
        self.recent = []  # actions since the previous checkpoint, for evidence
        self.prev_recent = []
        self.place_main()
        # Big files load in the background; give them a moment.
        time.sleep(2)

    # ------------------------------------------------------------ helpers

    @staticmethod
    def all_windows():
        return sorted(sh("xdotool", "search", "--name", "Plainpad").stdout.split(), key=int)

    def windows(self):
        """The tested instance's windows, oldest first."""
        return [w for w in self.all_windows() if w != self.sink_win]

    @property
    def pid(self):
        """The app's own process (under heaptrack, self.p is heaptrack's wrapper script)."""
        if self._pid is None:
            self._pid = self.p.pid if not HEAPTRACK else wait(lambda: app_descendant(self.p.pid), 30, 0.2)
            if not self._pid:
                raise Failure("couldn't find the app's process under heaptrack")
        return self._pid

    def alive(self):
        if self.p.poll() is not None:
            raise Failure(f"the app exited (code {self.p.returncode}) after {self.actions} actions")

    def place_main(self):
        x("windowmove", self.main, 0, 0)
        x("windowsize", self.main, W, H)
        x("windowfocus", "--sync", self.main)
        time.sleep(0.15)

    def title(self):
        time.sleep(0.05)
        return sh("xdotool", "getwindowname", self.main).stdout.strip()

    def active_name(self):
        t = self.title()
        return t.removeprefix("*").removesuffix(" - Plainpad"), t.startswith("*")

    def note(self, what):
        line = f"{time.monotonic():.2f} {what}"
        self.log.write(line + "\n")
        self.recent.append(line)

    def text(self, n):
        out = []
        for _ in range(n):
            pool = UNICODE if self.rng.random() < 0.15 else WORDS
            out.append(self.rng.choice(pool))
        return " ".join(out)

    def clip(self, text):
        # xclip forks to serve the selection; it exits once another program takes it.
        subprocess.run(["xclip", "-selection", "clipboard"], input=text, text=True, timeout=10)

    def drag(self, x0, y0, x1, y1):
        x("mousemove", x0, y0)
        x("mousedown", 1)
        time.sleep(0.05)
        for k in range(1, 6):
            x("mousemove", x0 + (x1 - x0) * k // 5, y0 + (y1 - y0) * k // 5)
            time.sleep(0.04)
        x("mouseup", 1)
        time.sleep(0.3)

    # ------------------------------------------------------------ actions

    def a_type(self):
        x("type", "--delay", 4, self.text(self.rng.randint(1, 12)) + " ")

    def a_enter(self):
        x("key", "--repeat", self.rng.randint(1, 3), "Return")

    def a_delete(self):
        key = self.rng.choice(["BackSpace", "Delete", "ctrl+BackSpace", "ctrl+Delete"])
        x("key", "--repeat", self.rng.randint(1, 20), "--delay", 2, key)

    def a_move(self):
        key = self.rng.choice(["Left", "Right", "Up", "Down", "Home", "End", "Prior", "Next", "ctrl+Home",
                               "ctrl+End", "ctrl+Left", "ctrl+Right"])
        if self.rng.random() < 0.3:
            key = "shift+" + key
        x("key", "--repeat", self.rng.randint(1, 8), "--delay", 2, key)

    def a_click(self):
        x("mousemove", "--window", self.main, self.rng.randint(20, W - 40), self.rng.randint(70, H - 120))
        x("click", "--repeat", self.rng.choice([1, 1, 1, 2, 3]), "--delay", 30, 1)

    def a_scroll(self):
        x("mousemove", "--window", self.main, 400, 300)
        x("click", "--repeat", self.rng.randint(1, 15), "--delay", 5, self.rng.choice([4, 5]))

    def a_undo(self):
        x("key", "--repeat", self.rng.randint(1, 30), "--delay", 2, self.rng.choice(["ctrl+z", "ctrl+y"]))

    def a_select_all(self):
        x("key", "ctrl+a")
        x("type", "--delay", 4, self.text(3)) if self.rng.random() < 0.5 else x("key", "Delete")

    def a_copy_paste(self):
        x("key", "shift+End", self.rng.choice(["ctrl+c", "ctrl+x"]), "End", "ctrl+v")

    def a_paste_outside(self):
        size = self.rng.choice([100, 10_000, 200_000, 1_000_000, 3_000_000])
        line = self.text(12) + "\n"
        self.clip((line * (size // len(line) + 1))[:size])
        x("key", "ctrl+v")
        time.sleep(0.5)

    def a_new_tab(self):
        if self.new_tabs >= 12:
            return self.a_switch_tab()
        self.new_tabs += 1
        x("key", "ctrl+n")
        x("type", "--delay", 4, self.text(5))

    def a_switch_tab(self):
        x("key", self.rng.choice(["ctrl+Tab", "ctrl+shift+Tab", "ctrl+1", "ctrl+3", "ctrl+9", "ctrl+Next"]))

    def a_close_tab(self):
        name, dirty = self.active_name()
        if name.startswith("Untitled"):
            x("key", "ctrl+w")
            if dirty:
                time.sleep(0.2)
                x("key", "Tab", "Return")  # Don't Save

    def a_save(self):
        name, dirty = self.active_name()
        if dirty and name in self.files:
            x("key", "ctrl+s")
            time.sleep(0.3)

    def a_find(self):
        x("key", "ctrl+f", "ctrl+a")
        x("type", "--delay", 4, self.rng.choice(WORDS + UNICODE))
        x("key", "--repeat", self.rng.randint(1, 5), "--delay", 20, self.rng.choice(["Return", "shift+F3"]))
        x("key", "Escape")

    def a_replace_all(self):
        self.place_main()
        x("key", "ctrl+h", "ctrl+a")
        x("type", "--delay", 4, self.rng.choice(WORDS))
        x("mousemove", "--window", self.main, 275, 597)  # the Replace field
        x("click", 1)
        x("key", "ctrl+a")
        x("type", "--delay", 4, self.rng.choice(WORDS + UNICODE))
        x("mousemove", "--window", self.main, 602, 597)  # Replace all
        x("click", 1)
        time.sleep(0.3)
        x("key", "Escape")

    def a_zoom(self):
        x("key", "--repeat", self.rng.randint(1, 4), "--delay", 20, self.rng.choice(["ctrl+equal", "ctrl+minus"]))

    def a_wrap(self):
        x("key", "alt+z")
        self.wrap_flips += 1

    def a_resize(self):
        x("windowsize", self.main, self.rng.randint(500, 1500), self.rng.randint(300, 950))
        time.sleep(0.2)
        self.place_main()

    def a_context_menu(self):
        x("mousemove", "--window", self.main, self.rng.randint(50, 600), self.rng.randint(80, 400))
        x("click", 3)
        time.sleep(0.1)
        x("key", "Down", "Escape")

    def a_drag_tab(self):
        """Drags the first tab out into a new window, then back."""
        self.place_main()
        before = len(self.windows())
        self.drag(40, 43, 700, 450)
        if wait(lambda: len(self.windows()) > before, 3):
            self.empty_extra_windows()
        self.place_main()

    ACTIONS = [
        (a_type, 30), (a_enter, 6), (a_delete, 10), (a_move, 14), (a_click, 6), (a_scroll, 6), (a_undo, 6),
        (a_select_all, 2), (a_copy_paste, 4), (a_paste_outside, 2), (a_new_tab, 2), (a_switch_tab, 5),
        (a_close_tab, 2), (a_save, 2), (a_find, 3), (a_replace_all, 1), (a_zoom, 2), (a_wrap, 1),
        (a_resize, 1), (a_context_menu, 2), (a_drag_tab, 1),
    ]

    def run_round(self, seconds):
        fns, weights = zip(*self.ACTIONS)
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            fn = self.rng.choices(fns, weights)[0]
            self.note(fn.__name__)
            fn(self)
            self.actions += 1
            time.sleep(self.rng.uniform(0.01, 0.05))
            self.alive()

    # ------------------------------------------------------------ checkpoints

    def empty_extra_windows(self):
        """Drags every tab of every other window back onto the main window's tab bar."""
        for _ in range(30):
            extra = [w for w in self.windows() if w != self.main]
            if not extra:
                return
            w = extra[0]
            out = sh("xdotool", "getwindowgeometry", "--shell", w).stdout
            geo = dict(line.split("=", 1) for line in out.splitlines() if "=" in line)
            wx, wy = int(geo["X"]), int(geo["Y"])
            x("windowfocus", "--sync", w)
            self.drag(wx + 40, wy + 43, 300, 43)
        raise Failure("couldn't move tabs back from an extra window")

    def checkpoint(self):
        """Brings the app back to its starting state and measures it."""
        self.note("checkpoint")
        self.prev_recent, self.recent = self.recent, []
        # Let pastes still in flight land first (a big one takes a moment), and
        # make sure no later one brings big text back.
        self.clip("x")
        time.sleep(2)
        x("key", "Escape", "Escape", "Escape")
        self.empty_extra_windows()
        self.place_main()
        x("key", "Escape", "Escape")
        # Discard untitled tabs; save modified file tabs.
        clean_run = 0
        self.new_tabs = 0
        for _ in range(400):
            name, dirty = self.active_name()
            if name.startswith("Untitled"):
                x("key", "ctrl+w")
                if dirty:
                    time.sleep(0.25)
                    x("key", "Tab", "Return")
                clean_run = 0
                continue
            if dirty:
                x("key", "ctrl+s")
                if not wait(lambda: not self.active_name()[1], 20, 0.1):
                    raise Failure(f"saving {name} never finished")
                clean_run = 0
            clean_run += 1
            if clean_run > len(self.files):
                break
            x("key", "ctrl+Tab")
        else:
            raise Failure("couldn't get back to the starting tabs")
        # Put the original text back on disk; moving focus away and back reloads the (clean) tabs.
        for name, text in self.originals.items():
            (self.work / name).write_text(text)
        x("windowfocus", "--sync", self.sink_win)
        time.sleep(0.3)
        self.place_main()
        time.sleep(3)  # the big file reloads in the background
        if self.wrap_flips % 2:
            x("key", "alt+z")
            self.wrap_flips = 0
        # Reset zoom; changing it also empties the glyph cache.
        x("key", "ctrl+0", "ctrl+equal", "ctrl+0", "ctrl+1", "ctrl+Home")
        self.clip("x")
        # Responsiveness: how long a new tab takes to appear.
        t = time.monotonic()
        x("key", "ctrl+n")
        if not wait(lambda: self.title().startswith("Untitled"), 10, 0.005):
            raise Failure("the app stopped responding")
        probe_ms = (time.monotonic() - t) * 1000
        x("key", "ctrl+w")
        time.sleep(3)
        self.alive()
        cpu0 = cpu_ms(self.pid)
        time.sleep(2)
        idle = cpu_ms(self.pid) - cpu0
        st = proc_status(self.pid)
        self.applog.flush()
        live = live_kb(self.pid, OUT / "app.log")
        return {"actions": self.actions, "live_kb": live, "heap_kb": st["RssAnon"], "rss_kb": st["VmRSS"],
                "peak_rss_kb": st["VmHWM"], "idle_cpu_ms": round(idle), "probe_ms": round(probe_ms)}

    # ------------------------------------------------------------ evidence

    def collect_evidence(self, name, point):
        """Saves what the app looks like right after a checkpoint whose memory
        jumped, to show what is holding on to it: run once the measurements are
        taken (it copies text out of the app, which uses memory itself)."""
        d = OUT / name
        d.mkdir(parents=True, exist_ok=True)
        ev = {"checkpoint": point}
        (d / "actions-before.log").write_text("\n".join(self.prev_recent) + "\n")
        # Non-invasive first: windows, a screenshot (background jobs show in the
        # status bar), threads, big memory mappings and glibc's own report.
        ev["windows"] = []
        for w in self.windows():
            geo = dict(line.split("=", 1) for line in
                       sh("xdotool", "getwindowgeometry", "--shell", w).stdout.splitlines() if "=" in line)
            ev["windows"].append({"id": w, "title": sh("xdotool", "getwindowname", w).stdout.strip(),
                                  "x": geo.get("X"), "y": geo.get("Y"), "w": geo.get("WIDTH"),
                                  "h": geo.get("HEIGHT")})
        sh("import", "-window", "root", str(d / "screen.png"))
        names = {}
        for t in Path(f"/proc/{self.pid}/task").iterdir():
            n = (t / "comm").read_text().strip()
            names[n] = names.get(n, 0) + 1
        ev["threads"] = names
        ev["largest_anonymous_mappings_kb"] = big_mappings(self.pid)
        ev["malloc_info"] = malloc_info(self.pid, OUT / "app.log")
        # Then each tab: its text length (copied out), and whether it still has
        # undo history, which the checkpoint's reload should have cleared.
        ev["tabs"] = []
        self.place_main()
        x("key", "ctrl+1")
        first = None
        for _ in range(40):
            name, dirty = self.active_name()
            if first is None:
                first = name
            elif name == first:
                break
            x("key", "ctrl+a", "ctrl+c")
            time.sleep(0.5)
            try:
                text = subprocess.run(["xclip", "-o", "-selection", "clipboard"], capture_output=True,
                                      timeout=30).stdout
                size = len(text)
            except subprocess.TimeoutExpired:
                size = None
            x("key", "ctrl+Home", "ctrl+z")
            undo = self.active_name()[1] and not dirty  # undo changed the text: history survived
            if undo:
                x("key", "ctrl+y")
            ev["tabs"].append({"name": name, "modified": dirty, "bytes": size, "has_undo_history": undo,
                               "original_bytes": len(self.originals[name].encode())
                               if name in self.originals else None})
            x("key", "ctrl+Tab")
        self.clip("x")
        (d / "evidence.json").write_text(json.dumps(ev, indent=2) + "\n")
        # Artifacts aren't always easy to get at, so the essentials go in the log too.
        print(summarize_evidence(ev, self.prev_recent), flush=True)
        return d

    def close(self):
        if HEAPTRACK and self._pid and self.p.poll() is None:
            # Stop the app itself; heaptrack then finishes writing its recording.
            try:
                os.kill(self._pid, 9)
            except ProcessLookupError:
                pass
            try:
                self.p.wait(timeout=120)
            except subprocess.TimeoutExpired:
                pass
        for p in (self.p, self.sink):
            if p.poll() is None:
                p.kill()
                p.wait()
        self.log.close()
        self.applog.close()
        shutil.rmtree(self.cfg, ignore_errors=True)


# (measure, description, allowed growth ratio, allowed growth at least, in KB).
# Memory still allocated shows leaks. The process's own memory also includes
# what the allocator holds on to, which wanders by several MB, so its limit is
# looser.
LIMITS = [
    ("live_kb", "memory in use", 0.2, 4096),
    ("heap_kb", "process's own memory", 0.5, 10240),
]


def judge(points, key, ratio, floor_kb):
    """(reference, end, limit) for one measure, or None if it wasn't measured.

    The reference is the median of the first half of the checkpoints: caches
    fill up over the first part of a session, and that isn't a leak. The end
    is the lowest of the last three: a checkpoint can catch work still settling
    (a big paste landing), giving a one-off spike that the next one doesn't
    show, while leaked memory never comes back, so it raises all three."""
    values = [p[key] for p in points]
    if any(v is None for v in values):
        return None
    first = sorted(values[: max(1, (len(values) + 1) // 2)])
    ref = first[len(first) // 2]
    end = min(values[-3:])
    return ref, end, ref + max(ref * ratio, floor_kb)


def report(points, verdicts):
    lines = ["| Minute | Actions | In use | Own memory | Total (RSS) | Peak RSS | Idle CPU (2 s) | New tab |",
             "|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for p in points:
        live = "–" if p["live_kb"] is None else f"{p['live_kb'] / 1024:.1f} MB"
        lines.append(f"| {p['minute']:.0f} | {p['actions']:,} | {live} | {p['heap_kb'] / 1024:.1f} MB | "
                     f"{p['rss_kb'] / 1024:.1f} MB | {p['peak_rss_kb'] / 1024:.1f} MB | {p['idle_cpu_ms']} ms | "
                     f"{p['probe_ms']} ms |")
    return "\n".join(lines) + "\n\n" + "\n".join(f"- {v}" for v in verdicts)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--minutes", type=float, default=60)
    ap.add_argument("--round-minutes", type=float, default=5)
    ap.add_argument("--warmup-minutes", type=float, default=1)
    ap.add_argument("--seed", type=int, default=int(time.time()))
    args = ap.parse_args()
    if not APP.exists():
        sys.exit(f"{APP} not found: cargo build --release first")
    OUT.mkdir(parents=True, exist_ok=True)
    print(f"soak: {args.minutes} min, seed {args.seed}", flush=True)
    xvfb = subprocess.Popen(["Xvfb", DISPLAY, "-screen", "0", "1700x1100x24"], stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL)
    os.environ["DISPLAY"] = DISPLAY
    work = Path(tempfile.mkdtemp(prefix="soak-"))
    points, verdicts, failed, soak = [], [], False, None
    start = time.monotonic()
    try:
        wait(lambda: sh("xdotool", "getmouselocation").returncode == 0, 10, 0.1)
        soak = Soak(args, work)
        soak.run_round(args.warmup_minutes * 60)
        # The first checkpoint shows every tab, which can load fallback fonts for the
        # first time; the baseline is the next one.
        soak.checkpoint()
        end = start + args.minutes * 60
        evidence = []
        always = bool(os.environ.get("SOAK_EVIDENCE_EVERY_CHECKPOINT"))  # for testing the collection
        while True:
            p = soak.checkpoint()
            p["minute"] = (time.monotonic() - start) / 60
            points.append(p)
            print(f"  minute {p['minute']:.1f}: {json.dumps(p)}", flush=True)
            # Memory jumped: record what's holding it, while it's still there (a few times at most).
            if (always or jumped(points)) and len(evidence) < 3:
                d = soak.collect_evidence(f"evidence-minute-{p['minute']:.0f}", p)
                evidence.append(d.name)
                print(f"  memory jumped: evidence saved in {d}", flush=True)
            left = end - time.monotonic()
            if left <= 30:
                break
            soak.run_round(min(args.round_minutes * 60, left))
        last = points[-1]
        for key, what, ratio, floor_kb in LIMITS:
            v = judge(points, key, ratio, floor_kb)
            if v is None:
                verdicts.append(f"skipped: {what} (gdb couldn't attach)")
                continue
            ref, end, limit = v
            verdicts.append(("FAIL: " if end > limit else "ok: ") + f"{what}: {ref / 1024:.1f} MB early on, "
                            f"{end / 1024:.1f} MB at the end (limit {limit / 1024:.1f} MB)")
            failed |= end > limit
        if failed and not evidence:
            evidence.append(soak.collect_evidence("evidence-end", last).name)
        if evidence:
            verdicts.append(f"evidence of what held memory: {', '.join(evidence)} (in the soak-results artifact)")
        busy = [p for p in points if p["idle_cpu_ms"] > 30]
        if busy:
            failed = True
            verdicts.append(f"FAIL: CPU used while idle at {len(busy)} checkpoint(s)")
        else:
            verdicts.append("ok: no CPU used while idle")
        verdicts.append(f"ok: {last['actions']:,} actions in {last['minute']:.0f} minutes without a crash")
    except Failure as e:
        failed = True
        verdicts.append(f"FAIL: {e}")
        sh("import", "-window", "root", str(OUT / "failure.png"))
        # What the app was doing: the last actions, and where each thread is.
        if soak and soak.pid and Path(f"/proc/{soak.pid}").exists():
            print("  last actions:\n" + "\n".join("    " + a for a in soak.recent[-15:]), flush=True)
            bt = backtraces(soak.pid, OUT / "failure-backtraces.txt")
            print("  threads (full stacks in failure-backtraces.txt):\n" + (bt or "    gdb couldn't attach"),
                  flush=True)
    finally:
        if soak:
            soak.close()
        if HEAPTRACK:
            try:
                hs = heaptrack_summary(OUT)
            except (OSError, subprocess.SubprocessError) as e:
                hs = f"heaptrack: couldn't read the recording: {e}"
            print(hs, flush=True)
            verdicts.append("```\n" + hs + "\n```")
        xvfb.kill()
        shutil.rmtree(work, ignore_errors=True)
    verdicts.append(f"seed {args.seed} (rerun with --seed {args.seed}; actions in target/soak/actions.log)")
    (OUT / "results.json").write_text(json.dumps({"seed": args.seed, "checkpoints": points,
                                                  "verdicts": verdicts}, indent=2) + "\n")
    table = report(points, verdicts)
    print(table)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as f:
            f.write("## Soak test\n\n" + table + "\n")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
