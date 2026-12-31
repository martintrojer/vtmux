#!/usr/bin/env python3
"""Window-switch latency, server CPU and RSS (docs/test-health/2026-12-31-window-switch.md).

    python3 scripts/bench-window-switch.py [--rounds N] [--n N] [--sizes 100x50,300x80] name=binary ...
    python3 scripts/bench-window-switch.py --rss 300x80 name=binary ...

From C-b n to the last pane row of the other window, one client, one pane per
window: "sparse" has 10 characters on each line, "full" fills them. --rss is the
server with 11 such windows, 1.5 s after the last switch. Linux and macOS.

A size is the window's (and its pane's), not the client's: 300x80 is a client
PTY of 300x81, one row of it the status line.

Servers for every binary run side by side and are measured in interleaved
batches, so host load hits each alike. Private TMUX_TMPDIR, $TMUX unset, every
server killed at the end."""
import os, pty, fcntl, termios, struct, subprocess, threading, time, sys, statistics, tempfile, shutil, atexit, signal
args = sys.argv[1:]
def opt(name, d):
    if name in args:
        i = args.index(name); v = args[i + 1]; del args[i:i + 2]; return v
    return d
ROUNDS = int(opt("--rounds", 4)); N = int(opt("--n", 25)); SIZES = opt("--sizes", "100x50,200x50,300x80")
KINDS = opt("--kinds", "sparse,full").split(","); GAPS = opt("--gaps", "0,30").split(","); RSS = opt("--rss", "")
bins = [a.split("=", 1) for a in args]
work = tempfile.mkdtemp(prefix="vtmux-ws-", dir="/tmp")
env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
env.update(TMUX_TMPDIR=work, TERM="xterm-256color", LC_ALL="en_US.UTF-8")
live = []
MARK = ("qwertyuiop", "ZXCVBNMASD", "8642097531")
def cleanup():
    for s in live: s.t("kill-server")
    shutil.rmtree(work, ignore_errors=True)
atexit.register(cleanup)
for sig in (signal.SIGTERM, signal.SIGINT): signal.signal(sig, lambda *_: sys.exit(1))
class Server:
    def __init__(self, name, binary, cols, rows, kind, windows=2):
        self.name, self.b, self.cols, self.rows = name, binary, cols, rows
        self.label = f"rv{len(live)}{name}"[:12]; live.append(self)
        self.f = []
        for w in range(windows):
            p = f"{work}/{self.label}-{w}"
            with open(p, "w") as f:
                for i in range(rows - 1):
                    text = ("abcdefghij", "0123456789", "KLMNOPQRST")[w % 3]
                    body = text if kind == "sparse" else ((text[i % 10:] + text[:i % 10]) * cols)[:cols - 1]
                    f.write(body + "\n")
                f.write(MARK[w % 3])
            self.f.append(f"stty -echo; cat {p}; exec cat")
        self.t("-f", "/dev/null", "new", "-d", "-s", "a", "-x", str(cols), "-y", str(rows + 1), self.f[0])
        for o in (("status-right", "R"), ("status-interval", "0"), ("automatic-rename", "off")): self.t("set", "-g", *o)
        self.pid = int(self.t("display", "-p", "#{pid}").stdout)
        self.m, s = pty.openpty()
        fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", rows + 1, cols, 0, 0))
        subprocess.Popen([binary, "-L", self.label, "attach", "-t", "a"], stdin=s, stdout=s, stderr=s, env=env, start_new_session=True)
        os.close(s)
        self.cv = threading.Condition(); self.buf = b""; self.last = time.monotonic(); self.bytes = 0
        threading.Thread(target=self.drain, daemon=True).start()
        self.quiet(0.4)
        for f in self.f[1:]: self.t("neww", "-t", "a", f); self.quiet(0.15)
        self.at = windows - 1; self.w = windows
        for _ in range(windows * 2): self.switch()
        self.quiet(0.2)
    def t(self, *a): return subprocess.run([self.b, "-L", self.label, *a], env=env, capture_output=True, text=True, timeout=20)
    def drain(self):
        while True:
            try: b = os.read(self.m, 1 << 20)
            except OSError: return
            if not b: return
            with self.cv: self.buf += b; self.bytes += len(b); self.last = time.monotonic(); self.cv.notify()
    def quiet(self, s):
        while time.monotonic() - self.last < s: time.sleep(0.01)
    def switch(self):
        """C-b n to the last pane row of the other window (MARK, after which only the status line is left)."""
        self.at = (self.at + 1) % self.w; end = MARK[self.at % 3].encode()
        with self.cv: self.buf = b""
        t0 = time.perf_counter(); os.write(self.m, b"\x02n")
        with self.cv:
            if not self.cv.wait_for(lambda: end in self.buf, 5): raise SystemExit(f"{self.name}: no {end}: {self.buf[-300:]!r}")
        return (time.perf_counter() - t0) * 1000
    def cpu(self):
        t = subprocess.run(["ps", "-o", "time=", "-p", str(self.pid)], capture_output=True, text=True).stdout.strip()
        s = 0.0
        for part in t.split(":"): s = s * 60 + float(part)
        return s * 1000
    def rss(self): return int(subprocess.run(["ps", "-o", "rss=", "-p", str(self.pid)], capture_output=True, text=True).stdout)
print("load", os.getloadavg())
print("sizes: window/pane; the client PTY has 1 more row, the status line")
if RSS:
    cols, rows = map(int, RSS.split("x"))
    for name, b in bins:
        for kind in KINDS:
            s = Server(name, b, cols, rows, kind, 11); time.sleep(1.5); print(f"rss {RSS} 11 windows {kind:6} {name:8} {s.rss()/1024:.1f} MB")
    sys.exit()
for size in SIZES.split(","):
    cols, rows = map(int, size.split("x"))
    for kind in KINDS:
        ss = [Server(n, b, cols, rows, kind) for n, b in bins]
        for gap in GAPS:
            lat = {s.name: [] for s in ss}; cpu = dict.fromkeys(lat, 0.0)
            for r in range(ROUNDS):
                for s in (ss if r % 2 else ss[::-1]):
                    c0 = s.cpu(); n = N if gap != "0" else N * 6
                    for _ in range(n):
                        if gap != "0": time.sleep(int(gap) / 1000)
                        lat[s.name].append(s.switch())
                    cpu[s.name] += (s.cpu() - c0)
            print(f"{size:7} {kind:6} gap={gap:>2}ms " + "  ".join(
                f"{k}: med {statistics.median(v):.2f} p10 {statistics.quantiles(v, n=10)[0]:.2f} cpu/sw {cpu[k]/len(v):.2f}" for k, v in lat.items()), flush=True)
        for s in ss: s.t("kill-server"); live.remove(s)
