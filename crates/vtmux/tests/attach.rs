//! Real binary under a PTY; all runs have private labels and pinned env.
mod common;
mod par;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::cell::Cell;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use vtmux_vt::{CaptureOpts, PaneTerm, capture};

/// How long a wait for a state lasts before it fails: it only ends a hang.
/// A loaded host (a gate's parallel suites, a CI runner) can take seconds
/// to schedule a client, a server or a pane's program (oracle/README.md,
/// *Races under load*), so no wait for a state is shorter.
const HANG: Duration = common::HANG;

struct World {
    bin: PathBuf,
    label: String,
    home: tempfile::TempDir,
    /// `TMUX_TMPDIR` of every command and client: a server leaves its socket
    /// file behind when it exits, so the world owns the directory and removes
    /// it on drop. Never the user's real `/tmp/tmux-<uid>/`.
    sockets: tempfile::TempDir,
    /// `TERM` for the client.
    term: &'static str,
    /// The client terminal's size in pixels (`ws_xpixel`, `ws_ypixel`).
    pixels: (u16, u16),
}
impl World {
    fn new(bin: PathBuf) -> Self {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        common::reap_dead_owners("att");
        Self {
            bin,
            label: format!(
                "att{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            home: tempfile::tempdir().unwrap(),
            // Under /tmp, not $TMPDIR: the socket path (dir, `tmux-<uid>`,
            // label) must fit `sun_path`, 104 bytes on macOS, where
            // $TMPDIR is /var/folders/....
            sockets: tempfile::Builder::new()
                .prefix("vta")
                .tempdir_in("/tmp")
                .unwrap(),
            term: "xterm-256color",
            pixels: (0, 0),
        }
    }
    fn args(&self) -> Vec<String> {
        vec![
            "-L".into(),
            self.label.clone(),
            "-f".into(),
            "/dev/null".into(),
        ]
    }
    fn env(&self) -> Vec<(&str, String)> {
        vec![
            ("HOME", self.home.path().display().to_string()),
            ("TMUX_TMPDIR", self.sockets.path().display().to_string()),
            ("SHELL", "/bin/sh".into()),
            ("TERM", self.term.into()),
            ("PS1", "$ ".into()),
            ("ENV", "/dev/null".into()),
            ("LC_ALL", "C.UTF-8".into()),
            ("PATH", "/usr/bin:/bin".into()),
        ]
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(self.args())
            .args(args)
            .env_clear()
            .envs(self.env());
        cmd
    }
    fn cli(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().unwrap()
    }
    fn attach(&self, args: &[&str]) -> Attached {
        self.attach_sized(args, 40, 10)
    }
    /// [`common::wait_gone`].
    fn wait_gone(&self) {
        common::wait_gone(|| {
            let ls = self.cli(&["ls"]);
            let stderr = String::from_utf8_lossy(&ls.stderr).into_owned();
            (ls.status.success(), stderr)
        });
    }
    fn attach_sized(&self, args: &[&str], cols: u16, rows: u16) -> Attached {
        self.attach_env(args, cols, rows, &[])
    }
    /// `attach_sized` with extra variables in the client's environment.
    fn attach_env(&self, args: &[&str], cols: u16, rows: u16, extra: &[(&str, &str)]) -> Attached {
        let mut cmd = CommandBuilder::new(&self.bin);
        cmd.args(self.args());
        cmd.args(args);
        self.spawn_attached(cmd, cols, rows, extra)
    }
    /// `attach_env` with the whole command given (`cmd` already has the
    /// binary and its arguments, or a shell that runs them).
    fn spawn_attached(
        &self,
        mut cmd: CommandBuilder,
        cols: u16,
        rows: u16,
        extra: &[(&str, &str)],
    ) -> Attached {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: self.pixels.0,
                pixel_height: self.pixels.1,
            })
            .unwrap();
        cmd.env_clear();
        for (k, v) in self.env() {
            cmd.env(k, v);
        }
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&bytes);
        let paused = Arc::new(AtomicBool::new(false));
        let pause = Arc::clone(&paused);
        let rate = Arc::new(AtomicUsize::new(0));
        let limit = Arc::clone(&rate);
        let eof = Arc::new(AtomicBool::new(false));
        let at_eof = Arc::clone(&eof);
        thread::spawn(move || {
            let mut buf = [0; 8192];
            loop {
                // A stalled terminal: stop draining the master.
                while pause.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(10));
                }
                // A slow terminal: at most `rate` bytes a second, in 20 ms
                // slices (reviewer-29 slow.py).
                let rate = limit.load(Ordering::Relaxed);
                let want = if rate == 0 {
                    buf.len()
                } else {
                    (rate / 50).clamp(1, buf.len())
                };
                let Ok(n) = reader.read(&mut buf[..want]) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
                if rate != 0 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
            at_eof.store(true, Ordering::Release);
        });
        let writer = pair.master.take_writer().unwrap();
        Attached {
            master: pair.master,
            writer,
            child,
            bytes,
            paused,
            rate,
            eof,
            size: (cols, rows),
        }
    }
}
impl Drop for World {
    /// The world's server goes with `kill-server`, and anything else it
    /// started is killed ([`common::teardown`]). A server or client of the
    /// world that `kill-server` did not end (one on another socket, which
    /// the test should have ended itself) fails a test that passed
    /// otherwise.
    fn drop(&mut self) {
        let killed = common::teardown(self.sockets.path(), &self.label, None, |args| {
            self.command(args)
        });
        let ours: Vec<_> = killed
            .iter()
            .filter(|(_, command)| {
                let program = command.split_whitespace().next().unwrap_or_default();
                matches!(
                    std::path::Path::new(program)
                        .file_name()
                        .and_then(|n| n.to_str()),
                    Some("vtmux" | "tmux")
                )
            })
            .collect();
        if !thread::panicking() {
            assert!(
                ours.is_empty(),
                "{}: left running after kill-server (now killed): {ours:?}",
                self.label
            );
        }
    }
}
struct Attached {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    bytes: Arc<Mutex<Vec<u8>>>,
    paused: Arc<AtomicBool>,
    /// Bytes per second the terminal drains; 0 is unlimited.
    rate: Arc<AtomicUsize>,
    /// The reader has seen the terminal close: every byte the client
    /// wrote is in `bytes`.
    eof: Arc<AtomicBool>,
    size: (u16, u16),
}
impl Attached {
    /// The terminal changes size; the kernel sends the client SIGWINCH.
    fn resize(&mut self, cols: u16, rows: u16) {
        self.resize_pixels(cols, rows, (0, 0));
    }
    /// `resize` with the terminal's size in pixels.
    fn resize_pixels(&mut self, cols: u16, rows: u16, (x, y): (u16, u16)) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: x,
                pixel_height: y,
            })
            .unwrap();
        self.size = (cols, rows);
    }
    fn keys(&mut self, b: &[u8]) {
        self.writer.write_all(b).unwrap();
        self.writer.flush().unwrap();
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
    }
    fn screen(&self) -> PaneTerm {
        let mut t = PaneTerm::new(self.size.0, self.size.1, 100);
        t.feed(&self.bytes.lock().unwrap());
        t
    }
    fn wait(&self, predicate: impl Fn(&Self) -> bool) {
        self.wait_for(HANG, predicate);
    }
    fn wait_for(&self, limit: Duration, predicate: impl Fn(&Self) -> bool) {
        self.wait_labelled("", limit, predicate);
    }
    /// `wait_for`, naming the binary under test in the timeout message.
    fn wait_labelled(&self, what: &str, limit: Duration, predicate: impl Fn(&Self) -> bool) {
        let end = Instant::now() + limit;
        while !predicate(self) {
            assert!(
                Instant::now() < end,
                "timeout{}{what}: {:?}",
                if what.is_empty() { "" } else { " " },
                self.text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn signal(&self, signal: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_raw(
            i32::try_from(self.child.process_id().unwrap()).unwrap(),
        )
        .unwrap();
        rustix::process::kill_process(pid, signal).unwrap();
    }
    /// The client's exit code once it has exited.
    fn status(&mut self) -> Option<u32> {
        self.child.try_wait().unwrap().map(|s| s.exit_code())
    }
    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
    /// Wait (at most [`HANG`]) for the client to exit: its exit code. What
    /// it wrote last may still be in the terminal ([`Self::exited`] reads
    /// it).
    fn reaped(&mut self) -> u32 {
        let end = Instant::now() + HANG;
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s.exit_code();
            }
            assert!(Instant::now() < end, "client still running");
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn exited(&mut self, code: u32) {
        let status = self.reaped();
        // What the client wrote last (its teardown, `[detached]`) may still
        // be in the terminal: read it to the end (a slow terminal takes a
        // while), unless a stalled terminal holds it there.
        common::wait("the terminal to close", || {
            self.eof.load(Ordering::Acquire) || self.paused.load(Ordering::Relaxed)
        });
        let text = self.text();
        let tail: String = text
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        assert_eq!(status, code, "client output tail: {tail:?}");
    }
}
impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn bins() -> Vec<PathBuf> {
    let mut bins = vec![PathBuf::from(env!("CARGO_BIN_EXE_vtmux"))];
    let reference = common::reference();
    assert!(
        reference.exists(),
        "reference tmux missing: {}",
        reference.display()
    );
    bins.push(reference);
    bins
}
/// A world owns its socket directory: the server's socket and an attached
/// client's both live in it, it is short enough for `sun_path`, and it goes
/// away with the world. A server leaves its socket file behind on exit (tmux
/// does too), so without this every test strands one in the user's real
/// `/tmp/tmux-<uid>/`.
#[test]
fn world_sockets_live_in_a_private_dir() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let dir = w.sockets.path().canonicalize().unwrap();
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|_| w.cli(&["lsc"]).stdout.len() > 1);
        let out = w.cli(&["display", "-p", "#{socket_path}"]);
        let sock = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        assert!(
            sock.starts_with(&dir),
            "{} not in {}",
            sock.display(),
            dir.display()
        );
        assert!(sock.exists(), "{}", sock.display());
        // tmux fails at sizeof sun_path (client.c:114-116); macOS has 104.
        assert!(sock.as_os_str().len() < 100, "{}", sock.display());
        a.keys(b"\x02d");
        a.exited(0);
        drop(w);
        assert!(!dir.exists(), "{} outlived its world", dir.display());
    });
}
fn pane_text(a: &Attached) -> String {
    String::from_utf8(capture(&a.screen(), CaptureOpts::default())).unwrap()
}
#[test]
fn attach_detach_frames_and_exit() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            r"printf '\033]2;t\033\\'; printf '$ '; exec cat",
        ]);
        a.wait(|a| pane_text(a).contains('$'));
        a.wait(|a| {
            pane_text(a)
                .lines()
                .nth(9)
                .is_some_and(|r| r.starts_with("[a] 0:w*"))
        });
        let status = vtmux_vt::snapshot(&a.screen());
        assert_eq!(
            status.cell(0, 9).unwrap().style.fg,
            vtmux_vt::Color::Palette(0)
        );
        assert_eq!(
            status.cell(0, 9).unwrap().style.bg,
            vtmux_vt::Color::Palette(2)
        );
        a.keys(b"echo hi\r");
        a.wait(|a| pane_text(a).contains("echo hi\necho hi"));
        a.keys(b"\x02d");
        a.exited(0);
        a.wait(|a| a.text().contains("[detached (from session a)]"));
        assert!(w.cli(&["has", "-t", "a"]).status.success());
        let mut b = w.attach(&["attach", "-t", "a"]);
        b.wait(|a| pane_text(a).contains("echo hi"));
        b.master
            .resize(PtySize {
                rows: 12,
                cols: 60,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        b.wait(|_| {
            String::from_utf8_lossy(
                &w.cli(&["display", "-p", "-t", "a", "#{pane_width}x#{pane_height}"])
                    .stdout,
            )
            .trim()
                == "60x11"
        });
        assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
        b.exited(0);
    });
}
#[test]
fn large_input_is_drained_without_another_key() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; printf READY; head -c 12000 | wc -c; sleep 10",
        ]);
        a.wait(|a| pane_text(a).contains("READY"));
        a.keys(&vec![b'x'; 12000]);
        a.wait(|a| pane_text(a).contains("12000"));
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// While an attached client floods keys, a command is answered after a few
/// reads of the flood, not after all the client's socket held: the server
/// reads about 4 KB of a client's input a loop turn, as tmux reads a
/// terminal once per libevent callback (tty.c `tty_read_callback`). The
/// keys that reach the pane during one control command's round trip stay
/// well under the hundreds of KB a Linux socket holds, which one turn took
/// before: a command waited 1.8 s in a release build, 4-6 s in a debug
/// one. vtmux only: tmux handles keys several times faster, so its keys
/// per round trip say nothing of its latency (`scripts/bench.py key_flood`
/// compares the two).
#[test]
fn a_key_flood_leaves_commands_answered_between_its_reads() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let got = w.home.path().join("got");
    let pane = format!(
        "stty raw -echo; printf READY; exec cat >'{}'",
        got.display()
    );
    let mut a = w.attach(&["new", "-s", "a", "sh", "-c", &pane]);
    a.wait(|a| pane_text(a).contains("READY"));
    let size = || std::fs::metadata(&got).map_or(0, |m| m.len());
    let (typing, _) = typist(&mut a, 4096, Duration::ZERO);
    common::wait("the flood to reach the pane", || size() > 1 << 16);
    let mut control = w
        .command(&["-C", "attach", "-f", "no-output", "-t", "a"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = control.stdin.take().unwrap();
    let mut lines =
        std::io::BufRead::lines(std::io::BufReader::new(control.stdout.take().unwrap()));
    // The pane's byte count as each answer arrives.
    let mut sizes = Vec::new();
    for n in 0..11 {
        writeln!(stdin, "display -p r{n}").unwrap();
        let want = format!("r{n}");
        while lines.next().expect("the control client ended").unwrap() != want {}
        sizes.push(size());
    }
    typing.store(false, Ordering::Relaxed);
    let _ = control.kill();
    let _ = control.wait();
    let mut per_command: Vec<u64> = sizes.windows(2).map(|s| s[1] - s[0]).collect();
    per_command.sort_unstable();
    assert!(
        per_command[per_command.len() / 2] < 64 * 1024,
        "keys reaching the pane per command: {per_command:?}"
    );
}

#[test]
fn signal_exit_restores_terminal_modes() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for signal in [rustix::process::Signal::TERM, rustix::process::Signal::HUP] {
            let w = World::new(bin.clone());
            let mut a = w.attach(&["new", "-s", "a", "cat"]);
            a.wait(|a| a.text().contains("\x1b[?1049h"));
            // tmux's server writes the terminal itself, so the client may
            // not have had MSG_READY yet, and a signal before it exits 0
            // (client.c `client_signal` while `!client_attached`). A redraw
            // at a new size needs the client's MSG_RESIZE, which it sends
            // once attached (MSG_READY, or SIGWINCH after it).
            a.resize(40, 11);
            a.wait(|a| {
                let text = String::from_utf8(capture(&a.screen(), CaptureOpts::default())).unwrap();
                text.lines().nth(10).is_some_and(|row| row.contains("[a]"))
            });
            a.signal(signal);
            a.exited(1);
            a.wait(|a| a.text().contains("\x1b[?1049l"));
            assert!(w.cli(&["has", "-t", "a"]).status.success());
        }
    });
}

/// A SIGTERM or SIGHUP as the client attaches ends it as an attached one:
/// `[terminated]` or `[lost tty]`, status 1, never "server exited
/// unexpectedly", nor left attached, and with `MSG_EXITING`, so the server
/// takes it out of its session and the pane gets its focus-out (client.c
/// `client_signal`, server-client.c:2733-2739). A test hook puts it in
/// each order that once went wrong: once the attached client's handlers
/// are in place but before the pre-attach watcher is closed; and on
/// `Ready`, before those handlers (`-early`). vtmux only: the hook is its.
#[test]
#[cfg(debug_assertions)]
fn a_signal_as_the_client_attaches_ends_it_as_attached() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vtmux"));
    for (signal, says) in [
        ("TERM", "[terminated]"),
        ("HUP", "[lost tty]"),
        ("TERM-early", "[terminated]"),
        ("HUP-early", "[lost tty]"),
    ] {
        let w = World::new(bin.clone());
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{args:?}");
        ok(&["new", "-d", "-s", "a", "-x", "40", "-y", "10", "cat"]);
        ok(&["set", "-g", "focus-events", "on"]);
        ok(&["set", "-g", "@log", ""]);
        for hook in ["pane-focus-out", "client-detached"] {
            ok(&["set-hook", "-g", hook, "set -agF @log '|#{hook}'"]);
        }
        let mut a = w.attach_env(
            &["attach", "-t", "a"],
            40,
            10,
            &[("VTMUX_TEST_ATTACH_SIGNAL", signal)],
        );
        a.exited(1);
        let text = a.text();
        assert!(text.contains(says), "{signal}: {text:?}");
        assert!(!text.contains("unexpectedly"), "{signal}: {text:?}");
        assert!(w.cli(&["has", "-t", "a"]).status.success());
        let log = common::wait_for(
            "client-detached",
            || String::from_utf8_lossy(&w.cli(&["show", "-gv", "@log"]).stdout).into_owned(),
            |log| log.contains("client-detached"),
        );
        assert_eq!(
            log.trim_end(),
            "|pane-focus-out|client-detached",
            "{signal}"
        );
    }
}

/// A SIGTERM or SIGHUP that lands as `Ready` is read, before the client
/// is attached (the pre-attach watcher cut the connection first), ends it
/// as `client_signal` ends a client not attached: `proc_exit`, status 0,
/// nothing said (client.c `client_main` prints a reason only once
/// attached), the terminal untouched; the server loses it (one
/// client-detached, no focus-out). Before, it exited 1 with
/// `[terminated]` and sent no `MSG_EXITING`, which tmux never does.
/// vtmux only: the hook is its.
#[test]
#[cfg(debug_assertions)]
fn a_signal_as_ready_is_read_ends_it_as_not_attached() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vtmux"));
    for signal in ["TERM-cut", "HUP-cut"] {
        let w = World::new(bin.clone());
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{args:?}");
        ok(&["new", "-d", "-s", "a", "-x", "40", "-y", "10", "cat"]);
        ok(&["set", "-g", "focus-events", "on"]);
        ok(&["set", "-g", "@log", ""]);
        for hook in ["pane-focus-out", "client-detached"] {
            ok(&["set-hook", "-g", hook, "set -agF @log '|#{hook}'"]);
        }
        let mut a = w.attach_env(
            &["attach", "-t", "a"],
            40,
            10,
            &[("VTMUX_TEST_ATTACH_SIGNAL", signal)],
        );
        a.exited(0);
        let text = a.text();
        assert!(!text.contains('['), "{signal}: {text:?}");
        assert!(!text.contains("\x1b[?1049h"), "{signal}: {text:?}");
        let log = common::wait_for(
            "client-detached",
            || String::from_utf8_lossy(&w.cli(&["show", "-gv", "@log"]).stdout).into_owned(),
            |log| log.contains("client-detached"),
        );
        assert_eq!(log.trim_end(), "|client-detached", "{signal}");
    }
}

/// A terminal client whose tty goes away is dropped by the server itself
/// (tty.c:181-189 `tty_read_callback` -> `server_client_lost`): client-detached
/// fires, with no `window_update_focus` and so no pane-focus-out. Only
/// `MSG_EXITING` (C-b d, detach-client, SIGHUP) takes the focus away first.
/// The client exits 1 and says nothing: its `[lost tty]` can't reach the
/// terminal, and tmux's `printf` fails silently (client.c
/// `client_exit_message`), where a Rust `println!` panics.
#[test]
fn closing_the_tty_fires_no_focus_out() {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{Winsize, tcsetwinsize};
    use std::process::Stdio;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{args:?}");
        ok(&["new", "-d", "-s", "a", "-x", "40", "-y", "10", "cat"]);
        ok(&["set", "-g", "focus-events", "on"]);
        ok(&["set", "-g", "@log", ""]);
        for hook in ["pane-focus-in", "pane-focus-out", "client-detached"] {
            ok(&[
                "set-hook",
                "-g",
                hook,
                "set -agF @log '|#{hook}:#{hook_pane}'",
            ]);
        }
        // Close-on-exec matters: the client must not inherit the master, or
        // dropping ours below would not hang up its terminal. posix_openpt
        // has no O_CLOEXEC on macOS, so set it with fcntl.
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave_path = ptsname(&master, Vec::new()).unwrap();
        let slave = || {
            open(
                slave_path.as_c_str(),
                OFlags::RDWR | OFlags::NOCTTY,
                Mode::empty(),
            )
            .unwrap()
        };
        // macOS refuses TIOCSWINSZ on a master whose slave was never
        // opened (ENOTTY): open one first, then set the size.
        let (stdin, stdout) = (slave(), slave());
        tcsetwinsize(
            &master,
            Winsize {
                ws_row: 10,
                ws_col: 40,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let mut child = Command::new(&w.bin)
            .args(w.args())
            .args(["attach", "-t", "a"])
            .env_clear()
            .envs(w.env())
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = || {
            String::from_utf8_lossy(&w.cli(&["show", "-gv", "@log"]).stdout)
                .trim()
                .to_owned()
        };
        common::wait_for("the focus-in", log, |l| l.contains("pane-focus-in"));
        // The terminal goes away with the client still running.
        drop(master);
        let got = common::wait_for("the client-detached", log, |l| {
            l.contains("client-detached")
        });
        assert_eq!(got, "|pane-focus-in:%0|client-detached:%0");
        common::wait("the client to exit", || child.try_wait().unwrap().is_some());
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).as_ref()
            ),
            (Some(1), ""),
            "{}",
            w.bin.display()
        );
    });
}

#[test]
fn session_and_server_exit_messages() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(w.cli(&["kill-session", "-t", "a"]).status.success());
        a.exited(0);
        a.wait(|a| a.text().contains("[exited]"));
        let mut b = w.attach(&["new", "-s", "b", "cat"]);
        b.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(w.cli(&["kill-server"]).status.success());
        b.exited(1);
        b.wait(|a| a.text().contains("[server exited]"));
    });
}

/// Type into an attached client's terminal from a thread of its own until
/// the returned flag is cleared, `chunk` bytes then `pause` each time; the
/// counter is the bytes the terminal has taken. Once the client is gone
/// nobody reads the terminal, which fills up and blocks a write for good:
/// the typist is left behind, not joined.
fn typist(a: &mut Attached, chunk: usize, pause: Duration) -> (Arc<AtomicBool>, Arc<AtomicUsize>) {
    let typing = Arc::new(AtomicBool::new(true));
    let typed = Arc::new(AtomicUsize::new(0));
    let mut writer = std::mem::replace(&mut a.writer, Box::new(std::io::sink()));
    let (go, count) = (Arc::clone(&typing), Arc::clone(&typed));
    thread::spawn(move || {
        // A letter that is not in "[exited]": the terminal's echo of it
        // can land inside the message (below).
        let bytes = vec![b'q'; chunk];
        while go.load(Ordering::Relaxed) && writer.write_all(&bytes).is_ok() {
            count.fetch_add(chunk, Ordering::Relaxed);
            thread::sleep(pause);
        }
    });
    (typing, typed)
}

/// Keys that reach the server after `kill-session` and before its clients
/// are told to exit go nowhere (tmux has set `c->session` NULL,
/// server-fn.c `server_destroy_session`, and `server_client_handle_key`
/// ignores such a client): the client still gets the teardown and
/// `[exited]`.
#[test]
fn input_while_the_session_is_killed_still_tears_down() {
    par::each(&bins(), |bin| {
        for _ in 0..5 {
            let w = World::new(bin.clone());
            let mut a = w.attach(&[
                "new",
                "-s",
                "a",
                "sh",
                "-c",
                "stty raw -echo; exec cat >/dev/null",
            ]);
            a.wait(|a| a.text().contains("\x1b[?1049h"));
            let (typing, _) = typist(&mut a, 64, Duration::from_millis(1));
            thread::sleep(Duration::from_millis(100));
            assert!(w.cli(&["kill-session", "-t", "a"]).status.success());
            a.exited(0);
            typing.store(false, Ordering::Relaxed);
            let text = a.text();
            assert!(text.contains("[exited]"), "{text:?}");
            assert!(text.contains("\x1b[?1049l"), "{text:?}");
        }
    });
}

/// The server closes the socket once it has written Exit, so an Input the
/// client is sending then fails (EPIPE, ECONNRESET). The client still
/// reads the teardown and Exit already on the socket. A server of the
/// test's own stops reading, so the client blocks in a send, then writes
/// the teardown and Exit and closes. vtmux only: tmux's server reads the
/// terminal itself.
#[test]
fn input_failing_as_the_server_closes_still_tears_down() {
    use vtmux_core::protocol::{self, ClientMsg, ServerMsg};
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let path = w.sockets.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut cmd = CommandBuilder::new(&w.bin);
    cmd.args(["-S", path.to_str().unwrap(), "-f", "/dev/null", "attach"]);
    let mut a = w.spawn_attached(cmd, 40, 10, &[]);
    let (mut server, _) = listener.accept().unwrap();
    let hello = protocol::read_msg::<ClientMsg>(&mut server).unwrap();
    assert!(matches!(hello, Some(ClientMsg::Hello(_))), "{hello:?}");
    protocol::write_msg(&mut server, &ServerMsg::Ready).unwrap();
    protocol::write_msg(&mut server, &ServerMsg::Frame(b"\x1b[?1049hUP".to_vec())).unwrap();
    a.wait(|a| a.text().contains("UP"));
    // The server reads nothing more: once the socket is full the client
    // stops reading its terminal, and the typist stalls.
    let (typing, typed) = typist(&mut a, 4096, Duration::ZERO);
    let mut last = usize::MAX;
    while typed.load(Ordering::Relaxed) != last {
        last = typed.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
    }
    protocol::write_msg(&mut server, &ServerMsg::Frame(b"\x1b[?1049lDOWN".to_vec())).unwrap();
    protocol::write_msg(
        &mut server,
        &ServerMsg::Exit {
            code: 0,
            message: Some("exited".to_owned()),
            hup: false,
        },
    )
    .unwrap();
    drop(server);
    a.exited(0);
    typing.store(false, Ordering::Relaxed);
    let text = a.text();
    // Once the client restores the terminal, the typist's keys still queued
    // there are echoed, anywhere in the output, even inside the message, and
    // macOS rings BEL for each one past a full input queue (IMAXBEL): CI
    // check-macos on fc7ca978 showed "DOWNqq…\x07…[eqq…xited]". Leave out
    // the echo and check what the client wrote.
    let after = text.split_once("DOWN").map(|(_, rest)| {
        rest.chars()
            .filter(|&c| c != 'q' && c != '\x07')
            .collect::<String>()
    });
    assert!(
        after.is_some_and(|rest| rest.starts_with("[exited]")),
        "{text:?}"
    );
}

/// tmux buffers frames for a stalled terminal (bufferevents); the vtmux
/// client shares `O_NONBLOCK` between stdin and stdout and must not die on
/// EAGAIN.
#[test]
fn stalled_terminal_under_heavy_output_keeps_the_client() {
    for bin in bins() {
        let w = World::new(bin);
        let mut a = w.attach_sized(
            &[
                "new",
                "-s",
                "a",
                "-n",
                "w",
                "sh",
                "-c",
                "printf READY; read x; i=0; while [ $i -lt 400 ]; do printf '\\033[3%dm%d %060d\\n' $((i%8)) $i $i; i=$((i+1)); done; printf '\\033[0mDONE'; exec cat",
            ],
            80,
            24,
        );
        a.wait(|a| pane_text(a).contains("READY"));
        a.paused.store(true, Ordering::Relaxed);
        a.keys(b"\r");
        thread::sleep(Duration::from_secs(3));
        assert!(a.alive(), "client died while the terminal was stalled");
        a.paused.store(false, Ordering::Relaxed);
        a.wait_for(Duration::from_secs(30), |a| pane_text(a).contains("DONE"));
        assert!(a.alive());
        a.keys(b"\x02d");
        a.exited(0);
        a.wait(|a| a.text().contains("\x1b[?1049l"));
    }
}

/// proc.c `proc_set_signals`: SIGQUIT is ignored and SIGINT, SIGUSR1 and
/// SIGUSR2 are caught and ignored by an attached client (client.c
/// `client_signal`). The man page has users send SIGUSR1 to the server, and
/// `pkill -USR1 tmux` reaches its clients too.
#[test]
fn ignored_signals_leave_the_client_attached() {
    use rustix::process::Signal;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        for signal in [Signal::INT, Signal::QUIT, Signal::USR1, Signal::USR2] {
            a.signal(signal);
        }
        thread::sleep(Duration::from_millis(300));
        assert!(a.alive());
        a.keys(b"\x02d");
        a.exited(0);
        a.wait(|a| a.text().contains("[detached (from session a)]"));
    });
}

/// A world's teardown never waits on its server: one that is stopped (a
/// wedged server answers nothing) is killed by its pid, so the test's own
/// failure shows at once and the server does not outlive it.
#[test]
fn teardown_does_not_wait_for_a_stopped_server() {
    use rustix::process::{Signal, kill_process, test_kill_process};
    par::each(&bins(), |bin| {
        let w = World::new(bin.clone());
        assert!(w.cli(&["new", "-d", "-s", "a"]).status.success());
        let out = w.cli(&["display", "-p", "#{pid}"]);
        let pid = common::parse_pid(&String::from_utf8_lossy(&out.stdout)).expect("server pid");
        kill_process(pid, Signal::STOP).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let teardown = thread::spawn(move || {
            drop(w);
            let _ = done.send(());
        });
        let in_time = finished.recv_timeout(Duration::from_secs(20)).is_ok();
        if !in_time {
            // Let a teardown that waits finish, so the test can fail.
            let _ = kill_process(pid, Signal::CONT);
        }
        teardown.join().unwrap();
        assert!(in_time, "teardown waited for a stopped server");
        common::wait("the stopped server to be killed", || {
            test_kill_process(pid).is_err()
        });
    });
}

/// The pid of the one client attached to `w`'s server.
fn client_pid(w: &World) -> rustix::process::Pid {
    let out = w.cli(&["lsc", "-F", "#{client_pid}"]);
    common::parse_pid(&String::from_utf8_lossy(&out.stdout)).expect("one client")
}

/// `attach -t a` started by a job-control shell (`set -m`), in a process
/// group of its own, in the background when `background`: a group that is
/// not orphaned, where a stop signal stops. The harness's own client leads
/// its session, an orphaned group, where the kernel discards them.
fn attach_under_job_control(w: &World, background: bool) -> Attached {
    let mut cmd = CommandBuilder::new("sh");
    // Not the script's last command: a shell may exec that in its place,
    // and the client would lead the session again.
    let script = if background {
        r#"set -m; "$0" -L "$1" -f /dev/null attach -t a & wait; s=$?; exit $s"#
    } else {
        r#"set -m; "$0" -L "$1" -f /dev/null attach -t a; s=$?; exit $s"#
    };
    cmd.args(["-c", script, w.bin.to_str().unwrap(), &w.label]);
    w.spawn_attached(cmd, 40, 10, &[])
}

/// proc.c `proc_set_signals`: an attached client ignores SIGTSTP from
/// outside (`kill -TSTP`, `pkill -TSTP`); only `suspend-client` stops it
/// (client.c:788-795 sets `SIG_DFL` for that stop alone).
#[test]
fn sigtstp_from_outside_leaves_the_client_running() {
    par::each(&bins(), |bin| {
        let w = World::new(bin.clone());
        assert!(w.cli(&["new", "-d", "-s", "a", "cat"]).status.success());
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let mut a = attach_under_job_control(&w, false);
        a.wait(|a| a.text().contains("[a]"));
        let pid = client_pid(&w);
        rustix::process::kill_process(pid, rustix::process::Signal::TSTP).unwrap();
        thread::sleep(Duration::from_millis(300));
        a.keys(b"typed\r");
        a.wait(|_| pane_line(&w).contains("typed"));
        assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
        a.exited(0);
    });
}

/// proc.c `proc_set_signals` ignores SIGTTIN and SIGTTOU: an attach run in
/// the background draws, where the default SIGTTOU would stop it at its
/// first `tcsetattr`. What is typed meanwhile is the foreground's: vtmux's
/// client can't read it (EIO) and leaves it, where tmux's server, outside
/// the session, reads it for the pane (D-071).
#[test]
fn a_background_attach_draws() {
    par::each(&bins(), |bin| {
        let w = World::new(bin.clone());
        assert!(w.cli(&["new", "-d", "-s", "a", "cat"]).status.success());
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let mut a = attach_under_job_control(&w, true);
        a.wait(|a| a.text().contains("[a]"));
        a.keys(b"typed");
        thread::sleep(Duration::from_millis(300));
        assert!(a.alive(), "{:?}", a.text());
        assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
        a.exited(0);
        a.wait(|a| a.text().contains("[detached (from session a)]"));
    });
}

fn pane_line(w: &World) -> String {
    String::from_utf8_lossy(&w.cli(&["capture-pane", "-p", "-t", "a"]).stdout)
        .trim()
        .to_owned()
}

/// input.c `input_add_request` / `input_request_reply`: a palette entry
/// nobody set, and the clipboard under `get-clipboard request` or `both`,
/// are asked of the attached terminal (OSC 4 always with ST, OSC 52 through
/// `Ms`), and its reply goes to the pane, ended as the query was; `both`
/// also keeps it as a paste buffer, `request` does not.
#[test]
fn pane_requests_reach_the_terminal_and_back() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let out = w.home.path().join("out");
        let a = &mut w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        let query = |a: &mut Attached,
                     w: &World,
                     setup: &str,
                     q: &str,
                     needle: &[u8],
                     reply: &[u8]| {
            let _ = std::fs::remove_file(&out);
            let seen = a.text().len();
            let script = format!(
                "stty raw -echo min 0 time 20; printf '{q}'; dd bs=1 count=64 2>/dev/null | cat -v > {}; exec cat",
                out.display()
            );
            for args in setup.split(';').filter(|c| !c.is_empty()) {
                let args: Vec<&str> = args.split(' ').collect();
                assert!(w.cli(&args).status.success());
            }
            assert!(
                w.cli(&["respawn-pane", "-k", "-t", "a", &script])
                    .status
                    .success()
            );
            let needle = String::from_utf8_lossy(needle).into_owned();
            a.wait_labelled(&format!("{} {needle:?}", bin.display()), HANG, |a| {
                a.text()[seen..].contains(&needle)
            });
            a.keys(reply);
            // `dd` ends 2 s after the reply's last byte; every reply ends
            // with BEL or ST.
            common::wait_for(
                "the pane's copy of the reply",
                || std::fs::read_to_string(&out).unwrap_or_default(),
                |got| got.ends_with("^G") || got.ends_with("^[\\"),
            )
        };
        assert_eq!(
            query(
                a,
                &w,
                "",
                r"\033]4;99;?\007",
                b"\x1b]4;99;?\x1b\\",
                b"\x1b]4;99;rgb:0101/0202/0303\x1b\\"
            ),
            "^[]4;99;rgb:0101/0202/0303^G",
            "{}",
            bin.display()
        );
        assert_eq!(
            query(
                a,
                &w,
                "set -s set-clipboard on;set -s get-clipboard request",
                r"\033]52;c;?\033\\",
                b"\x1b]52;;?\x07",
                b"\x1b]52;c;UmVxdWVzdA==\x1b\\"
            ),
            r"^[]52;c;UmVxdWVzdA==^[\",
            "{}",
            bin.display()
        );
        let buffers = |w: &World| {
            String::from_utf8_lossy(&w.cli(&["list-buffers", "-F", "#{buffer_sample}"]).stdout)
                .into_owned()
        };
        assert_eq!(buffers(&w), "", "{}", bin.display());
        assert_eq!(
            query(
                a,
                &w,
                "set -s get-clipboard both",
                r"\033]52;c;?\007",
                b"\x1b]52;;?\x07",
                b"\x1b]52;c;Qm90aA==\x07"
            ),
            "^[]52;c;Qm90aA==^G",
            "{}",
            bin.display()
        );
        assert_eq!(buffers(&w), "Both\n", "{}", bin.display());
    });
}

/// tty-keys.c:990-1012: while terminal queries are outstanding a partial
/// sequence waits at least 500ms, so a reply split over a slow link is
/// still swallowed. DECRPM goes last: it ends vtmux's query window.
#[test]
fn split_terminal_replies_are_swallowed() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        // The pane signals once `stty raw` has run: a `|` typed earlier sits
        // in the cooked line and is echoed and then read by `cat`, twice.
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "sh",
            "-c",
            "stty raw -echo; printf R; exec cat -v",
        ]);
        // The last startup query (OSC 11) is out: replies are now expected.
        a.wait(|a| a.text().contains("\x1b]11;?\x1b\\"));
        a.wait(|_| pane_line(&w) == "R");
        for reply in [
            &b"\x1b[?62;4c"[..],
            b"\x1b]11;rgb:0000/0000/0000\x1b\\",
            b"\x1b[?2026;2$y",
        ] {
            a.keys(&reply[..4]);
            thread::sleep(Duration::from_millis(50));
            a.keys(&reply[4..]);
            a.keys(b"|");
        }
        a.wait(|_| pane_line(&w) == "R|||");
    });
}

/// tty-keys.c:118-131 and input-keys.c:658-671: Escape before an arrow is
/// Escape plus the arrow for the pane's cursor mode, not xterm M-Up.
#[test]
fn escape_escape_arrow_is_escape_then_arrow() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (pre, want) in [("", "^[^[[A|"), ("printf '\\033[?1h'; ", "^[^[OA|")] {
            let w = World::new(bin.clone());
            let mut a = w.attach(&[
                "new",
                "-s",
                "a",
                "sh",
                "-c",
                &format!("{pre}stty raw -echo; exec cat -v"),
            ]);
            a.wait(|a| a.text().contains("\x1b[?1049h"));
            thread::sleep(Duration::from_millis(200));
            a.keys(b"\x1b\x1b[A|");
            a.wait(|_| pane_line(&w) == want);
        }
    });
}

/// A server busy past `escape-time` after reading an ESC reads the `x`
/// typed meanwhile before its key timer fires: libevent runs the read
/// callbacks a wait returns before the timers it finds expired, and
/// `tty_keys_next` takes the ESC and `x` in its buffer as M-x whether or
/// not the timer is out (tty-keys.c: only a partial key looks at it).
/// vtmux decoded the ESC alone first, as Escape then `x` (and on macOS,
/// where kqueue woken past its timeout reports no readable socket, its
/// key timer fired before the read). F6, read with
/// the ESC, runs first; F7 marks the end. tmux is held by a binding's
/// `save-buffer` to a FIFO (an attached client's file is opened by the
/// server, file.c `file_write`), which blocks it until the test opens the
/// other end; vtmux opens it `O_NONBLOCK` (so a FIFO can't stall it), so
/// it is stopped instead (tmux can't be: its SIGCONT handler breaks the
/// wait with `EINTR`, and libevent then runs the timers with no read).
#[test]
fn an_escape_and_a_key_read_late_are_meta_the_key() {
    /// Lets the server go on: opens the FIFO's read end (tmux), or
    /// continues the stopped process (vtmux).
    enum Release {
        Fifo(PathBuf),
        Stopped(rustix::process::Pid),
    }
    impl Drop for Release {
        fn drop(&mut self) {
            use std::os::unix::fs::OpenOptionsExt;
            match self {
                Self::Fifo(path) => {
                    let nonblock = i32::try_from(rustix::fs::OFlags::NONBLOCK.bits()).unwrap();
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(nonblock)
                        .open(path)
                    {
                        let _ = f.read_to_end(&mut Vec::new());
                    }
                }
                Self::Stopped(pid) => {
                    let _ = rustix::process::kill_process(*pid, rustix::process::Signal::CONT);
                }
            }
        }
    }
    let vtmux = PathBuf::from(env!("CARGO_BIN_EXE_vtmux"));
    par::each(&bins(), |bin| {
        let w = World::new(bin.clone());
        let fifo = w.home.path().join("fifo");
        // The utility, as cli.rs makes its FIFOs: rustix has no `mkfifoat`
        // on Apple targets.
        let made = Command::new(common::program("mkfifo"))
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo {}", fifo.display());
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{args:?}");
        ok(&["new", "-d", "-s", "a", "-x", "40", "-y", "10", "cat"]);
        ok(&["set", "-s", "escape-time", "1000"]);
        ok(&["set", "-g", "@log", ""]);
        ok(&["setb", "held"]);
        ok(&[
            "bind",
            "-n",
            "F5",
            "save-buffer",
            &fifo.display().to_string(),
        ]);
        for (key, says) in [
            ("F6", "F6,"),
            ("Escape", "ESC,"),
            ("x", "x,"),
            ("M-x", "MX,"),
            ("F7", "end"),
        ] {
            ok(&["bind", "-n", key, "set", "-ga", "@log", says]);
        }
        let log = || String::from_utf8_lossy(&w.cli(&["show", "-gv", "@log"]).stdout).into_owned();
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|_| w.cli(&["lsc"]).stdout.len() > 1);
        let held = if *bin == vtmux {
            let pid =
                String::from_utf8_lossy(&w.cli(&["display", "-p", "#{pid}"]).stdout).into_owned();
            let pid = common::parse_pid(&pid).unwrap();
            a.keys(b"\x1b[17~\x1b");
            common::wait_for("F6", log, |l| l.trim_end() == "F6,");
            rustix::process::kill_process(pid, rustix::process::Signal::STOP).unwrap();
            Release::Stopped(pid)
        } else {
            a.keys(b"\x1b[17~\x1b[15~\x1b");
            Release::Fifo(fifo.clone())
        };
        // The ESC's 1 s is out while the server is held, then `x`, given
        // time to reach the server's socket.
        thread::sleep(Duration::from_millis(1500));
        a.keys(b"x");
        thread::sleep(Duration::from_millis(500));
        drop(held);
        a.keys(b"\x1b[18~");
        let got = common::wait_for("the end mark", log, |l| l.trim_end().ends_with("end"));
        assert_eq!(got.trim_end(), "F6,MX,end", "{}", bin.display());
    });
}

/// D-020 (not copied from tmux): `send-keys -K` keys reach the pane. tmux
/// 3.8 leaves `KEYC_SENT` on them (cmd-send-keys.c:79) and `input_key` then
/// drops most (mode 1 drops even `a`); vtmux encodes them as for a typed key
/// (the `send_keys_in_each_key_mode_and_format` unit test pins that table
/// against tmux). Standard mode, modifyOtherKeys 1 and 2, default
/// `extended-keys-format`. vtmux only: the reference gives `||||||` there.
#[test]
fn send_keys_k_delivers_keys_to_the_pane() {
    const KEYS: [&str; 7] = ["C-F3", "BTab", "Escape", "F3", "C-Up", "a", "Tab"];
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vtmux"));
    for (mode, want_mode, want) in [
        ("", "VT10x", "\x1b[1;5R|\x1b[Z|\x1b|\x1bOR|\x1b[1;5A|a|\t"),
        (
            r"\033[>4;1m",
            "Ext 1",
            "\x1b[1;5R|\x1b[Z|\x1b|\x1bOR|\x1b[1;5A|a|\t",
        ),
        (
            r"\033[>4;2m",
            "Ext 2",
            "\x1b[1;5R|\x1b[27;2;9~|\x1b|\x1bOR|\x1b[1;5A|a|\t",
        ),
    ] {
        let w = World::new(bin.clone());
        let out = w.home.path().join("out");
        let script = format!(
            "stty raw -echo; printf '{mode}'; printf R; exec cat > {}",
            out.display()
        );
        let a = w.attach(&[
            "new",
            "-s",
            "a",
            "sh",
            "-c",
            &script,
            ";",
            "set",
            "-g",
            "extended-keys",
            "on",
        ]);
        // The pane's own text: the status line may hold an `R` (host name).
        a.wait(|_| pane_line(&w) == "R");
        a.wait(|_| {
            let shown = w.cli(&["display", "-p", "-t", "a", "#{pane_key_mode}"]);
            String::from_utf8_lossy(&shown.stdout).trim() == want_mode
        });
        let client = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_name}"]).stdout)
            .trim()
            .to_owned();
        let written = || std::fs::metadata(&out).map_or(0, |m| m.len());
        for key in KEYS {
            let before = written();
            assert!(
                w.cli(&["send-keys", "-K", "-c", &client, key])
                    .status
                    .success()
            );
            // The key is handled as a queue item after the command: the
            // mark goes once the key is in the pane, not before.
            common::wait_for(key, written, |&n| n > before);
            assert!(
                w.cli(&["send-keys", "-t", "a", "-H", "7c"])
                    .status
                    .success()
            );
        }
        assert!(
            w.cli(&["send-keys", "-t", "a", "-H", "2e"])
                .status
                .success()
        );
        let bytes = common::wait_for(
            want_mode,
            || std::fs::read(&out).unwrap_or_default(),
            |b| b.ends_with(b"."),
        );
        let keys: Vec<u8> = bytes[..bytes.len() - 1].to_vec();
        // Each key is followed by the `|` mark, so the last one is too.
        let got = String::from_utf8_lossy(&keys);
        assert_eq!(got, format!("{want}|"), "{want_mode}");
    }
}

/// server-client.c:1503-1504, 1699-1704: inside a bracketed paste every key
/// goes to the pane as the bytes the terminal sent (`window_pane_paste`),
/// not encoded again: a byte that starts no UTF-8 and an arrow in
/// application cursor mode arrive as typed. The markers go only to a pane
/// that asked for them, and a pane in a mode gets nothing
/// (window.c:2055-2056): the pasted `q` leaves copy mode alone. Against
/// tmux 3.8.
#[test]
fn pasted_bytes_reach_the_pane_as_sent() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let out = w.home.path().join("out");
        let script = format!(
            "printf '\\033[?1h'; stty raw -echo; printf R; exec cat > {}",
            out.display()
        );
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", &script]);
        a.wait(|_| pane_line(&w) == "R");
        let read_until = |end: &[u8]| {
            common::wait_for(
                &bin.display().to_string(),
                || std::fs::read(&out).unwrap_or_default(),
                |b| b.ends_with(end),
            )
        };
        a.keys(b"\x1b[200~a\xe6b\xf0\x9f\x98\x80c\x1b[A\x1b[201~.");
        let got = read_until(b".");
        assert_eq!(got, b"a\xe6b\xf0\x9f\x98\x80c\x1b[A.", "{}", bin.display());
        assert!(w.cli(&["copy-mode", "-t", "a"]).status.success());
        a.keys(b"\x1b[200~q\x1b[201~q,");
        let got = read_until(b",");
        assert_eq!(got, b"a\xe6b\xf0\x9f\x98\x80c\x1b[A.,", "{}", bin.display());
    });
}

/// A session keeps the control characters of the terminal that made it
/// (cmd-new-session.c:191-202, `s->tio`) and every pane of it starts with
/// them (spawn.c:526-527), but for VERASE, which is the `backspace` key
/// when that is below 0x7f, else `^?` (spawn.c:528-532).
#[test]
fn panes_take_the_session_terminal_control_characters() {
    par::each(&bins(), |bin| {
        let w = World::new(bin.clone());
        let dir = w.home.path();
        let stty = |name: &str| {
            format!(
                "stty -a > {}/{name}.tmp && mv {}/{name}.tmp {}/{name}; exec cat",
                dir.display(),
                dir.display(),
                dir.display()
            )
        };
        let mut cmd = CommandBuilder::new("sh");
        cmd.args([
            "-c",
            r#"stty intr '^X' werase '^B' erase '^H'; exec "$0" -L "$1" -f /dev/null new -s a sh -c "$2""#,
            w.bin.to_str().unwrap(),
            &w.label,
            &stty("first"),
        ]);
        let mut a = w.spawn_attached(cmd, 40, 10, &[]);
        let read = |name: &str| {
            let path = dir.join(name);
            common::wait(name, || path.exists());
            std::fs::read_to_string(path).unwrap()
        };
        let first = read("first");
        assert!(first.contains("intr = ^X"), "{first}");
        assert!(first.contains("werase = ^B"), "{first}");
        assert!(first.contains("erase = ^?"), "{first}");
        assert!(w.cli(&["set", "-s", "backspace", "Tab"]).status.success());
        assert!(
            w.cli(&["neww", "-d", "sh", "-c", &stty("second")])
                .status
                .success()
        );
        let second = read("second");
        assert!(second.contains("intr = ^X"), "{second}");
        assert!(second.contains("erase = ^I"), "{second}");
        assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
        a.exited(0);
    });
}

/// A typed `M-BSpace` (CSI-u or xterm-modified, so `KEYC_IMPLIED_META`) with
/// a named-key `backspace` option: input-keys.c:612 keeps the typed key's
/// flags, so Meta is not an Escape before the option's key, and a keypad
/// key or `BTab` (no Meta rows, not looked up again without Meta) sends
/// nothing (input-keys.c:655-656, 681-685). An Escape before a plain DEL
/// is (no implied Meta). Raw bytes through an attached client, in every
/// key mode and format, against tmux 3.8.
#[test]
fn typed_meta_bspace_follows_the_backspace_option() {
    const INPUTS: [&[u8]; 12] = [
        b"\x7f",
        b"\x1b\x7f",
        b"\x1b[127;3u",
        b"\x1b[127;4u",
        b"\x1b[127;7u",
        b"\x1b[127;8u",
        b"\x1b[127;5u",
        b"\x1b[27;3;127~",
        b"\x1b[27;4;127~",
        b"\x1b[27;7;127~",
        b"\x1b[27;8;127~",
        b"\x1b[27;2;127~",
    ];
    let mut runs = Vec::new();
    for bin in bins() {
        for option in ["C-h", "Up", "F1", "Home", "KP1", "BTab"] {
            for mode in ["", r"\033[>4;1m", r"\033[>4;2m"] {
                for format in ["csi-u", "xterm"] {
                    runs.push((bin.clone(), option, mode, format));
                }
            }
        }
    }
    // 72 worlds of about a second each, mostly the gaps between keys.
    let rows = par::map(&runs, 8, |(bin, option, mode, format)| {
        let w = World::new(bin.clone());
        let out = w.home.path().join("out");
        let script = format!(
            "stty raw -echo; printf '{mode}'; printf R; exec cat > {}",
            out.display()
        );
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "sh",
            "-c",
            &script,
            ";",
            "set",
            "-g",
            "extended-keys",
            "on",
            ";",
            "set",
            "-g",
            "extended-keys-format",
            format,
            ";",
            "set",
            "-g",
            "backspace",
            option,
        ]);
        // The pane's own text: the status line may hold an `R`.
        a.wait(|_| pane_line(&w) == "R");
        let want_mode = match *mode {
            "" => "VT10x",
            r"\033[>4;1m" => "Ext 1",
            _ => "Ext 2",
        };
        a.wait(|_| {
            let shown = w.cli(&["display", "-p", "-t", "a", "#{pane_key_mode}"]);
            String::from_utf8_lossy(&shown.stdout).trim() == want_mode
        });
        thread::sleep(Duration::from_millis(100));
        for input in INPUTS {
            a.keys(input);
            // Apart, so an Escape is not read as a prefix.
            thread::sleep(Duration::from_millis(60));
            a.keys(b"|");
            thread::sleep(Duration::from_millis(30));
        }
        a.keys(b".");
        let bytes = common::wait_for(
            &format!("{option} {want_mode} {format}"),
            || std::fs::read(&out).unwrap_or_default(),
            |b| b.ends_with(b"."),
        );
        format!(
            "{option} {want_mode} {format}: {}",
            String::from_utf8_lossy(&bytes).escape_debug()
        )
    });
    let (vtmux, reference) = rows.split_at(rows.len() / 2);
    assert_eq!(vtmux, reference, "vtmux (left) against tmux 3.8 (right)");
}

/// An endless flood at 80x24, started after READY + Enter.
const FLOOD: &str = "printf READY; read x; i=0; while :; do printf '\\033[3%dm%d %060d\\n' $((i%8)) $i $i; i=$((i+1)); done";

fn flood(w: &World) -> Attached {
    let mut a = w.attach_sized(&["new", "-s", "a", "sh", "-c", FLOOD], 80, 24);
    a.wait(|a| pane_text(a).contains("READY"));
    a.paused.store(true, Ordering::Relaxed);
    a.keys(b"\r");
    a
}

fn rss_kb(w: &World) -> u64 {
    let pid = String::from_utf8(w.cli(&["display", "-p", "#{pid}"]).stdout).unwrap();
    let out = Command::new(common::program("ps"))
        .args(["-o", "rss=", "-p", pid.trim()])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// tty.c `tty_block_maybe`: a client that stops draining while a pane
/// floods must not grow the server without bound (reviewer-28 mem.py: the
/// reference stays at 68 MB, unblocked vtmux passed 1 GB in 30 s).
#[test]
fn stalled_terminal_keeps_server_memory_bounded() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut a = flood(&w);
    for _ in 0..6 {
        thread::sleep(Duration::from_secs(5));
        let rss = rss_kb(&w);
        assert!(rss < 100 * 1024, "server RSS {rss} kB while stalled");
    }
    assert!(a.alive());
    a.paused.store(false, Ordering::Relaxed);
    a.keys(b"\x02d");
    a.exited(0);
}

/// tty.c `tty_cmd_rawstring` / `tty_block_maybe`: passthrough goes into the
/// client's output like any other, so a client that stops reading blocks and
/// the rest is dropped (`tty_add`). A redraw deferred while the client has a
/// frame unwritten must not hold the payloads back in the server, where
/// they grew without bound (reviewer stall3.py: 9 -> 157 MB in 8 s). Three
/// full screens of text first (~36 KB of frames, more than the PTY buffer
/// takes, less than the 113 KB block threshold) leave one frame unwritten.
#[test]
fn stalled_terminal_bounds_passthrough() {
    let payload = format!("\\033Ptmux;\\033\\033]0;{}\\007\\033\\\\", "x".repeat(200));
    let script = format!(
        "printf READY; read x; for r in 1 2 3; do i=0; while [ $i -lt 59 ]; do printf '%0200d\\n' $((r*100+i)); i=$((i+1)); done; sleep 0.2; done; while :; do printf '{payload}'; done"
    );
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut a = w.attach_sized(&["new", "-s", "a", "sh", "-c", &script], 240, 59);
    a.wait(|a| pane_text(a).contains("READY"));
    assert!(
        w.cli(&["set", "-g", "allow-passthrough", "all"])
            .status
            .success()
    );
    a.paused.store(true, Ordering::Relaxed);
    a.keys(b"\r");
    for _ in 0..4 {
        thread::sleep(Duration::from_secs(3));
        let rss = rss_kb(&w);
        assert!(rss < 100 * 1024, "server RSS {rss} kB while stalled");
    }
    assert!(a.alive());
    a.paused.store(false, Ordering::Relaxed);
    a.wait(|a| a.text().contains("\x1b]0;xxxx"));
    a.keys(b"\x02d");
    a.exited(0);
}

/// After a stall, detach is not queued behind stale frames: the client
/// exits promptly and drains about one terminal's worth, not the backlog
/// (reviewer-28 lag.py: reference 0.1 s / 16 KB; unblocked vtmux 15 s / 330 MB).
/// A loaded host can stall any detach past the limit: a run over it is
/// tried again, and only every try over it fails.
#[test]
fn detach_after_stall_is_not_behind_a_backlog() {
    for bin in bins() {
        let mut tries = Vec::new();
        for _ in 0..3 {
            let w = World::new(bin.clone());
            let mut a = flood(&w);
            thread::sleep(Duration::from_secs(10));
            let before = a.bytes.lock().unwrap().len();
            a.paused.store(false, Ordering::Relaxed);
            let start = Instant::now();
            a.keys(b"\x02d");
            a.reaped();
            let took = start.elapsed();
            a.exited(0);
            let drained = a.bytes.lock().unwrap().len() - before;
            assert!(drained < 8 << 20, "drained {drained} bytes after detach");
            tries.push(took);
            if took < Duration::from_secs(1) {
                break;
            }
        }
        assert!(
            tries.iter().any(|&t| t < Duration::from_secs(1)),
            "detach took {tries:?}"
        );
    }
}

/// A terminal that drains slowly but never stops (an SSH link) must not
/// queue key echoes and detach behind the buffers in front of it: the
/// client acknowledges frames once written, so the server blocks on what
/// the terminal has not taken (reviewer-29 slow.py: reference exits within
/// 0.7 s; vtmux counting only its own outbuf took 5.9 s / 12.4 s / 39.1 s).
#[test]
fn slow_terminal_detaches_promptly() {
    for bin in bins() {
        for rate in [500_000, 100_000, 30_000] {
            // The reference takes under 0.1 s (tty_close frees what the
            // terminal has not taken); 3 s leaves room for a loaded CI
            // runner, and a run over it is tried again: only every try
            // over it fails. The bug this pins took 5.9 s and more.
            let mut tries = Vec::new();
            for _ in 0..3 {
                let w = World::new(bin.clone());
                let mut a = w.attach_sized(&["new", "-s", "a", "sh", "-c", FLOOD], 80, 24);
                a.wait(|a| pane_text(a).contains("READY"));
                a.rate.store(rate, Ordering::Relaxed);
                a.keys(b"\r");
                thread::sleep(Duration::from_secs(5));
                assert!(a.alive());
                let start = Instant::now();
                a.keys(b"\x02d");
                a.reaped();
                let took = start.elapsed();
                a.exited(0);
                tries.push(took);
                if took < Duration::from_secs(3) {
                    break;
                }
            }
            assert!(
                tries.iter().any(|&t| t < Duration::from_secs(3)),
                "{}: detach at {rate} B/s took {tries:?}",
                bin.display()
            );
        }
    }
}

/// After a flood seen through a slow terminal stops, the blocked client
/// gets a full redraw: its screen shows what the pane shows, as with the
/// reference (tty.c `tty_block_maybe` redraws after the queue drains).
#[test]
fn slow_terminal_screen_is_correct_after_the_flood() {
    let flood = "printf READY; read x; i=0; while [ $i -lt 3000 ]; do printf '\\033[3%dm%d %060d\\n' $((i%8)) $i $i; i=$((i+1)); done; printf '\\033[0mDONE'; exec cat";
    let mut screens = Vec::new();
    for bin in bins() {
        let w = World::new(bin);
        let mut a = w.attach_sized(&["new", "-s", "a", "sh", "-c", flood], 80, 24);
        a.wait(|a| pane_text(a).contains("READY"));
        a.rate.store(100_000, Ordering::Relaxed);
        a.keys(b"\r");
        a.wait_for(Duration::from_secs(60), |a| pane_text(a).contains("DONE"));
        let observer = pane_line(&w);
        // Rows above the status line; the client is not left behind.
        let rows = |a: &Attached| -> String {
            let text = pane_text(a);
            let rows: Vec<&str> = text.lines().take(23).collect();
            rows.join("\n").trim().to_owned()
        };
        a.wait(|a| rows(a) == observer);
        screens.push(rows(&a));
        a.keys(b"\x02d");
        a.exited(0);
    }
    assert_eq!(
        screens[0], screens[1],
        "vtmux screen differs from reference"
    );
}

/// cmd-select-layout.c:146: a layout string of another size ends in
/// `recalculate_sizes`, so an attached window is fitted back to the client
/// (80x24 less the status line) and the panes' PTYs follow (reviewer-15
/// attach.py).
#[test]
fn select_layout_string_is_fitted_to_the_client() {
    const V2: &str = r#"{"V":2,"L":{"t":"h","w":100,"h":30,"x":0,"y":0,"c":[{"t":"p","w":50,"h":30,"x":0,"y":0,"i":0},{"t":"p","w":49,"h":30,"x":51,"y":0,"i":1}]}}"#;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let a = w.attach_sized(&["new", "-s", "a", "-n", "w", "sh"], 80, 24);
        a.wait(|a| pane_text(a).contains('$'));
        assert!(
            w.cli(&["splitw", "-d", "-h", "-t", "a", "sh"])
                .status
                .success()
        );
        let size = |f: &str| {
            String::from_utf8_lossy(&w.cli(&["display", "-p", "-t", "a", f]).stdout)
                .trim()
                .to_owned()
        };
        a.wait(|_| size("#{window_width}x#{window_height}") == "80x23");
        let out = w.cli(&["selectl", "-t", "a", V2]);
        assert!(out.status.success(), "{out:?}");
        a.wait(|_| size("#{window_width}x#{window_height}") == "80x23");
        let panes = String::from_utf8_lossy(
            &w.cli(&["lsp", "-t", "a", "-F", "#{pane_width}x#{pane_height}"])
                .stdout,
        )
        .into_owned();
        assert_eq!(panes, "40x23\n39x23\n");
        for (pane, want) in [("a:0.0", "23 40"), ("a:0.1", "23 39")] {
            assert!(
                w.cli(&["send-keys", "-t", pane, "stty size", "Enter"])
                    .status
                    .success()
            );
            a.wait(|_| {
                String::from_utf8_lossy(&w.cli(&["capture-pane", "-p", "-t", pane]).stdout)
                    .lines()
                    .any(|l| l.trim() == want)
            });
        }
    });
}

/// resize.c:410-421 and server-client.c:1953-1970: select-layout on a
/// background window only marks its new size (`WINDOW_RESIZE`); the window
/// keeps the layout string's size until select-window makes it current
/// (reviewer-17 attach3.py).
#[test]
fn select_layout_on_a_background_window_waits_until_selected() {
    const V2: &str = r#"{"V":2,"L":{"t":"h","w":100,"h":30,"x":0,"y":0,"c":[{"t":"p","w":50,"h":30,"x":0,"y":0,"i":0},{"t":"p","w":49,"h":30,"x":51,"y":0,"i":1}]}}"#;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let a = w.attach_sized(&["new", "-s", "a", "-n", "w", "cat"], 80, 24);
        let size = |t: &str| {
            String::from_utf8_lossy(
                &w.cli(&["display", "-p", "-t", t, "#{window_width}x#{window_height}"])
                    .stdout,
            )
            .trim()
            .to_owned()
        };
        a.wait(|_| size("a:0") == "80x23");
        for args in [
            &["neww", "-d", "-t", "a:1", "cat"][..],
            &["splitw", "-d", "-h", "-t", "a:1", "cat"],
            &["selectl", "-t", "a:1", V2],
        ] {
            let out = w.cli(args);
            assert!(out.status.success(), "{args:?}: {out:?}");
        }
        thread::sleep(Duration::from_millis(300));
        assert_eq!(size("a:1"), "100x30");
        assert!(w.cli(&["selectw", "-t", "a:1"]).status.success());
        a.wait(|_| size("a:1") == "80x23");
        let panes = String::from_utf8_lossy(
            &w.cli(&["lsp", "-t", "a:1", "-F", "#{pane_width}x#{pane_height}"])
                .stdout,
        )
        .into_owned();
        assert_eq!(panes, "40x23\n39x23\n");
    });
}

/// `update-environment` from the option, applied when a client attaches
/// (cmd-attach-session.c:135,159): matches are copied (fnmatch), a name that
/// matches nothing is marked removed, `-E` leaves the session alone, and
/// list-clients sees the attached client.
#[test]
fn update_environment_on_attach() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let show = |args: &[&str]| {
            let mut a = vec!["showenv", "-t", "main"];
            a.extend_from_slice(args);
            let o = w.cli(&a);
            String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned()
        };
        assert!(w.cli(&["new", "-d", "-s", "main", "cat"]).status.success());
        assert!(
            w.cli(&["set", "-g", "update-environment", "MYVAR ABSENTVAR TEST_*"])
                .status
                .success()
        );
        w.cli(&["setenv", "-t", "main", "MYVAR", "oldvalue"]);
        w.cli(&["setenv", "-t", "main", "ABSENTVAR", "pre-existing"]);
        let mut a = w.attach_env(
            &["attach", "-t", "main"],
            40,
            10,
            &[
                ("MYVAR", "fromclient"),
                ("TEST_GLOB", "globval"),
                ("OTHER", "nope"),
            ],
        );
        a.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
        assert_eq!(show(&["MYVAR"]), "MYVAR=fromclient\n");
        assert_eq!(show(&["TEST_GLOB"]), "TEST_GLOB=globval\n");
        assert_eq!(show(&["ABSENTVAR"]), "-ABSENTVAR\n");
        assert_eq!(show(&["OTHER"]), "unknown variable: OTHER\n");
        let lsc = w.cli(&["lsc", "-t", "main", "-F", "#{session_name}"]);
        assert_eq!(String::from_utf8_lossy(&lsc.stdout), "main\n");
        assert!(w.cli(&["detach-client", "-s", "main"]).status.success());
        a.exited(0);

        w.cli(&["setenv", "-t", "main", "MYVAR", "oldvalue2"]);
        w.cli(&["setenv", "-t", "main", "ABSENTVAR", "pre2"]);
        let mut b = w.attach_env(
            &["attach", "-E", "-t", "main"],
            40,
            10,
            &[("MYVAR", "fromclientE")],
        );
        b.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
        assert_eq!(show(&["MYVAR"]), "MYVAR=oldvalue2\n");
        assert_eq!(show(&["ABSENTVAR"]), "ABSENTVAR=pre2\n");
        assert!(w.cli(&["detach-client", "-s", "main"]).status.success());
        b.exited(0);
    });
}

/// The divider column of a left-right split at 40x10: (glyph, fg) for each
/// window row.
fn divider(a: &Attached, x: u16) -> Vec<(String, vtmux_vt::Color)> {
    let snap = vtmux_vt::snapshot(&a.screen());
    (0..9)
        .map(|y| {
            let c = snap.cell(x, y).unwrap();
            (c.text.to_string(), c.style.fg)
        })
        .collect()
}

/// screen-redraw.c `redraw_mark_two_pane_colours` and
/// `redraw_draw_border_arrow`: with two panes the divider's top half
/// (`wy <= sy/2`) is the left pane's, the bottom half the right pane's;
/// only the active pane's half is green, and the arrow on its second row
/// points at it. Selecting the other pane moves both.
#[test]
fn active_pane_change_moves_the_coloured_half_and_arrows() {
    use vtmux_vt::Color::Palette;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        for cmd in [
            &["set", "-g", "pane-border-indicators", "both"][..],
            &["splitw", "-h", "-t", "a", "cat"],
            &["select-pane", "-t", "%0", "-T", "t"],
            &["select-pane", "-t", "%1", "-T", "t"],
        ] {
            assert!(w.cli(cmd).status.success());
        }
        // 40 wide: panes of 20 and 19, divider at x 20; 9 window rows.
        let line = |fg| ("│".to_owned(), fg);
        let (grey, green) = (Palette(7), Palette(2));
        let mut want: Vec<_> = (0..9)
            .map(|y| line(if y <= 4 { grey } else { green }))
            .collect();
        want[1] = ("→".into(), grey);
        a.wait(|a| divider(a, 20) == want);
        assert!(w.cli(&["selectp", "-t", "%0"]).status.success());
        let mut want: Vec<_> = (0..9)
            .map(|y| line(if y <= 4 { green } else { grey }))
            .collect();
        want[1] = ("←".into(), green);
        a.wait(|a| divider(a, 20) == want);
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// With three panes there is no half-colouring: a border cell takes the
/// active pane's style whenever it touches it
/// (`redraw_get_pane_for_border_style`), and every arrow cell points at the
/// active pane.
#[test]
fn active_pane_change_recolours_shared_borders() {
    use vtmux_vt::Color::Palette;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        for cmd in [
            &["set", "-g", "pane-border-indicators", "arrows"][..],
            &["splitw", "-h", "-t", "a", "cat"],
            &["splitw", "-v", "-t", "a", "cat"],
            &["select-pane", "-t", "%0", "-T", "t"],
            &["select-pane", "-t", "%1", "-T", "t"],
            &["select-pane", "-t", "%2", "-T", "t"],
        ] {
            assert!(w.cli(cmd).status.success());
        }
        let (grey, green) = (Palette(7), Palette(2));
        // %2 (bottom right, rows 5-8) is active: the divider is green from
        // the junction at row 4 down, with an arrow at row 6.
        let row = |s: &str, fg| (s.to_owned(), fg);
        let mut want: Vec<_> = (0..9)
            .map(|y| row("│", if y < 4 { grey } else { green }))
            .collect();
        want[4] = row("├", green);
        want[6] = row("→", green);
        a.wait(|a| divider(a, 20) == want);
        // %0 (left) is active: the whole divider is its border.
        assert!(w.cli(&["selectp", "-t", "%0"]).status.success());
        let mut want: Vec<_> = (0..9).map(|_| row("│", green)).collect();
        want[4] = row("├", green);
        want[1] = row("←", green);
        want[6] = row("←", green);
        a.wait(|a| divider(a, 20) == want);
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// Clients alike take one client's drawing of their window
/// (`render::share`), which debug builds check against each one's own. A
/// pane status line here shows the pane's foreground process
/// (`#{pane_current_command}`), which a job-control shell running one
/// command after another changes all the time, between two clients' draws
/// too. The server reads it once per render turn (`crate::live`), so the
/// check holds while the name changes many times under three clients; before,
/// a client's own drawing read a newer name and the debug server panicked
/// (`a shared drawing is the client's own`). vtmux alone: the debug check is
/// what it tests.
#[test]
fn clients_alike_share_a_border_showing_a_changing_process() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let program = "set -m; while :; do echo x; sleep 0; done";
    for cmd in [
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", program,
        ][..],
        &["set", "-g", "status-right", "x"],
        &["set", "-g", "pane-border-status", "top"],
        &[
            "set",
            "-g",
            "pane-border-format",
            "<#{pane_index}_#{pane_current_command}>",
        ],
        &["select-pane", "-t", "a", "-T", "t"],
    ] {
        assert!(w.cli(cmd).status.success(), "{cmd:?}");
    }
    let clients: Vec<_> = (0..3).map(|_| w.attach(&["attach", "-t", "a"])).collect();
    for c in &clients {
        c.wait(|c| c.text().contains("<0_"));
    }
    // Wait for the name to have changed often enough with the clients
    // drawing it; each change was a chance for the race.
    let mut changes = 0;
    let mut last = String::new();
    let end = Instant::now() + Duration::from_secs(60);
    while changes < 40 {
        let out = w.cli(&["display", "-p", "-t", "a", "#{pane_current_command}"]);
        assert!(out.status.success(), "the server is gone");
        let name = String::from_utf8_lossy(&out.stdout).into_owned();
        if name != last {
            changes += 1;
            last = name;
        }
        assert!(Instant::now() < end, "{changes} changes of the name");
    }
    assert!(w.cli(&["ls"]).status.success(), "the server is gone");
    for mut c in clients {
        assert!(c.alive(), "{:?}", c.text());
    }
}

fn display(w: &World, f: &str) -> String {
    String::from_utf8_lossy(&w.cli(&["display", "-p", "-t", "a", f]).stdout)
        .trim()
        .to_owned()
}

/// server-client.c `server_client_key_callback`: the prefix and prefix2
/// switch to the prefix table, `C-b %` splits (the default binding), a
/// root binding runs, an unbound key after the prefix is swallowed.
#[test]
fn prefix_root_and_prefix2_bindings() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; exec cat -v",
        ]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(
            w.cli(&["bind", "-n", "M-x", "rename-window", "mx"])
                .status
                .success()
        );
        assert!(w.cli(&["set", "-g", "prefix2", "C-a"]).status.success());
        // The splits run `cat -v` too, not a login shell: its prompt comes
        // from the host (macOS /etc/profile sets PS1 to host and user,
        // which may hold a `j`).
        assert!(
            w.cli(&[
                "set",
                "-g",
                "default-command",
                "stty raw -echo; exec cat -v"
            ])
            .status
            .success()
        );
        a.keys(b"\x02%");
        a.wait(|_| display(&w, "#{window_panes}") == "2");
        a.keys(b"\x1bx");
        a.wait(|_| display(&w, "#{window_name}") == "mx");
        // prefix2 then `"`: a second split.
        a.keys(b"\x01\"");
        a.wait(|_| display(&w, "#{window_panes}") == "3");
        // An unbound key after the prefix does not reach the pane; the
        // next key does.
        a.keys(b"\x02j");
        thread::sleep(Duration::from_millis(100));
        a.keys(b"|");
        a.wait(|_| pane_line(&w).ends_with('|'));
        assert!(!pane_line(&w).contains('j'), "{}", pane_line(&w));
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// `bind -r`: after the prefix, the key repeats without it within
/// repeat-time; once repeat-time passes the key goes to the pane
/// (server-client.c `server_client_repeat_timer`).
#[test]
fn repeat_keys_within_and_after_repeat_time() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; exec cat -v",
        ]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(w.cli(&["set", "-g", "@n", "0"]).status.success());
        assert!(
            w.cli(&["bind", "-r", "R", "set", "-gF", "@n", "#{e|+:#{@n},1}"])
                .status
                .success()
        );
        assert!(w.cli(&["set", "-g", "repeat-time", "400"]).status.success());
        a.keys(b"\x02R");
        a.wait(|_| display(&w, "#{@n}") == "1");
        assert_eq!(
            display(&w, "#{client_key_table} #{client_prefix}"),
            "prefix 1"
        );
        a.keys(b"R");
        a.wait(|_| display(&w, "#{@n}") == "2");
        a.wait_for(HANG, |_| {
            display(&w, "#{client_key_table} #{client_prefix}") == "root 0"
        });
        a.keys(b"R");
        a.wait(|_| pane_line(&w) == "R");
        assert_eq!(display(&w, "#{@n}"), "2");
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// `switch-client -T` from a binding moves the client into a table; the
/// next key is looked up there, then the client goes back to root.
#[test]
fn switch_client_table_then_key() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; exec cat -v",
        ]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(
            w.cli(&["bind", "-T", "mine", "z", "rename-window", "zz"])
                .status
                .success()
        );
        assert!(
            w.cli(&["bind", "-n", "M-m", "switch-client", "-T", "mine"])
                .status
                .success()
        );
        a.keys(b"\x1bm");
        a.wait(|_| display(&w, "#{client_key_table}") == "mine");
        a.keys(b"z");
        a.wait(|_| display(&w, "#{window_name}") == "zz");
        assert_eq!(display(&w, "#{client_key_table}"), "root");
        // A key that is not in the table is swallowed.
        a.keys(b"\x1bmq|");
        a.wait(|_| pane_line(&w) == "|");
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// list-clients' default template (cmd-list-clients.c:31-36) and the
/// client_* variables (format.c `format_cb_client_*`) for a terminal client
/// (TERM=screen, 100x30) and a control client. The tty and the client
/// pid differ per run and are replaced; `client_termfeatures` is the
/// terminal-features work's and not compared.
#[test]
fn list_clients_default_template_and_client_variables() {
    const F: &str = "#{client_name}|w=#{client_width} h=#{client_height} tn=#{client_termname} \
         tt=#{client_termtype} f=#{client_flags} cm=#{client_control_mode} tty=#{client_tty} \
         ro=#{client_readonly} u8=#{client_utf8} kt=#{client_key_table} pfx=#{client_prefix} \
         ls=#{client_last_session} s=#{client_session} uid=#{==:#{client_uid},#{uid}} \
         user=#{==:#{client_user},#{user}} col=#{client_colours} cw=#{client_cell_width} \
         ch=#{client_cell_height} disc=#{client_discarded} pid=#{?client_pid,y,n} \
         act=#{?client_activity,y,n} cr=#{?client_created,y,n} wr=#{?client_written,y,n}";
    let outputs = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut w = World::new(bin);
        w.term = "screen";
        let a = w.attach_sized(&["new", "-s", "s1", "-n", "w", "cat"], 100, 30);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        let mut control = Command::new(&w.bin)
            .args(w.args())
            .args(["-C", "new", "-s", "s2", "cat"])
            .env_clear()
            .envs(w.env())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let listed = |w: &World| String::from_utf8_lossy(&w.cli(&["lsc"]).stdout).into_owned();
        common::wait_for("two clients", || listed(&w), |l| l.lines().count() >= 2);
        let pid = control.id();
        let tty = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_tty}"]).stdout)
            .lines()
            .find(|l| !l.is_empty())
            .unwrap()
            .to_owned();
        let norm = |s: String| {
            s.replace(&tty, "TTY")
                .replace(&format!("client-{pid}"), "client-PID")
        };
        let mut out = norm(listed(&w));
        out.push_str(&norm(
            String::from_utf8_lossy(&w.cli(&["lsc", "-F", F]).stdout).into_owned(),
        ));
        drop(control.stdin.take());
        let _ = control.wait();
        out
    });
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

const CAT: [&str; 3] = ["sh", "-c", "stty raw -echo; exec cat -v"];

/// D-014: a client's cell size in pixels (tty.c `tty_resize`): from the
/// terminal's size when it gives pixels; else `CSI 18 t` and `CSI 14 t` go
/// to the terminal, and its `CSI 4 ; height ; width t` reply sets it
/// (tty-keys.c `tty_keys_winsz`). A resize without pixels clears it and
/// asks again; one with pixels asks nothing.
#[test]
fn cell_pixel_size_from_the_terminal_or_its_reply() {
    const QUERY: &str = "\x1b[18t\x1b[14t";
    let cell = |w: &World| {
        String::from_utf8_lossy(
            &w.cli(&["lsc", "-F", "#{client_cell_width}x#{client_cell_height}"])
                .stdout,
        )
        .trim()
        .to_owned()
    };
    let wait_cell = |w: &World, a: &Attached, want: &str| {
        a.wait(|_| cell(w) == want);
    };
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let mut w = World::new(bin.clone());
        w.pixels = (400, 200);
        let a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        wait_cell(&w, &a, "10x20");
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|a| a.text().contains(QUERY));
        assert_eq!(cell(&w), "0x0", "{}", w.bin.display());
        a.keys(b"\x1b[8;10;40t\x1b[4;200;400t");
        wait_cell(&w, &a, "10x20");
        a.resize(50, 10);
        a.wait(|a| a.text().matches(QUERY).count() == 2);
        wait_cell(&w, &a, "0x0");
        a.keys(b"\x1b[4;300;500t");
        wait_cell(&w, &a, "10x30");
        a.resize_pixels(40, 10, (320, 160));
        wait_cell(&w, &a, "8x16");
        // Fewer pixels than columns: no cell width, asked again.
        a.resize_pixels(80, 10, (40, 160));
        wait_cell(&w, &a, "0x16");
        a.keys(b"\x1b[4;160;400t");
        wait_cell(&w, &a, "5x16");
        // popup_modify's -b is a tty_resize (popup.c:551): the terminal's
        // own pixels again, and so the queries.
        let name = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_name}"]).stdout)
            .trim()
            .to_owned();
        // Opening one waits for it to close (cmd-display-menu.c:703).
        let mut opened = Command::new(&w.bin)
            .args(w.args())
            .args(["display-popup", "-c", &name, "-w", "20", "-h", "5"])
            .args(["sh", "-c", "printf POPUP; exec cat -"])
            .env_clear()
            .envs(w.env())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        a.wait(|a| pane_text(a).contains("POPUP"));
        let out = w.cli(&["display-popup", "-c", &name, "-b", "rounded"]);
        assert!(out.status.success(), "{out:?}");
        wait_cell(&w, &a, "0x16");
        // Everything sent so far is in once the popup's echo is. On the
        // screen: the echo can come in two frames (see
        // `popup_osc52_and_passthrough_reach_its_client`).
        a.keys(b"END");
        a.wait(|a| pane_text(a).contains("POPUPEND"));
        assert_eq!(a.text().matches(QUERY).count(), 4, "{}", w.bin.display());
        let out = w.cli(&["display-popup", "-C", "-c", &name]);
        assert!(out.status.success(), "{out:?}");
        opened.wait().unwrap();
    });
}

/// D-014, the window side: a window's cell size in pixels is its
/// clients' when it is created or resized (resize.c:212-215, spawn.c:192),
/// 16x32 under a manual size (window.c:575-578); every pane's PTY gets it
/// times its size (spawn.c:451-452, `window_pane_send_resize`), a pane
/// broken out keeps it (cmd-break-pane.c:159), and a new cell size alone
/// resizes nothing.
#[test]
fn window_cell_pixels_size_the_pane_ptys() {
    let pty = |w: &World, pane: &str| {
        let tty = cli_ok(w, &["display", "-p", "-t", pane, "#{pane_tty}"]);
        let fd = rustix::fs::open(
            tty.as_str(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let ws = rustix::termios::tcgetwinsize(&fd).unwrap();
        format!(
            "{}x{} {}x{}",
            ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel
        )
    };
    let cell = |w: &World, t: &str| display_t(w, t, "#{window_cell_width}x#{window_cell_height}");
    par::each(&bins(), |bin| {
        let mut w = World::new(bin.clone());
        let name = bin.display().to_string();
        let settle = |a: &Attached, w: &World, want: &[(&str, &str)]| {
            a.wait_labelled(&name, Duration::from_secs(30), |_| {
                want.iter().all(|(p, s)| pty(w, p) == *s)
            });
        };
        w.pixels = (400, 200);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert_eq!(cell(&w, "a"), "10x20", "{name}");
        assert_eq!(pty(&w, "%0"), "40x9 400x180", "{name}");
        cli_ok(&w, &["splitw", "-h", "-d", "-t", "a", "cat", "-"]);
        settle(&a, &w, &[("%0", "20x9 200x180"), ("%1", "19x9 190x180")]);
        // A manual size takes no client's pixels.
        cli_ok(&w, &["resize-window", "-t", "a", "-x", "30"]);
        assert_eq!(cell(&w, "a"), "16x32", "{name}");
        settle(&a, &w, &[("%0", "15x9 240x288"), ("%1", "14x9 224x288")]);
        cli_ok(&w, &["set", "-w", "-t", "a", "window-size", "latest"]);
        a.wait_labelled(&name, Duration::from_secs(30), |_| cell(&w, "a") == "10x20");
        settle(&a, &w, &[("%0", "20x9 200x180"), ("%1", "19x9 190x180")]);
        cli_ok(&w, &["breakp", "-d", "-s", "%1"]);
        assert_eq!(cell(&w, "a:1"), "10x20", "{name}");
        settle(&a, &w, &[("%0", "40x9 400x180"), ("%1", "40x9 400x180")]);
        // The same size with other pixels changes nothing.
        a.resize_pixels(40, 10, (320, 160));
        a.wait_labelled(&name, Duration::from_secs(30), |_| {
            String::from_utf8_lossy(
                &w.cli(&["lsc", "-F", "#{client_cell_width}x#{client_cell_height}"])
                    .stdout,
            )
            .trim()
                == "8x16"
        });
        assert_eq!(cell(&w, "a"), "10x20", "{name}");
        a.resize_pixels(48, 10, (384, 160));
        a.wait_labelled(&name, Duration::from_secs(30), |_| cell(&w, "a") == "8x16");
        settle(&a, &w, &[("%0", "48x9 384x144")]);
    });
}

fn kt(w: &World) -> String {
    String::from_utf8_lossy(
        &w.cli(&[
            "lsc",
            "-F",
            "#{client_key_table}|#{client_prefix}|#{session_name}",
        ])
        .stdout,
    )
    .trim()
    .to_owned()
}

/// cmd-attach-session.c:162, cmd-new-session.c:344 and options.c:1399: a
/// client attaching, or the `key-table` option changing, puts every client
/// in the session's `key-table`; the first unbound key then goes to the pane
/// and `client_prefix` agrees with the table.
#[test]
fn key_table_option_resets_the_client_table() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let new = |name: &str| {
            let mut v = vec!["new", "-d", "-s", name, "-n", "w"];
            v.extend(CAT);
            assert!(w.cli(&v).status.success());
        };
        new("a");
        assert!(
            w.cli(&["set", "-g", "key-table", "custom"])
                .status
                .success()
        );
        assert!(
            w.cli(&["bind", "-T", "custom", "x", "rename-window", "xx"])
                .status
                .success()
        );
        // attach-session: the table comes from the option.
        let mut at = w.attach(&["attach", "-t", "a"]);
        at.wait(|a| a.text().contains("\x1b[?1049h"));
        assert_eq!(kt(&w), "custom|0|a");
        // An unbound key is passed to the pane, not swallowed.
        at.keys(b"q");
        at.wait(|_| pane_line(&w) == "q");
        // The option changing moves the attached client at once.
        assert!(w.cli(&["set", "-g", "key-table", "other"]).status.success());
        assert_eq!(kt(&w), "other|0|a");
        assert!(w.cli(&["set", "-gu", "key-table"]).status.success());
        assert_eq!(kt(&w), "root|0|a");
        assert!(
            w.cli(&["set", "-g", "key-table", "custom"])
                .status
                .success()
        );
        assert_eq!(kt(&w), "custom|0|a");
        drop(at);
        // new-session with a terminal: the client starts in `custom`.
        let mut v = vec!["new", "-s", "b", "-n", "w"];
        v.extend(CAT);
        let mut at = w.attach(&v);
        at.wait(|a| a.text().contains("\x1b[?1049h"));
        assert_eq!(kt(&w), "custom|0|b");
        at.keys(b"x");
        at.wait(|_| display_t(&w, "b", "#{window_name}") == "xx");
        assert_eq!(kt(&w), "custom|0|b");
    });
}

fn display_t(w: &World, t: &str, f: &str) -> String {
    String::from_utf8_lossy(&w.cli(&["display", "-p", "-t", t, f]).stdout)
        .trim()
        .to_owned()
}

/// server-client.c:1465-1469 and 1523: a focus report from the terminal
/// counts as client activity (and session activity) and is forwarded to the
/// active pane when the program there turned on focus reporting (?1004h)
/// (tty-keys.c:1030-1039, window.c `window_pane_update_focus`).
#[test]
fn focus_events_bump_activity_and_reach_the_pane() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let mut w = World::new(bin);
        w.term = "screen";
        let mut at = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; printf '\\033[?1004h'; exec cat -v",
        ]);
        at.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(w.cli(&["set", "-g", "focus-events", "on"]).status.success());
        let activity = |w: &World| -> (i64, i64, String) {
            let out = w.cli(&[
                "lsc",
                "-F",
                "#{client_activity} #{session_activity} #{client_flags}",
            ]);
            let out = String::from_utf8_lossy(&out.stdout).into_owned();
            let mut p = out.trim().splitn(3, ' ');
            (
                p.next().unwrap().parse().unwrap(),
                p.next().unwrap().parse().unwrap(),
                p.next().unwrap().to_owned(),
            )
        };
        let (c0, s0, flags) = activity(&w);
        assert_eq!(flags, "attached,focused,UTF-8");
        thread::sleep(Duration::from_millis(1100));
        at.keys(b"\x1b[O");
        at.wait(|_| pane_line(&w) == "^[[O");
        let (c1, s1, flags) = activity(&w);
        assert!(c1 > c0 && s1 > s0, "{c0} {c1} {s0} {s1}");
        assert_eq!(flags, "attached,UTF-8");
        thread::sleep(Duration::from_millis(1100));
        at.keys(b"\x1b[I");
        at.wait(|_| pane_line(&w) == "^[[O^[[I");
        let (c2, s2, flags) = activity(&w);
        assert!(c2 > c1 && s2 > s1, "{c1} {c2} {s1} {s2}");
        assert_eq!(flags, "attached,focused,UTF-8");
    });
}

/// `#{session_attached}`, `#{session_attached_list}`, list-sessions'
/// `(attached)` and `#{session_activity}` (format.c `format_cb_session_*`,
/// `session_update_activity`): they follow the client when it switches
/// session.
#[test]
fn session_attached_and_activity_variables() {
    const F: &str = "#{session_name}|#{session_attached}|#{session_attached_list}|\
         #{?#{e|>:#{session_activity},#{session_created}},later,same}";
    let outputs = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut w = World::new(bin);
        w.term = "screen";
        let mut v = vec!["new", "-d", "-s", "s1", "-n", "w"];
        v.extend(CAT);
        assert!(w.cli(&v).status.success());
        v[3] = "s2";
        assert!(w.cli(&v).status.success());
        thread::sleep(Duration::from_millis(1100));
        assert!(
            w.cli(&["bind", "-n", "M-s", "switch-client", "-t", "s2"])
                .status
                .success()
        );
        let mut at = w.attach(&["attach", "-t", "s1"]);
        at.wait(|a| a.text().contains("\x1b[?1049h"));
        let tty = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_tty}"]).stdout)
            .trim()
            .to_owned();
        let snapshot = |w: &World| {
            let list = String::from_utf8_lossy(&w.cli(&["ls"]).stdout).into_owned();
            // Drop the creation time: `(created ...)`.
            let list: String = list
                .lines()
                .flat_map(|l| {
                    let a = l.find("(created ").unwrap();
                    let b = a + l[a..].find(')').unwrap() + 1;
                    [&l[..a], &l[b..], "\n"]
                })
                .collect();
            let formatted = String::from_utf8_lossy(&w.cli(&["ls", "-F", F]).stdout).into_owned();
            format!("{list}{formatted}").replace(&tty, "TTY")
        };
        let mut out = snapshot(&w);
        at.keys(b"\x1bs");
        at.wait(|_| kt(&w).ends_with("|s2"));
        out.push_str(&snapshot(&w));
        out
    });
    assert!(
        outputs[0].contains("s1: 1 windows  (attached)"),
        "{}",
        outputs[0]
    );
    assert!(outputs[0].contains("s1|1|TTY|later\n"), "{}", outputs[0]);
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// tty-term.c `tty_term_create` reads `terminal-features` once, when the client
/// attaches (tty.c `tty_open`); `COLORTERM` adds `RGB`/`256` after it. The pane
/// holds `38;2;1;2;3` red-ish text: a truecolour client gets it as is, a 256
/// colour client as `38;5;16` (colour.c `colour_find_rgb`).
#[test]
fn terminal_features_apply_at_attach() {
    // (features before attach, colorterm, features after attach, expect RGB)
    let cases: [(&[&str], &str, &[&str], bool); 7] = [
        (&["xterm*:RGB"], "", &[], true),
        (&[], "", &["xterm*:RGB"], false),
        (&["xterm*:bogus:RGB"], "", &[], false),
        (&["xterm*:RGB::hyperlinks"], "", &[], true),
        (&["xterm*:RGB", "xterm*:RGB@"], "", &[], false),
        (&[], "truecolor", &[], true),
        (&[], "24bit", &["xterm*:RGB@"], true),
    ];
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (before, colorterm, after, rgb) in cases {
            let w = World::new(bin.clone());
            let pane = r"printf '\033[38;2;1;2;3mX\033[0m'; exec cat";
            assert!(
                w.cli(&[
                    "new", "-d", "-s", "a", "-x", "40", "-y", "10", "sh", "-c", pane
                ])
                .status
                .success()
            );
            for (i, item) in before.iter().enumerate() {
                let key = format!("terminal-features[{}]", 10 + i);
                assert!(w.cli(&["set", "-s", &key, item]).status.success());
            }
            let extra: Vec<(&str, &str)> = if colorterm.is_empty() {
                vec![]
            } else {
                vec![("COLORTERM", colorterm)]
            };
            let mut a = w.attach_env(&["attach", "-t", "a"], 40, 10, &extra);
            a.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
            for (i, item) in after.iter().enumerate() {
                let key = format!("terminal-features[{}]", 20 + i);
                assert!(w.cli(&["set", "-s", &key, item]).status.success());
            }
            let wanted = if rgb { "38;2;1;2;3m" } else { "38;5;16m" };
            a.wait(|a| a.text().contains(wanted));
            let other = if rgb { "38;5;16m" } else { "38;2;1;2;3m" };
            assert!(!a.text().contains(other), "{before:?} {colorterm}: {other}");
            // #{client_termfeatures} and #{client_colours} agree with the reference.
            let list = w.cli(&["lsc", "-F", "#{client_termfeatures}|#{client_colours}"]);
            let list = String::from_utf8_lossy(&list.stdout).trim().to_owned();
            let (features, colours) = list.split_once('|').unwrap();
            assert_eq!(features.split(',').any(|f| f == "RGB"), rgb, "{list}");
            assert_eq!(colours, if rgb { "16777216" } else { "16" }, "{list}");
            a.keys(b"\x02d");
            a.exited(0);
        }
    });
}

/// Whether the host has a terminfo entry for `term`: the reference tmux
/// refuses a terminal it can't find (macOS's base set has no
/// `rxvt-unicode-256color`), so a row that attaches under it can't be
/// compared there. Assumed present when `infocmp` is not.
fn host_has_terminfo(term: &str) -> bool {
    std::process::Command::new(common::program("infocmp"))
        .arg(term)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |s| s.success())
}

/// D-007: the terminals a tmux user's `TERM` names attach, with what their
/// terminfo entries say (tty-term.c `tty_term_create`): the console has 8
/// colours, no `smcup` (so `tty_start_tty` writes none) and no `kmous`; a VT
/// terminal has no colours at all. The startup and teardown bytes are
/// terminfo's: `rmkx`/`smcup` follow the entry. Terminals from ncurses'
/// base set; one the host has no entry for is skipped.
#[test]
fn terminals_tmux_knows_attach() {
    let fields = "#{client_termname}|#{client_termfeatures}|#{client_colours}|#{Ic:smcup}|#{Ic:kmous}|#{Ic:bce}|#{If:mouse}";
    for term in ["linux", "vt100", "vt220", "rxvt-unicode-256color", "tmux"] {
        if !host_has_terminfo(term) {
            common::skip(&format!(
                "no terminfo entry for {term}: its attach is not compared"
            ));
            continue;
        }
        let mut seen = Vec::new();
        for bin in bins() {
            let w = World::new(bin.clone());
            let pane = r"printf 'hello\n'; exec cat";
            assert!(
                w.cli(&[
                    "new", "-d", "-s", "a", "-x", "40", "-y", "10", "sh", "-c", pane
                ])
                .status
                .success()
            );
            assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
            let mut a = w.attach_env(&["attach", "-t", "a"], 40, 10, &[("TERM", term)]);
            a.wait(|a| screen_text(a).contains("hello"));
            let list = w.cli(&["lsc", "-F", fields]);
            let list = String::from_utf8_lossy(&list.stdout).trim().to_owned();
            let started = a.text().contains("\x1b[?1049h");
            a.keys(b"\x02d");
            a.exited(0);
            let left = a.text().contains("\x1b[?1049l");
            seen.push((list, started, left));
        }
        assert_eq!(seen[0], seen[1], "{term}: vtmux vs reference");
    }
}

/// `oracle/terminfo`: ncurses 6.6's entries for the terminals an older host
/// lacks, and Ghostty's `xterm-ghostty`, put in the client's
/// `TERMINFO_DIRS` so the reference finds them.
const TERMINFO_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../oracle/terminfo");

/// D-007: terminals from ncurses 6.6's database that an older host lacks
/// attach as in tmux, with their own features, colours and capabilities. For
/// each: the client's list and whether the alternate screen was entered and
/// left.
#[test]
fn terminals_from_the_ncurses_database_attach() {
    let fields = "#{client_termname}|#{client_termfeatures}|#{client_colours}|#{Ic:smcup}|#{Ic:kmous}|#{Ic:Smulx}|#{Ic:setrgbf}|#{Ic:Ss}|#{Ic:Ms}|#{Ic:Sync}";
    for term in ["wezterm", "contour", "foot", "foot-direct", "rio"] {
        let mut seen = Vec::new();
        for bin in bins() {
            let w = World::new(bin.clone());
            let pane = r"printf '\033[3mi\033[0m \033[38;2;10;20;30mB\033[0m\n'; exec cat";
            assert!(
                w.cli(&[
                    "new", "-d", "-s", "a", "-x", "40", "-y", "10", "sh", "-c", pane
                ])
                .status
                .success()
            );
            assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
            let mut a = w.attach_env(
                &["attach", "-t", "a"],
                40,
                10,
                &[("TERM", term), ("TERMINFO_DIRS", TERMINFO_FIXTURES)],
            );
            a.wait(|a| screen_text(a).contains('i'));
            let list = w.cli(&["lsc", "-F", fields]);
            let list = String::from_utf8_lossy(&list.stdout).trim().to_owned();
            let started = a.text().contains("\x1b[?1049h");
            a.keys(b"\x02d");
            a.exited(0);
            let left = a.text().contains("\x1b[?1049l");
            seen.push((list, started, left));
        }
        assert_eq!(seen[0], seen[1], "{term}: vtmux vs reference");
        assert!(seen[0].1 && seen[0].2, "{term}: alternate screen");
    }
}

/// D-007: a hardcopy terminal (`hc`) is refused in the client before it
/// connects, with `can't use hardcopy terminal: NAME` (`tty_term_read_list`),
/// and `new` leaves no session behind.
#[test]
fn a_hardcopy_terminal_is_refused() {
    let mut seen = Vec::new();
    for bin in bins() {
        let w = World::new(bin.clone());
        assert!(
            w.cli(&["new", "-d", "-s", "keep", "cat", "-"])
                .status
                .success()
        );
        let mut a = w.attach_env(
            &["new", "-s", "x", "cat", "-"],
            40,
            10,
            &[("TERM", "tty33"), ("TERMINFO_DIRS", TERMINFO_FIXTURES)],
        );
        a.exited(1);
        let ls = w.cli(&["ls", "-F", "#{session_name}"]);
        seen.push((a.text(), String::from_utf8_lossy(&ls.stdout).into_owned()));
    }
    assert_eq!(seen[0], seen[1], "vtmux vs reference");
    assert_eq!(seen[0].0, "can't use hardcopy terminal: tty33\r\n");
    assert_eq!(seen[0].1, "keep\n");
}

/// D-007: what tmux refuses. A terminal without `clear` (`dumb`, or an empty
/// `TERM`) fails in `tty_term_create`; one terminfo does not have fails in
/// tmux's client (`missing or unsuitable terminal`, client.c:325-331). The
/// terminal is opened before `new-session` makes the session
/// (cmd-new-session.c:207-213), so none is left behind.
#[test]
fn terminals_tmux_refuses_leave_no_session() {
    for term in ["dumb", "", "vtmux-no-such-terminal"] {
        let mut seen = Vec::new();
        for bin in bins() {
            let w = World::new(bin.clone());
            assert!(
                w.cli(&["new", "-d", "-s", "keep", "cat", "-"])
                    .status
                    .success()
            );
            let mut a = w.attach_env(&["new", "-s", "x", "cat", "-"], 40, 10, &[("TERM", term)]);
            a.exited(1);
            let ls = w.cli(&["ls", "-F", "#{session_name}"]);
            seen.push((a.text(), String::from_utf8_lossy(&ls.stdout).into_owned()));
        }
        assert_eq!(seen[0], seen[1], "{term:?}: vtmux vs reference");
        assert_eq!(seen[0].1, "keep\n", "{term:?}");
    }
    // An override that removes `cup` refuses too.
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        assert!(
            w.cli(&["new", "-d", "-s", "keep", "cat", "-"])
                .status
                .success()
        );
        assert!(
            w.cli(&["set", "-s", "terminal-overrides[10]", "xterm*:cup@"])
                .status
                .success()
        );
        let mut a = w.attach(&["attach", "-t", "keep"]);
        a.exited(1);
        assert_eq!(
            a.text(),
            "open terminal failed: terminal does not support cup\r\n",
            "{}",
            bin.display()
        );
    });
}

/// D-007: the key tree has the terminal's terminfo keys
/// (`tty_default_code_keys`): the console's F1 is `ESC [[A`, rxvt's Home and
/// End are `ESC [7~` and `ESC [8~`.
#[test]
fn terminfo_keys_follow_the_terminal() {
    for (term, keys, want) in [
        ("linux", &b"\x1b[[A"[..], "F1"),
        ("linux", b"\x1b[[E", "F5"),
        ("rxvt-unicode-256color", b"\x1b[7~", "Home"),
        ("rxvt-unicode-256color", b"\x1b[8~", "End"),
    ] {
        if !host_has_terminfo(term) {
            common::skip(&format!(
                "no terminfo entry for {term}: its {want} key is not checked"
            ));
            continue;
        }
        for bin in bins() {
            let w = World::new(bin.clone());
            assert!(
                w.cli(&["new", "-d", "-s", "a", "cat", "-"])
                    .status
                    .success()
            );
            for k in ["F1", "F5", "Home", "End"] {
                assert!(
                    w.cli(&["bind", "-n", k, "set", "-g", "@key", k])
                        .status
                        .success()
                );
            }
            let mut a = w.attach_env(&["attach", "-t", "a"], 40, 10, &[("TERM", term)]);
            a.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
            a.keys(keys);
            a.wait_labelled(&format!("{term} {want} {}", bin.display()), HANG, |_| {
                String::from_utf8_lossy(&w.cli(&["show", "-gv", "@key"]).stdout).trim() == want
            });
            a.keys(b"\x02d");
            a.exited(0);
        }
    }
}

/// D-007: `terminal-overrides` reaches the strings vtmux writes. The common
/// `smcup@:rmcup@` keeps the terminal on its normal screen, so what was on
/// it stays in its scrollback (`tty_start_tty`, `tty_stop_tty`).
#[test]
fn overrides_remove_the_alternate_screen() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        assert!(
            w.cli(&["new", "-d", "-s", "a", "cat", "-"])
                .status
                .success()
        );
        assert!(
            w.cli(&[
                "set",
                "-s",
                "terminal-overrides[10]",
                "xterm*:smcup@:rmcup@"
            ])
            .status
            .success()
        );
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
        a.keys(b"\x02d");
        a.exited(0);
        let text = a.text();
        assert!(!text.contains("\x1b[?1049"), "{}: {text:?}", bin.display());
        // `clear` still starts and ends it (clear-on-attach is on).
        assert!(
            text.contains("\x1b[H\x1b[2J"),
            "{}: {text:?}",
            bin.display()
        );
    });
}

/// `tty_check_fg`/`tty_check_bg`: a client with fewer than 256 colours gets
/// `colour_256to16`, aixterm colours only from 16, bold for bright foregrounds
/// at 8 (reviewer-26 raw.py). The observer's screen is the same under both.
/// A palette colour 0-15 set as `38;5;N` (or `colourN` in a style) keeps
/// `COLOUR_FLAG_256`: plain red for `38;5;9` at 8 colours where `91` is bold;
/// at 256 colours `setaf` writes it as `91` (task `d_sgr_256_low16`).
#[test]
fn colours_below_256_are_downgraded_like_tmux() {
    // fg 38;5;200 on default, 38;5;16 on 48;5;200, rgb 1;2;3, aixterm 91 on 101,
    // 38;5;244 on 47 (grey on white), 38;5;9 on 48;5;12, 31.
    let pane = r"printf '\033[38;5;200mA\033[0m \033[38;5;16;48;5;200mB\033[0m \033[38;2;1;2;3mC\033[0m \033[91;101mD\033[0m \033[38;5;244;47mE\033[0m \033[38;5;9;48;5;12mF\033[0m \033[31mG\033[0m'; exec cat";
    for term in [
        "xterm",
        "screen",
        "xterm-16color",
        "xterm-88color",
        "xterm-256color",
        "linux",
        "vt100",
    ] {
        let mut screens = Vec::new();
        for bin in bins() {
            let w = World::new(bin);
            assert!(
                w.cli(&[
                    "new", "-d", "-s", "a", "-x", "40", "-y", "10", "sh", "-c", pane
                ])
                .status
                .success()
            );
            // The status line in a `colourN` style (colour.c `colour_fromstring`).
            for (opt, value) in [
                ("status-style", "fg=colour9,bg=colour12"),
                ("status-right", ""),
            ] {
                assert!(w.cli(&["set", "-g", opt, value]).status.success());
            }
            let mut a = w.attach_env(&["attach", "-t", "a"], 40, 10, &[("TERM", term)]);
            a.wait(|a| {
                vtmux_vt::snapshot(&a.screen())
                    .cell(12, 0)
                    .is_some_and(|c| c.text == "G")
            });
            let screen = vtmux_vt::snapshot(&a.screen());
            let row: Vec<_> = (0..13)
                .map(|x| (x, 0))
                .chain([(0, 9)])
                .map(|(x, y)| {
                    let c = screen.cell(x, y).unwrap();
                    (c.text.clone(), c.style.fg, c.style.bg, c.style.bold)
                })
                .collect();
            screens.push(row);
            a.keys(b"\x02d");
            a.exited(0);
        }
        assert_eq!(screens[0], screens[1], "{term}: vtmux vs reference");
        // 200 is bright magenta in 16 colours: aixterm or plain, never 38;5;n.
        if term != "xterm-256color" {
            assert_ne!(screens[0][0].1, vtmux_vt::Color::Palette(200), "{term}");
        }
    }
}

/// BELs in everything the client wrote to its terminal so far.
fn bels(a: &Attached) -> usize {
    a.bytes
        .lock()
        .unwrap()
        .iter()
        .fold(0, |n, b| n + usize::from(*b == 7))
}

/// The status line (last row) of the client's screen.
fn status_row(a: &Attached) -> String {
    let t = a.screen();
    String::from_utf8(capture(&t, CaptureOpts::default()))
        .unwrap()
        .lines()
        .last()
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

/// alerts.c `alerts_set_message`, `alerts_check_bell`: a BEL from a
/// background pane reaches the attached client as a BEL unless
/// `bell-action` is none (or `current`: it is not the current window) or
/// `visual-bell` is on; the status line shows `!` and, for activity, `#`.
#[test]
fn alerts_bell_forwarding_and_status() {
    // (set-option args, a BEL is expected)
    let cases: &[(&[&str], bool)] = &[
        (&[], true),
        (&["bell-action", "none"], false),
        (&["bell-action", "current"], false),
        (&["bell-action", "other"], true),
        (&["visual-bell", "on"], false),
        (&["visual-bell", "both"], true),
    ];
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (opt, want) in cases {
            let w = World::new(bin.clone());
            let a = w.attach(&[
                "new",
                "-s",
                "a",
                "-n",
                "w",
                "sh",
                "-c",
                "printf '$ '; exec cat",
            ]);
            a.wait(|a| pane_text(a).contains('$'));
            w.cli(&[
                "neww",
                "-d",
                "-n",
                "b",
                "sh",
                "-c",
                r"read x; printf '\007'; exec cat",
            ]);
            if !opt.is_empty() {
                w.cli(&["set", "-g", opt[0], opt[1]]);
            }
            // The default status-right holds the host name, which on CI is
            // long enough to push window 1 off the 40-column status line.
            w.cli(&["set", "-g", "status-right", ""]);
            // The activity alert would ring too (visual-activity is off).
            w.cli(&["set", "-g", "activity-action", "none"]);
            w.cli(&["set", "-g", "monitor-activity", "on"]);
            a.wait(|a| status_row(a).contains("1:b"));
            let before = bels(&a);
            w.cli(&["send-keys", "-t", "a:1", "Enter"]);
            a.wait(|a| status_row(a).contains("1:b#"));
            thread::sleep(Duration::from_millis(300));
            let seen = bels(&a) > before;
            assert_eq!(seen, *want, "{} {opt:?}: bell forwarded", bin.display());
            // The bell flag follows the winlink, whatever the action. With
            // visual-bell the "Bell in window 1" message may cover the status
            // line for display-time first, so wait for the flags.
            a.wait(|a| {
                let row = status_row(a);
                row.contains("1:b#!") || row.contains("1:b!#")
            });
            // Selecting the window clears both flags.
            w.cli(&["select-window", "-t", "a:1"]);
            a.wait(|a| status_row(a).contains("1:b*"));
        }
    });
}

/// cmd-display-message.c `tc = cmdq_get_target_client` (`CMD_CLIENT_CFLAG`,
/// cmd-find.c `cmd_find_client`): `-c` names the client that shows the
/// message, by name or tty with or without `/dev/`; the other client keeps
/// its status. An unknown name shows nothing and is not an error
/// (`CMD_CLIENT_CANFAIL`). Formats expand for the target session, with `tc`
/// only when it is on it (cmd-display-message.c:117-126).
#[test]
fn display_message_c_shows_on_the_named_client() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["new", "-d", "-s", "b", "-n", "bw", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["set", "-g", "display-time", "0"]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let b = w.attach(&["attach", "-t", "b"]);
        b.wait(|b| status_row(b).contains("[b]"));
        let name = |s: &str| {
            let out = w.cli(&["lsc", "-t", s, "-F", "#{client_name}"]);
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let (na, nb) = (name("a"), name("b"));
        let mut seen = Vec::new();
        let out = w.cli(&["display", "-c", &na, "to a #{session_name}"]);
        seen.push(format!("exit {:?}", out.status.code()));
        a.wait(|a| status_row(a).starts_with("to a"));
        thread::sleep(Duration::from_millis(200));
        seen.push(format!("{} / {}", status_row(&a), status_row(&b)));
        // A trailing colon and no /dev/ prefix still match.
        let short = format!("{}:", nb.trim_start_matches("/dev/"));
        w.cli(&["display", "-c", &short, "to b"]);
        b.wait(|b| status_row(b).starts_with("to b"));
        seen.push(format!("{} / {}", status_row(&a), status_row(&b)));
        let out = w.cli(&["display", "-c", "nope", "lost"]);
        seen.push(format!(
            "exit {:?} {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        thread::sleep(Duration::from_millis(200));
        seen.push(format!("{} / {}", status_row(&a), status_row(&b)));
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    // The formats use the -t target (the best session, b), not -c's.
    assert!(
        results[0][1].starts_with("to a b / [b]"),
        "{:?}",
        results[0]
    );
}

/// The startup config is parsed for the attaching client (cfg.c:81-90,
/// `pi.c`): `%if` sees its tty, terminal name and name, on both servers.
#[test]
fn startup_config_conditions_see_the_attaching_client() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let conf = w.home.path().join("c.conf");
        std::fs::write(
            &conf,
            "%if \"#{client_tty}\"\nset -g @tty has\n%else\nset -g @tty none\n%endif\n\
             %if \"#{==:#{client_termname},xterm-256color}\"\nset -g @term yes\n%else\nset -g @term no\n%endif\n\
             %if \"#{client_name}\"\nset -g @cn has\n%else\nset -g @cn none\n%endif\n",
        )
        .unwrap();
        let mut a = w.attach(&["-f", conf.to_str().unwrap(), "new", "-s", "a"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        let got = display(&w, "#{@tty} #{@term} #{@cn}");
        assert_eq!(got, "has yes has", "{}", w.bin.display());
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// A pane program that prints `P ` and then `W<n>.` on each SIGWINCH.
const WINCH: [&str; 3] = [
    "sh",
    "-c",
    "n=0; trap 'n=$((n+1)); printf W$n.' WINCH; printf 'P '; sleep 100000 & while :; do wait; done",
];

/// One step of a sizing script ([`sizing`]).
enum Op {
    Run(&'static [&'static str]),
    /// [`Op::Run`] without the pause after it.
    RunNow(&'static [&'static str]),
    /// [`Op::Attach`] without the pause after it: the next step lands
    /// inside the panes' 250 ms resize timer.
    AttachNow(usize, &'static str, u16, u16),
    /// Attach client `n` to a session at this size.
    Attach(usize, &'static str, u16, u16),
    Resize(usize, u16, u16),
    Keys(usize, &'static [u8]),
    Close(usize),
    /// Window sizes, manual sizes and `window-size` of every window.
    Windows,
    /// The first line of a pane: its SIGWINCH count, read once it has not
    /// changed for longer than the 250 ms resize timer.
    Winch(&'static str),
    /// Poll until the first line of a pane contains this text (both
    /// binaries show it once the pane's program or SIGWINCH got there).
    WaitPane(&'static str, &'static str),
    /// Start the clock [`Op::Within`] reads.
    Mark,
    /// The steps since [`Op::Mark`] must have taken less than this many ms,
    /// or the whole run is void and starts again (see [`sizing`]).
    Within(u64),
}

/// Poll `read` until it has returned the same value for `quiet`.
fn stable(quiet: Duration, read: impl Fn() -> String) -> String {
    let end = Instant::now() + Duration::from_secs(20);
    let mut last = read();
    let mut since = Instant::now();
    while since.elapsed() < quiet {
        assert!(Instant::now() < end, "never settled: {last:?}");
        thread::sleep(Duration::from_millis(25));
        let now = read();
        if now != last {
            last = now;
            since = Instant::now();
        }
    }
    last
}

/// Run `ops` against vtmux and tmux 3.8 and compare what they observed.
/// Sizes and SIGWINCH counts settle without a wait condition both binaries
/// share (a pane's resize timer is 250 ms), so every observation waits
/// until what it reads has stopped changing ([`stable`]) instead of for a
/// fixed time (reviewer-25 h.py). A script that must land inside a timer
/// brackets it with [`Op::Mark`] and [`Op::Within`]: under load a run that
/// took too long proves nothing, so it is thrown away and repeated.
/// The two binaries run side by side.
fn sizing(ops: &[Op]) {
    let outputs = par::map(&bins(), 2, |bin| {
        (0..30)
            .find_map(|_| run_sizing(bin, ops))
            .expect("every run took longer than its Op::Within budget")
    });
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// One run of `ops` against `bin`; `None` if an [`Op::Within`] budget ran out.
fn run_sizing(bin: &std::path::Path, ops: &[Op]) -> Option<String> {
    let w = World::new(bin.to_path_buf());
    let mut clients: Vec<Option<Attached>> = Vec::new();
    let mut out = String::new();
    let mut mark = Instant::now();
    let settle = || thread::sleep(Duration::from_millis(400));
    for op in ops {
        match op {
            Op::Run(args) | Op::RunNow(args) => {
                let o = w.cli(args);
                let _ = write!(
                    out,
                    "{args:?} {}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                if matches!(op, Op::Run(_)) {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Op::Attach(n, session, cols, rows) | Op::AttachNow(n, session, cols, rows) => {
                let a = w.attach_sized(&["attach", "-t", session], *cols, *rows);
                a.wait(|a| a.text().contains("\x1b[?1049h"));
                if clients.len() <= *n {
                    clients.resize_with(*n + 1, || None);
                }
                clients[*n] = Some(a);
                if matches!(op, Op::Attach(..)) {
                    settle();
                }
            }
            Op::Resize(n, cols, rows) => {
                clients[*n].as_mut().unwrap().resize(*cols, *rows);
                settle();
            }
            Op::Keys(n, keys) => {
                clients[*n].as_mut().unwrap().keys(keys);
                settle();
            }
            Op::Close(n) => {
                drop(clients[*n].take());
                settle();
            }
            Op::Windows => {
                settle();
                let read = || {
                    let o = w.cli(&[
                        "lsw",
                        "-a",
                        "-F",
                        "#{session_name}:#{window_index} #{window_width}x#{window_height} \
                         m=#{window_manual_width},#{window_manual_height} #{window-size}",
                    ]);
                    String::from_utf8_lossy(&o.stdout).into_owned()
                };
                out.push_str(&stable(Duration::from_millis(300), read));
            }
            Op::Winch(t) => {
                let read = || {
                    let o = w.cli(&["capture-pane", "-p", "-t", t, "-S", "0", "-E", "0"]);
                    String::from_utf8_lossy(&o.stdout).into_owned()
                };
                let seen = stable(Duration::from_millis(600), read);
                let _ = write!(out, "{t}: {seen}");
            }
            Op::WaitPane(t, text) => {
                let end = Instant::now() + Duration::from_secs(20);
                loop {
                    let o = w.cli(&["capture-pane", "-p", "-t", t, "-S", "0", "-E", "0"]);
                    if String::from_utf8_lossy(&o.stdout).contains(text) {
                        break;
                    }
                    assert!(Instant::now() < end, "{t} never showed {text:?}");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Op::Mark => mark = Instant::now(),
            Op::Within(ms) => {
                if mark.elapsed() > Duration::from_millis(*ms) {
                    return None;
                }
            }
        }
    }
    Some(out)
}

fn wv(v: &[&'static str]) -> &'static [&'static str] {
    Vec::leak(v.to_vec())
}

/// Session `a` with windows 0 and 1 (80x24, both counting SIGWINCH).
fn two_windows() -> Vec<Op> {
    let mut new = vec!["new", "-d", "-s", "a", "-n", "w", "-x", "80", "-y", "24"];
    new.extend(WINCH);
    let mut neww = vec!["neww", "-d", "-t", "a:1", "-n", "x"];
    neww.extend(WINCH);
    vec![Op::Run(wv(&new)), Op::Run(wv(&neww))]
}

/// Two clients of different sizes on one session under each `window-size`,
/// with and without `aggressive-resize` (resize.c:131-276, 345-424):
/// attaching, a resize, a key (`server_client_update_latest`), select-window
/// from the CLI and a client leaving.
fn two_clients_under(policy: &'static str) {
    par::each(&["off", "on"], |aggressive| {
        let mut ops = two_windows();
        ops.extend([
            Op::Run(wv(&["set", "-g", "window-size", policy])),
            Op::Run(wv(&["setw", "-g", "aggressive-resize", *aggressive])),
            Op::Attach(0, "a", 50, 15),
            Op::Windows,
            Op::Attach(1, "a", 70, 20),
            Op::Windows,
            Op::Resize(0, 60, 25),
            Op::Windows,
            Op::Keys(0, b"x"),
            Op::Windows,
            Op::Run(&["selectw", "-t", "a:1"]),
            Op::Windows,
            Op::Winch("a:1"),
            Op::Close(1),
            Op::Windows,
            Op::Winch("a:0"),
        ]);
        sizing(&ops);
    });
}
#[test]
fn window_size_latest_with_two_clients() {
    two_clients_under("latest");
}
#[test]
fn window_size_largest_with_two_clients() {
    two_clients_under("largest");
}
#[test]
fn window_size_smallest_with_two_clients() {
    two_clients_under("smallest");
}
#[test]
fn window_size_manual_with_two_clients() {
    two_clients_under("manual");
}

/// A window linked into two sessions, each with a client of its own size:
/// `aggressive-resize` only counts clients whose current window it is
/// (resize.c:349-361).
#[test]
fn aggressive_resize_counts_only_clients_looking_at_the_window() {
    par::each(&["off", "on"], |aggressive| {
        let mut ops = two_windows();
        let mut new_b = vec!["new", "-d", "-s", "b", "-n", "y"];
        new_b.extend(WINCH);
        ops.extend([
            Op::Run(wv(&new_b)),
            Op::Run(&["link-window", "-d", "-s", "a:1", "-t", "b:5"]),
            Op::Run(wv(&["setw", "-g", "aggressive-resize", *aggressive])),
            Op::Run(&["set", "-g", "window-size", "smallest"]),
            Op::Attach(0, "a", 50, 15),
            Op::Attach(1, "b", 70, 20),
            Op::Windows,
            Op::Run(&["selectw", "-t", "b:5"]),
            Op::Windows,
            Op::Run(&["selectw", "-t", "a:1"]),
            Op::Windows,
            Op::Run(&["selectw", "-t", "b:0"]),
            Op::Windows,
            Op::Winch("a:1"),
        ]);
        sizing(&ops);
    });
}

/// reviewer-25 `two_clients` (parked `minor_window_size_latest_ignores_w`):
/// with two clients of different sizes on a session, select-window from
/// the CLI sizes the new window by its latest client, which is the first
/// to attach while the window was not current (w->latest is set by
/// `server_client_set_session` only for the current window).
#[test]
fn latest_client_is_per_window() {
    let mut ops = two_windows();
    ops.extend([
        Op::Attach(0, "a", 50, 15),
        Op::Attach(1, "a", 70, 20),
        Op::Windows,
        Op::Run(&["selectw", "-t", "a:1"]),
        Op::Windows,
        Op::Winch("a:1"),
        Op::Keys(0, b"x"),
        Op::Windows,
        Op::Close(1),
        Op::Windows,
        Op::Run(&["selectw", "-t", "a:0"]),
        Op::Windows,
        Op::Winch("a:0"),
    ]);
    sizing(&ops);
}

/// resize-window (cmd-resize-window.c:47-117) with a client attached:
/// -x/-y, each of -L -R -U -D with and without a count, -A and -a, the
/// manual size surviving a client resize, `window-size latest` again, and
/// the errors.
#[test]
fn resize_window_flags_with_an_attached_client() {
    let mut ops = two_windows();
    ops.extend([Op::Attach(0, "a", 50, 15), Op::Windows]);
    for args in [
        wv(&["resizew", "-t", "a:0", "-x", "30", "-y", "10"]),
        wv(&["resizew", "-t", "a:0", "-L", "5"]),
        wv(&["resizew", "-t", "a:0", "-R"]),
        wv(&["resizew", "-t", "a:0", "-U", "3"]),
        wv(&["resizew", "-t", "a:0", "-D", "20"]),
        wv(&["resizew", "-t", "a:0", "-L", "100"]),
        wv(&["resizew", "-t", "a:0", "-A"]),
        wv(&["resizew", "-t", "a:1", "-a"]),
    ] {
        ops.extend([Op::Run(args), Op::Windows]);
    }
    ops.extend([
        Op::Winch("a:0"),
        Op::Resize(0, 60, 20),
        Op::Windows,
        Op::Run(&["setw", "-t", "a:0", "window-size", "latest"]),
        Op::Windows,
        Op::Run(&["selectw", "-t", "a:1"]),
        Op::Run(&["selectw", "-t", "a:0"]),
        Op::Windows,
        Op::Winch("a:0"),
        Op::Run(&["resizew", "-t", "a:0", "-x", "0"]),
        Op::Run(&["resizew", "-t", "a:0", "-y", "10001"]),
        Op::Run(&["resizew", "-t", "a:0", "-x", "abc"]),
        Op::Run(&["resizew", "-t", "a:0", "0"]),
        Op::Run(&["resizew", "-t", "a:0", "-L", "x"]),
        Op::Run(&["resizew", "-t", "nosuch"]),
        Op::Windows,
    ]);
    sizing(&ops);
}

/// reviewer-23 `rv_zoom` (parked `minor_extra_sigwinch_to_split_panes_on`):
/// a split pane is created at the window's size and its cell's size is
/// queued (window.c:1156, 1702-1740), so sending it starts the 250 ms
/// resize timer. The size an attach brings waits for that timer
/// (server-client.c:1984-2041), and a zoom inside it replaces it: the
/// zoomed pane hears of both changes once.
///
/// The attach and the zoom must land inside the 250 ms timer that the
/// split's first size to %0 starts, which under load they sometimes cannot,
/// for tmux 3.8 as much as for us. The script therefore waits until both
/// shells have their traps (a SIGWINCH before that is lost) and %0 has heard
/// the split (the timer is running), marks the time before the split, and
/// requires the zoom within 200 ms of it: a slower run is void and repeated
/// ([`Op::Within`]), never compared (task `flake_resize_timer_window`).
#[test]
fn first_attach_after_split_waits_for_the_resize_timer() {
    let mut split = vec!["splitw", "-h", "-t", "a"];
    split.extend(WINCH);
    let mut new = vec!["new", "-d", "-s", "a", "-n", "w"];
    new.extend(WINCH);
    sizing(&[
        Op::RunNow(wv(&new)),
        Op::WaitPane("%0", "P"),
        Op::Mark,
        Op::RunNow(wv(&split)),
        Op::WaitPane("%0", "W1."),
        Op::WaitPane("%1", "P"),
        Op::AttachNow(0, "a", 40, 10),
        Op::RunNow(&["resize-pane", "-Z", "-t", "a"]),
        Op::Within(200),
        Op::Winch("%0"),
        Op::Winch("%1"),
        Op::Run(&["resize-pane", "-Z", "-t", "a"]),
        Op::Winch("%0"),
        Op::Winch("%1"),
    ]);
}

/// Entering the alternate screen flushes a pane's queued resize at once
/// (`screen_write_alternateon`, screen-write.c:3157-3166); leaving it does not.
/// The pane resizes twice, so the second size waits on the 250 ms resize
/// timer, then switches screens. The script records whether a SIGWINCH came
/// within one `sleep 0.03` of the switch. To test leaving, the pane enters
/// the alternate screen first, before the resizes.
///
/// Every step waits for the state it needs, so the switch comes as soon
/// after the second resize as the host allows: the attach's own size (the
/// status line takes a row) reached the script, which prints `S1`, and its
/// timer ran out; the client shows the first size (`W61` in the status
/// line: the server applied it to the pane at once, which starts the timer)
/// before the second is sent, then the second (`W62`: queued) before the
/// harness releases `go`; the script polls for `go` without a fork once it
/// has had both signals. (Polling with `sleep 0.01` forks and execs each
/// time, 20-30 ms on macOS, and waiting for the second size with a CLI
/// `display` took longer: the switch and the script's 30 ms window then
/// ran past the timer's expiry, so leaving never looked SLOW on a macOS
/// runner.)
///
/// What is left hangs on the 250 ms timer, for tmux 3.8 as much as for us:
/// a loaded host can still be slow enough for its expiry to fall into the
/// window, or the switch to come after it. A miss lands on the other
/// answer, so a run that shows the wrong one is repeated: the behaviour
/// holds if some run in `TRIES` shows `want`. A run in which the timer
/// could have fired first, which would show FAST for any sequence, is
/// `VOID.`, never an answer: the script did not see exactly two resize
/// signals before it switched, or the harness released `go` over
/// `GO_WITHIN` after it sent the first resize (before the timer started).
/// What is left is the 30 ms after a switch that the timer's expiry must
/// fall into by chance: a binary that does not flush on entering shows FAST
/// only then (task `flake_resize_timer_window`).
fn alternate_flush(
    bin: &std::path::Path,
    before: &'static str,
    seq: &'static str,
    go_delay: Duration,
) -> String {
    const GO_WITHIN: Duration = Duration::from_millis(150);
    let script = format!(
        "w=0; trap 'w=$((w+1))' WINCH; printf '{before}P '; \
         while [ $w -lt 2 ]; do \
         if [ $w -eq 1 ] && [ -z \"$a\" ]; then a=1; printf 'S1 '; fi; sleep 0.01; done; \
         while [ ! -e go ]; do :; done; n=$w; printf '{seq}'; \
         sleep 0.03; \
         if [ $n -ne 2 ]; then printf 'VOID.'; \
         elif [ $w -gt $n ]; then printf 'FAST.'; else printf 'SLOW.'; fi; \
         sleep 100000 & while :; do wait; done"
    );
    let w = World::new(bin.to_path_buf());
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let cmd = format!("cd {} && {script}", dir.path().display());
    assert!(
        w.cli(&[
            "new", "-d", "-s", "a", "-x", "60", "-y", "20", "sh", "-c", &cmd
        ])
        .status
        .success()
    );
    assert!(
        w.cli(&["set", "-g", "status-right", "W#{client_width}"])
            .status
            .success()
    );
    let shown = || {
        let o = w.cli(&["capture-pane", "-p", "-t", "a"]);
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let mut a = w.attach_sized(&["attach", "-t", "a"], 60, 20);
    common::wait("the attach's size at the script", || shown().contains("S1"));
    // The timer the attach's size started (250 ms) runs out, so the first
    // resize is applied at once.
    thread::sleep(Duration::from_millis(400));
    let resized = Instant::now();
    a.resize(61, 20);
    a.wait(|a| status_row(a).ends_with("W61"));
    a.resize(62, 20);
    a.wait(|a| status_row(a).ends_with("W62"));
    thread::sleep(go_delay);
    let late = resized.elapsed() > GO_WITHIN;
    std::fs::write(&go, b"").unwrap();
    let mut answer = String::new();
    common::wait("the script's answer", || {
        answer = shown();
        ["VOID.", "FAST.", "SLOW."]
            .iter()
            .any(|v| answer.contains(v))
    });
    if late {
        format!("{answer} VOID.")
    } else {
        answer
    }
}

/// Every binary must show `want` in some run of [`alternate_flush`].
fn alternate_flush_shows(before: &'static str, seq: &'static str, want: &str) {
    const TRIES: usize = 10;
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let answers: Vec<String> = (0..TRIES)
            .map(|_| alternate_flush(&bin, before, seq, Duration::ZERO))
            .filter(|a| !a.contains("VOID."))
            .collect();
        let shown = answers.iter().filter(|a| a.contains(want)).count();
        assert!(
            shown > 0 && shown * 2 >= answers.len(),
            "{want} shown in {shown} of {} non-void runs (of {TRIES}) of {}",
            answers.len(),
            bin.display()
        );
    });
}
#[test]
fn entering_the_alternate_screen_flushes_resizes() {
    alternate_flush_shows("", "\\033[?1049h", "FAST.");
}
#[test]
fn leaving_the_alternate_screen_waits_for_the_timer() {
    alternate_flush_shows("\\033[?1049h", "\\033[?1049l", "SLOW.");
}
/// A switch that is not to the alternate screen, released while the resize
/// timer is still running or after it has fired, is void. Released at
/// 400 ms the timer has fired before the switch, so nothing can come after
/// it: not FAST either. Released at 200 ms the timer's expiry (250 ms) can
/// fall into the script's window after the switch (its `sleep 0.03`; on a
/// macOS runner each fork and exec of `sleep` takes 20-30 ms more), so the
/// script may print FAST: the expiry, not a flush, and that is why such a
/// run is VOID (CI check-macos on 0831f68 and 69d90321).
#[test]
fn a_late_release_is_void_not_fast() {
    par::each(&bins(), |bin| {
        for delay in [200, 400] {
            let shown = alternate_flush(bin, "", "\\033[m", Duration::from_millis(delay));
            assert!(shown.contains("VOID."), "{delay} ms: {shown:?}");
            if delay > 250 {
                assert!(!shown.contains("FAST."), "{delay} ms: {shown:?}");
            }
        }
    });
}

/// The OSC 52 sequences in `text`, in order.
fn osc52(text: &str) -> Vec<String> {
    text.match_indices("\x1b]52;")
        .map(|(at, _)| {
            let rest = &text[at..];
            let end = rest.find('\x07').map_or(rest.len(), |e| e + 1);
            rest[..end].escape_debug().to_string()
        })
        .collect()
}

/// `set-buffer -w` and `load-buffer -w` send the data to the target
/// client's clipboard with OSC 52 (`tty_set_selection`, tty.c:2149-2166),
/// whatever `set-clipboard` says (cmd-set-buffer.c:127-128,
/// cmd-load-buffer.c:80-83); `load-buffer -` from stdin too; plain
/// `set-buffer` sends nothing; a terminal without `Ms` gets nothing.
#[test]
fn set_and_load_buffer_w_send_osc52() {
    let mut results = Vec::new();
    for bin in bins() {
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "set-clipboard", "off"]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let file = w.home.path().join("f");
        std::fs::write(&file, b"from file\xff").unwrap();
        let mut seen = Vec::new();
        for args in [
            &["setb", "plain"][..],
            &["setb", "-w", "hello-off"],
            &["setb", "-a", "-w", "-b", "buffer0", "!"],
            &["loadb", "-w", "-b", "f", file.to_str().unwrap()],
        ] {
            let out = w.cli(args);
            seen.push(format!(
                "{} exit {:?}",
                args[..2].join(" "),
                out.status.code()
            ));
        }
        let mut child = Command::new(&w.bin)
            .args(w.args())
            .args(["loadb", "-w", "-"])
            .env_clear()
            .envs(w.env())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"stdin").unwrap();
        seen.push(format!("loadb - exit {:?}", child.wait().unwrap().code()));
        a.wait(|a| osc52(&a.text()).len() >= 4);
        thread::sleep(Duration::from_millis(200));
        seen.extend(osc52(&a.text()));
        results.push(seen);

        // Ms removed: nothing is sent, the buffer is still set.
        let w = World::new(bin);
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "terminal-overrides", "xterm*:Ms@"]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let out = w.cli(&["setb", "-w", "x"]);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(out.status.code(), Some(0));
        assert!(osc52(&a.text()).is_empty(), "{:?}", a.text());
    }
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(
        results[0][5..],
        [
            r"\u{1b}]52;;aGVsbG8tb2Zm\u{7}",
            // buffer0 is `plain`: -a -w sends the whole buffer.
            r"\u{1b}]52;;cGxhaW4h\u{7}",
            r"\u{1b}]52;;ZnJvbSBmaWxl/w==\u{7}",
            r"\u{1b}]52;;c3RkaW4=\u{7}",
        ]
    );
}

/// The copy commands send what they copy to the clipboard of the clients
/// showing the pane (`window_copy_copy_buffer`, window-copy.c:6096-6123):
/// the pipe ones too, with the selection as the data, when `set-clipboard`
/// is not off and no `-C` is given; `append-selection` sends only what it
/// copied, and the pipe's job still runs with `set-clipboard off`.
#[test]
fn copy_pipe_sends_osc52() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        w.cli(&[
            "new",
            "-d",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "printf 'abcdef\\nghijkl\\n'; exec cat",
        ]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let out = w.home.path().join("piped");
        let sink = format!("cat > {}", out.display());
        let mut seen = Vec::new();
        let mut step = |clip: &str, cmd: &[&str]| {
            w.cli(&["set", "-s", "set-clipboard", clip]);
            w.cli(&["copy-mode", "-t", "a"]);
            for k in ["history-top", "start-of-line", "begin-selection"] {
                w.cli(&["send-keys", "-t", "a", "-X", k]);
            }
            w.cli(&["send-keys", "-t", "a", "-X", "-N", "3", "cursor-right"]);
            let mut full = vec!["send-keys", "-t", "a", "-X"];
            full.extend_from_slice(cmd);
            let label = format!("{clip} {}", cmd[0]);
            seen.push(format!("{label} exit {:?}", w.cli(&full).status.code()));
            w.cli(&["send-keys", "-t", "a", "-X", "cancel"]);
        };
        step("on", &["copy-pipe-and-cancel", &sink]);
        step("off", &["copy-pipe-and-cancel", &sink]);
        step("external", &["copy-pipe-and-cancel", "-C", &sink]);
        step("on", &["copy-pipe-no-clear", "cat >/dev/null", "pre"]);
        step("on", &["pipe", "cat >/dev/null"]);
        step("on", &["copy-selection-and-cancel"]);
        // Three copies send the selection (the last one last, so one the
        // others should not have sent would be in by then), and the pipes'
        // jobs write it.
        a.wait(|a| osc52(&a.text()).len() >= 3);
        let piped = common::wait_for(
            "the pipe's job",
            || std::fs::read_to_string(&out).map_err(|e| e.to_string()),
            |t| t.as_deref() == Ok("abc"),
        );
        seen.extend(osc52(&a.text()));
        seen.push(format!("piped {piped:?}"));
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    // abc: on (pipe), on (pipe-no-clear), on (copy-selection).
    assert_eq!(
        results[0][6..],
        [
            r"\u{1b}]52;;YWJj\u{7}",
            r"\u{1b}]52;;YWJj\u{7}",
            r"\u{1b}]52;;YWJj\u{7}",
            "piped Ok(\"abc\")".to_owned().as_str(),
        ]
    );
}

/// The owner's copy-mode-vi bindings (`~/dotfiles/tmux/.tmux.conf`
/// 137-143) typed on an attached client: `v` begins a selection, `C-v`
/// makes it a rectangle, `y` copies it and leaves copy mode; the rectangle
/// takes the same columns of each line. `M-Up`/`M-Down` (previous-prompt,
/// next-prompt) are bound; [`owner_prompt_jumps`] types them.
#[test]
fn owner_copy_mode_vi_bindings() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "printf 'abcdef\\nghijkl\\nmnopqr\\n'; exec cat",
        ]);
        a.wait(|_| display(&w, "#{cursor_y}") == "3");
        for line in [
            "setw -g mode-keys vi",
            "bind -T copy-mode-vi v send -X begin-selection",
            "bind -T copy-mode-vi y send -X copy-selection-and-cancel",
            "bind -T copy-mode-vi C-v send -X rectangle-toggle",
            "bind -T copy-mode-vi M-Up send -X previous-prompt",
            "bind -T copy-mode-vi M-Down send -X next-prompt",
        ] {
            let args: Vec<&str> = line.split(' ').collect();
            assert!(w.cli(&args).status.success(), "{line}");
        }
        for (k, cmd) in [("M-Up", "previous-prompt"), ("M-Down", "next-prompt")] {
            let out = w.cli(&["list-keys", "-T", "copy-mode-vi", k]);
            let line = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(
                line.ends_with(&format!("send-keys -X {cmd}\n")),
                "{k}: {line}"
            );
        }
        // Into copy mode, to the top left, then `l` once.
        a.keys(b"\x02[");
        a.wait(|_| display(&w, "#{pane_in_mode}") == "1");
        a.keys(b"ggl");
        a.wait(|_| display(&w, "#{copy_cursor_x},#{copy_cursor_y}") == "1,0");
        a.keys(b"v");
        a.wait(|_| display(&w, "#{selection_active}") == "1");
        a.keys(b"\x16");
        a.wait(|_| display(&w, "#{rectangle_toggle}") == "1");
        a.keys(b"jll");
        a.wait(|_| display(&w, "#{copy_cursor_x},#{copy_cursor_y}") == "3,1");
        // The selected cells are drawn in mode-style (yellow background).
        a.wait(|a| {
            let s = vtmux_vt::snapshot(&a.screen());
            let yellow = |x| s.cell(x, 1).map(|c| c.style.bg) == Some(vtmux_vt::Color::Palette(3));
            (1..4).all(yellow) && !yellow(0) && !yellow(4)
        });
        a.keys(b"y");
        a.wait(|_| display(&w, "#{pane_in_mode}") == "0");
        let buffer = w.cli(&["show-buffer"]);
        assert_eq!(String::from_utf8_lossy(&buffer.stdout), "bcd\nhij");
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// The owner's `M-Up`/`M-Down` (previous-prompt, next-prompt) typed on an
/// attached client over a shell that marks its prompts the way the
/// owner's zsh does (`~/dotfiles/zsh/.zsh/tools.zsh`: OSC 133;A in
/// PROMPT, 133;C from preexec), against tmux 3.8 and vtmux.
#[test]
fn owner_prompt_jumps() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "a() { printf '\\033]133;A\\007~ > '; }; \
             a; printf 'echo hi\\n\\033]133;C\\007hi\\n'; \
             a; printf 'true\\n\\033]133;C\\007'; \
             a; printf 'ls\\n\\033]133;C\\007x\\ny\\n'; a; exec cat",
        ]);
        a.wait(|_| display(&w, "#{cursor_y}") == "6");
        for line in [
            "setw -g mode-keys vi",
            "bind -T copy-mode-vi M-Up send -X previous-prompt",
            "bind -T copy-mode-vi M-Down send -X next-prompt",
        ] {
            let args: Vec<&str> = line.split(' ').collect();
            assert!(w.cli(&args).status.success(), "{line}");
        }
        a.keys(b"\x02[");
        a.wait(|_| display(&w, "#{pane_in_mode}") == "1");
        let at = |w: &World| display(w, "#{copy_cursor_y} #{copy_cursor_line}");
        // M-Up (CSI 1;3A) from the last prompt: the prompt above, then
        // the one above that; M-Down back down.
        a.keys(b"\x1b[1;3A");
        a.wait(|_| at(&w) == "3 ~ > ls");
        a.keys(b"\x1b[1;3A");
        a.wait(|_| at(&w) == "2 ~ > true");
        a.keys(b"\x1b[1;3A\x1b[1;3A");
        a.wait(|_| at(&w) == "0 ~ > echo hi");
        a.keys(b"\x1b[1;3B");
        a.wait(|_| at(&w) == "2 ~ > true");
        a.keys(b"q");
        a.wait(|_| display(&w, "#{pane_in_mode}") == "0");
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// Two clients on session `a`, one on `b`, and what each does after
/// `act` ran: `alive` or `exit N`, so both servers can be compared.
struct Pair {
    w: World,
    clients: Vec<Attached>,
    names: Vec<String>,
}

impl Pair {
    /// `extra` clients are attached to `a`, then one to `b`; every client
    /// is named by its tty.
    fn new(bin: PathBuf, third: bool) -> Self {
        let w = World::new(bin);
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["new", "-d", "-s", "b", "-n", "bw", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        let mut clients = Vec::new();
        for target in ["a", "a", "b"].into_iter().take(if third { 3 } else { 2 }) {
            clients.push(w.attach(&["attach", "-t", target]));
            let want = clients.len();
            clients[want - 1].wait(|_| {
                w.cli(&["lsc", "-F", "x"])
                    .stdout
                    .split(|&b| b == b'\n')
                    .count()
                    > want
            });
        }
        let out = w.cli(&["lsc", "-F", "#{client_name}"]);
        let names = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        Self { w, clients, names }
    }

    /// Wait for `exits` clients to exit, then a while longer for one that
    /// should not, then report each.
    fn report(&mut self, exits: usize) -> Vec<String> {
        common::wait(&format!("{exits} clients to exit"), || {
            self.clients.iter_mut().filter_map(Attached::status).count() >= exits
        });
        thread::sleep(Duration::from_millis(600));
        self.clients
            .iter_mut()
            .map(|c| match c.status() {
                None => "alive".to_owned(),
                Some(code) => {
                    let text = c.text();
                    let tail = text.rsplit("\x1b[?1049l").next().unwrap_or("");
                    format!("exit {code} {:?}", strip_escapes(tail).trim())
                }
            })
            .collect()
    }
}

/// `text` without CSI sequences (the teardown's mode resets).
fn strip_escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// What [`Pair`]'s three clients see after `act`, of which `exits` exit.
fn pair_results(exits: usize, act: impl Fn(&mut Pair) -> Vec<String>) -> Vec<Vec<String>> {
    let results: Vec<_> = bins()
        .into_iter()
        .map(|bin| {
            let mut p = Pair::new(bin, true);
            let mut seen = act(&mut p);
            seen.extend(p.report(exits));
            seen
        })
        .collect();
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    results
}

fn run_line(p: &Pair, args: &[&str]) -> String {
    let out = p.w.cli(args);
    format!(
        "rc={:?} {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// cmd-detach-client.c: `-a` detaches every client but the caller, here
/// the one that pressed the key bound to it.
#[test]
fn detach_client_a_keeps_the_caller() {
    let r = pair_results(2, |p| {
        p.w.cli(&["bind", "-n", "F5", "detach-client", "-a"]);
        p.clients[0].keys(b"\x1b[15~");
        Vec::new()
    });
    assert!(r[0][0].starts_with("alive"), "{:?}", r[0]);
    assert!(r[0][1].starts_with("exit 0"), "{:?}", r[0]);
    assert!(r[0][2].starts_with("exit 0"), "{:?}", r[0]);
}

/// `-a -t`: every client but the named one, whatever its session.
#[test]
fn detach_client_a_with_target() {
    let r = pair_results(2, |p| {
        let name = p.names[1].clone();
        vec![run_line(p, &["detach-client", "-a", "-t", &name])]
    });
    assert!(r[0][1].starts_with("exit 0"), "{:?}", r[0]);
    assert_eq!(r[0][2], "alive");
    assert!(r[0][3].starts_with("exit 0"), "{:?}", r[0]);
}

#[test]
fn detach_client_t_names_one_client() {
    let r = pair_results(1, |p| {
        let name = p.names[1].clone();
        let short = format!("{}:", name.trim_start_matches("/dev/"));
        vec![
            run_line(p, &["detach-client", "-t", "nope"]),
            run_line(p, &["detach-client", "-t", &short]),
        ]
    });
    assert_eq!(r[0][0], "rc=Some(1) can't find client: nope");
    assert_eq!(
        &r[0][2..],
        ["alive", "exit 0 \"[detached (from session a)]\"", "alive"]
    );
}

/// `-s`: every client on the session, the others stay.
#[test]
fn detach_client_s_detaches_a_session() {
    let r = pair_results(2, |p| {
        vec![
            run_line(p, &["detach-client", "-s", "nosuch"]),
            run_line(p, &["detach-client", "-s", "a"]),
        ]
    });
    assert!(r[0][2].starts_with("exit 0"), "{:?}", r[0]);
    assert!(r[0][3].starts_with("exit 0"), "{:?}", r[0]);
    assert_eq!(r[0][4], "alive");
}

/// `-P`: the client says so and sends SIGHUP to its parent. The client
/// runs under a shell that records the hangup.
#[test]
fn detach_client_p_hangs_up_the_parent() {
    let r: Vec<_> = bins()
        .into_iter()
        .map(|bin| {
            let w = World::new(bin.clone());
            w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
            let mark = w.home.path().join("hup");
            let script = format!(
                "trap 'echo HUP > {}' HUP; {} -L {} -f /dev/null attach -t a; echo back",
                mark.display(),
                bin.display(),
                w.label
            );
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", &script]);
            let mut a = w.spawn_attached(cmd, 40, 10, &[]);
            a.wait(|_| w.cli(&["lsc"]).stdout.len() > 1);
            let before = run_line_w(&w, &["detach-client", "-t", "nope"]);
            let out = run_line_w(&w, &["detach-client", "-P"]);
            a.exited(0);
            a.wait(|a| a.text().contains("[detached and SIGHUP (from session a)]"));
            // The shell's trap writes the mark as it gets the hangup.
            let hup = common::wait_for(
                "the parent's HUP trap",
                || std::fs::read_to_string(&mark).ok(),
                |m| m.as_deref().is_some_and(|m| m.ends_with('\n')),
            );
            (before, out, hup)
        })
        .collect();
    assert_eq!(r[0], r[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(r[0].2.as_deref(), Some("HUP\n"));
}

fn run_line_w(w: &World, args: &[&str]) -> String {
    let out = w.cli(args);
    format!(
        "rc={:?} {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// `-E`: the client is replaced by `$SHELL -c command` instead of
/// detaching: no message, the command's own exit status, `SHELL` set.
#[test]
fn detach_client_e_runs_a_command_in_place_of_the_client() {
    let r = pair_results(1, |p| {
        let name = p.names[1].clone();
        vec![run_line(
            p,
            &[
                "detach-client",
                "-E",
                "echo ran:$SHELL; exit 7",
                "-t",
                &name,
            ],
        )]
    });
    assert_eq!(r[0][1], "alive");
    assert_eq!(r[0][2], "exit 7 \"ran:/bin/sh\"");
    assert_eq!(r[0][3], "alive");
    // `-a` and `-s` take `-E` too.
    let r = pair_results(2, |p| {
        let name = p.names[0].clone();
        vec![run_line(
            p,
            &["detach-client", "-a", "-E", "echo ran; exit 3", "-t", &name],
        )]
    });
    assert_eq!(&r[0][1..], ["alive", "exit 3 \"ran\"", "exit 3 \"ran\""]);
    let r = pair_results(2, |p| {
        vec![run_line(
            p,
            &["detach-client", "-s", "a", "-E", "echo ran; exit 4"],
        )]
    });
    assert_eq!(&r[0][1..], ["exit 4 \"ran\"", "exit 4 \"ran\"", "alive"]);
}

/// `history-file` (cfg.c:59, server.c:261, prompt-history.c): the server
/// writes `type:line` lines when it exits and reads them once the config
/// has run, on both servers.
#[test]
fn history_file_is_saved_at_exit_and_loaded_after_the_config() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let file = w.home.path().join("hist");
        let conf = w.home.path().join("c.conf");
        std::fs::write(&conf, format!("set -g history-file {}\n", file.display())).unwrap();
        let conf = conf.to_str().unwrap();
        let mut a = w.attach(&["-f", conf, "new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        a.keys(b"\x02:");
        a.wait(|a| status_row(a).starts_with(':'));
        a.keys(b"set -g @h one\r");
        a.wait(|_| w.cli(&["show", "-gv", "@h"]).stdout == b"one\n");
        assert!(w.cli(&["kill-server"]).status.success());
        a.exited(1);
        // Written as the server exits: wait for the whole line.
        common::wait("the history file", || {
            std::fs::read_to_string(&file).is_ok_and(|t| t.ends_with('\n'))
        });
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "command:set -g @h one\n",
            "{}",
            w.bin.display()
        );
        let out = w.cli(&[
            "-f",
            conf,
            "new",
            "-d",
            "-s",
            "b",
            ";",
            "show-prompt-history",
        ]);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "History for command:\n\n1: set -g @h one\n\nHistory for search:\n\n\n",
            "{}",
            w.bin.display()
        );
        assert!(w.cli(&["kill-server"]).status.success());
    });
}

/// `prompt_load_history` (prompt-history.c:79-106) reads lines as bytes:
/// a line that is not UTF-8 is listed as it is by `show-prompt-history`
/// and written back unchanged when the server exits, on both servers.
#[test]
fn history_file_keeps_lines_that_are_not_utf8() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let file = w.home.path().join("hist");
        let data: &[u8] = b"command:display \xff\xfe\nsearch:caf\xe9\n";
        std::fs::write(&file, data).unwrap();
        let conf = w.home.path().join("c.conf");
        std::fs::write(&conf, format!("set -g history-file {}\n", file.display())).unwrap();
        let conf = conf.to_str().unwrap();
        let out = w.cli(&[
            "-f",
            conf,
            "new",
            "-d",
            "-s",
            "b",
            "cat",
            ";",
            "show-prompt-history",
        ]);
        assert_eq!(
            out.stdout,
            b"History for command:\n\n1: display \xff\xfe\n\nHistory for search:\n\n1: caf\xe9\n\n",
            "{}",
            w.bin.display()
        );
        std::fs::remove_file(&file).unwrap();
        assert!(w.cli(&["kill-server"]).status.success());
        common::wait("the history file", || {
            std::fs::read(&file).is_ok_and(|t| t.ends_with(b"\n") && t.len() == data.len())
        });
        assert_eq!(std::fs::read(&file).unwrap(), data, "{}", w.bin.display());
    });
}

/// A command client running `confirm-before` waits for the answer on the
/// attached client and exits 0 when it confirmed, 1 when not
/// (cmd-confirm-before.c:143-149). `command-prompt` waits too, and the
/// commands it makes run in the command client's batch, so their output
/// goes to its stdout (cmd-command-prompt.c:259-262).
#[test]
fn waiting_prompts_answer_the_command_client() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let spawn = |args: &[&str]| {
            Command::new(&bin)
                .args(w.args())
                .args(args)
                .env_clear()
                .envs(w.env())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut answers = Vec::new();
        for key in [&b"y"[..], b"n", b"\x1b"] {
            let child = spawn(&["confirm-before", "-p", "ok?", "display -p yes"]);
            a.wait(|a| status_row(a).contains("ok?"));
            a.keys(key);
            let out = child.wait_with_output().unwrap();
            answers.push((
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            ));
            a.wait(|a| !status_row(a).contains("ok?"));
        }
        assert_eq!(
            answers,
            [
                (Some(0), "yes\n".to_owned()),
                (Some(1), String::new()),
                (Some(1), String::new())
            ],
            "{}",
            bin.display()
        );
        let child = spawn(&["command-prompt", "-p", "say", "display -p 'got %%'"]);
        a.wait(|a| status_row(a).contains("say"));
        a.keys(b"hi\r");
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned()
            ),
            (Some(0), "got hi\n".to_owned()),
            "{}",
            bin.display()
        );
    });
}

/// Cells a stream of terminal output writes into the rectangle `(x, y, w, h)`
/// after the first `skip` bytes: printed characters and erases (ECH, EL),
/// counted by where the cursor is when they happen, even when they rewrite
/// what is already there (a diff of the screen would miss those).
fn writes_into(bytes: &[u8], skip: usize, size: (u16, u16), rect: (u16, u16, u16, u16)) -> usize {
    let mut term = PaneTerm::new(size.0, size.1, 0);
    term.feed(&bytes[..skip]);
    let inside = |col: u16, row: u16| {
        (rect.0..rect.0 + rect.2).contains(&col) && (rect.1..rect.1 + rect.3).contains(&row)
    };
    let text = String::from_utf8_lossy(&bytes[skip..]).into_owned();
    let chars: Vec<char> = text.chars().collect();
    let mut writes = 0;
    let mut at = 0;
    while at < chars.len() {
        let mut buf = [0; 4];
        let ch = chars[at];
        let (col, row) = term.cursor();
        if ch == '\x1b' && chars.get(at + 1) == Some(&'[') {
            // CSI: parameters, then a final byte in 0x40..=0x7e.
            let mut end_at = at + 2;
            while end_at < chars.len() && !('\x40'..='\x7e').contains(&chars[end_at]) {
                end_at += 1;
            }
            let params: String = chars[at + 2..end_at].iter().collect();
            let n: u16 = params
                .trim_start_matches(|c: char| !c.is_ascii_digit())
                .split(';')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(1);
            match chars.get(end_at) {
                Some('X') => writes += (col..col + n).filter(|&c| inside(c, row)).count(),
                Some('K') => {
                    let range = match params.as_str() {
                        "1" => 0..col + 1,
                        "2" => 0..size.0,
                        _ => col..size.0,
                    };
                    writes += range.filter(|&c| inside(c, row)).count();
                }
                _ => {}
            }
            let end = (end_at + 1).min(chars.len());
            let seq: String = chars[at..end].iter().collect();
            term.feed(seq.as_bytes());
            at = end;
        } else if ch == '\x1b' && chars.get(at + 1) == Some(&']') {
            // OSC: up to BEL or ST.
            let mut end_at = at + 2;
            while end_at < chars.len() && chars[end_at] != '\x07' && chars[end_at] != '\x1b' {
                end_at += 1;
            }
            let end = (if chars.get(end_at) == Some(&'\x1b') {
                end_at + 2
            } else {
                end_at + 1
            })
            .min(chars.len());
            let seq: String = chars[at..end].iter().collect();
            term.feed(seq.as_bytes());
            at = end;
        } else if ch.is_control() {
            term.feed(ch.encode_utf8(&mut buf).as_bytes());
            at += 1;
        } else {
            writes += usize::from(inside(col, row));
            term.feed(ch.encode_utf8(&mut buf).as_bytes());
            at += 1;
        }
    }
    writes
}

/// tty.c:1425-1455, 2268-2270: tmux trims pane draws to the cells outside
/// a popup, so pane output never lands in the popup. What it writes there
/// are its own repaints of the popup, on every full redraw of the client
/// (here the start timer, tty.c `tty_start_timer_callback`, 5 s after the
/// attach, which lands inside the flood; 72 border writes in a 3000-line
/// flood when it did). vtmux composes the popup into one frame and writes
/// nothing there unless the popup itself changes.
#[test]
fn pane_flood_under_a_popup_writes_nothing_into_it() {
    const SIZE: (u16, u16) = (80, 24);
    // x, y, w, h of the popup on the client's screen.
    const RECT: (u16, u16, u16, u16) = (30, 5, 30, 10);
    // Output every 10 ms for as long as the pane lives.
    let flood = "i=0; while :; do seq $i $((i+40)); i=$((i+1)); sleep 0.01; done";
    let counts = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let start = Instant::now();
        let a = w.attach_sized(
            &["new", "-s", "a", "-n", "w", "sh", "-c", flood],
            SIZE.0,
            SIZE.1,
        );
        a.wait(|a| pane_text(a).contains("[a] 0:w"));
        // A CLI display-popup waits until the popup closes (CMD_RETURN_WAIT).
        let mut popup = Command::new(&w.bin)
            .args(w.args())
            .args([
                "display-popup",
                "-t",
                "a",
                "-w",
                "30",
                "-h",
                "10",
                "-x",
                "30",
                "-y",
                "15",
            ])
            .args(["-T", "popup", "exec cat"])
            .env_clear()
            .envs(w.env())
            .spawn()
            .unwrap();
        a.wait(|a| pane_text(a).contains("popup"));
        thread::sleep(Duration::from_millis(500));
        let skip = a.bytes.lock().unwrap().len();
        // Past the start timer (5 s) with the flood still running: wait
        // for the state, not a fixed time. A slow runner (or frame
        // coalescing) delivers the bytes later; bounded at 30 s.
        let deadline = Instant::now() + Duration::from_secs(30);
        while (start.elapsed() < Duration::from_millis(7500)
            || a.bytes.lock().unwrap().len() <= skip + 20_000)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(50));
        }
        let bytes = a.bytes.lock().unwrap().clone();
        assert!(
            bytes.len() > skip + 20_000,
            "the flood is running: {} {skip}",
            bytes.len()
        );
        // The popup is intact at the end.
        let screen = pane_text(&a);
        let rows: Vec<&str> = screen.lines().collect();
        let row = |y: u16| -> String {
            rows[usize::from(y)]
                .chars()
                .skip(usize::from(RECT.0))
                .take(usize::from(RECT.2))
                .collect()
        };
        assert!(row(RECT.1).starts_with('┌'), "{screen}");
        assert!(row(RECT.1 + RECT.3 - 1).starts_with('└'), "{screen}");
        let count = writes_into(&bytes, skip, SIZE, RECT);
        let _ = w.cli(&["display-popup", "-C", "-t", "a"]);
        let _ = popup.wait();
        count
    });
    eprintln!(
        "writes into the popup: vtmux {}, reference {}",
        counts[0], counts[1]
    );
    assert_eq!(counts[0], 0, "vtmux wrote into the popup during the flood");
    assert!(
        counts[1] > 0,
        "the reference repaints its popup during a flood"
    );
}

/// The client names `list-clients` gives, session by session.
fn client_name(w: &World, session: &str) -> String {
    let out = w.cli(&["lsc", "-t", session, "-F", "#{client_name}"]);
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// cmd-switch-client.c:48-163 with `CMD_CLIENT_CFLAG`: `-c` picks the client
/// that moves (by name or tty, `/dev/` optional, a trailing colon dropped)
/// and the other stays; an unknown name is an error before anything else;
/// `-F` is a flag that does nothing (3.8 reads nothing from it).
#[test]
fn switch_client_c_moves_the_named_client() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["new", "-d", "-s", "b", "-n", "bw", "cat"]);
        w.cli(&["new", "-d", "-s", "c", "-n", "cw", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let b = w.attach(&["attach", "-t", "b"]);
        b.wait(|b| status_row(b).contains("[b]"));
        let (na, nb) = (client_name(&w, "a"), client_name(&w, "b"));
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let run = |args: &[&str]| {
            let out = w.cli(args);
            // Client names are ttys, which differ run to run.
            let args = format!("{args:?}")
                .replace(&na, "<A>")
                .replace(&nb, "<B>")
                .replace(nb.trim_start_matches("/dev/"), "<B>");
            seen.borrow_mut().push(format!(
                "{args} exit {:?} out {:?} err {:?}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        };
        run(&["switch-client", "-c", &na, "-t", "c"]);
        a.wait(|a| status_row(a).contains("[c]"));
        thread::sleep(Duration::from_millis(200));
        seen.borrow_mut()
            .push(format!("{} / {}", status_row(&a), status_row(&b)));
        let short = format!("{}:", nb.trim_start_matches("/dev/"));
        run(&["switch-client", "-c", &short, "-t", "c"]);
        b.wait(|b| status_row(b).contains("[c]"));
        run(&["switch-client", "-c", "nosuch", "-t", "a"]);
        run(&["switch-client", "-c", "nosuch", "-r"]);
        // -F takes no argument: `-F x` is a stray argument.
        run(&["switch-client", "-c", &na, "-F", "x", "-t", "a"]);
        run(&["switch-client", "-c", &na, "-F", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        run(&["switch-client", "-c", &nb, "-n"]);
        run(&["switch-client", "-c", &nb, "-T", "nope"]);
        run(&["switch-client", "-c", &nb, "-T", "prefix"]);
        run(&["lsc", "-F", "#{client_session} #{client_key_table}"]);
        seen.into_inner()
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// `switch-client -r` toggles `CLIENT_READONLY|CLIENT_IGNORESIZE`
/// (cmd-switch-client.c:82-95): `#{client_readonly}` and the flag list show
/// it, keys reach neither the pane nor the key tables' commands (a binding
/// of other than read-only commands says `client is read-only`; `send-keys`
/// and `switch-client` bindings run), typing does nothing, and a second `-r`
/// restores it. A read-only client does not size windows while another
/// client without the flag is attached (resize.c:95-107).
#[test]
fn switch_client_r_makes_a_client_read_only() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["set", "-g", "display-time", "0"]);
        w.cli(&["bind", "-n", "M-d", "display-message", "ran-display"]);
        w.cli(&["bind", "-n", "M-s", "send-keys", "-l", "viabinding"]);
        w.cli(&[
            "bind",
            "-n",
            "M-m",
            "display-message",
            "one",
            ";",
            "send-keys",
            "x",
        ]);
        let mut a = w.attach_sized(&["attach", "-t", "a"], 60, 10);
        a.wait(|a| status_row(a).contains("[a]"));
        let name = client_name(&w, "a");
        let flags = |w: &World| {
            let out = w.cli(&["lsc", "-F", "#{client_readonly}|#{client_flags}"]);
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let mut seen = vec![flags(&w)];
        let out = w.cli(&["switch-client", "-c", &name, "-r"]);
        seen.push(format!("exit {:?}", out.status.code()));
        seen.push(flags(&w));
        // Typed text and bindings.
        a.keys(b"typed\r");
        thread::sleep(Duration::from_millis(300));
        a.keys(b"\x1bd");
        thread::sleep(Duration::from_millis(300));
        seen.push(status_row(&a));
        a.keys(b"\x1bs");
        a.keys(b"\x1bm");
        thread::sleep(Duration::from_millis(300));
        seen.push(status_row(&a));
        let cap = w.cli(&["capture-pane", "-p", "-t", "a"]);
        seen.push(String::from_utf8_lossy(&cap.stdout).trim().to_owned());
        // Commands from the command line: refused unless read-only ones.
        let out = w.cli(&["display-message", "-p", "no"]);
        seen.push(format!(
            "exit {:?} {:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        // The same client sends commands: a client that is not read-only
        // (this CLI client) is unaffected; the attached one stays read-only.
        let out = w.cli(&["send-keys", "-c", &name, "-t", "a", "refused", "Enter"]);
        seen.push(format!(
            "exit {:?} {:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        let out = w.cli(&["send-keys", "-c", &name, "-t", "a", "-X", "cancel"]);
        seen.push(format!(
            "exit {:?} {:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        let out = w.cli(&["send-keys", "-c", "nosuch", "-t", "a", "ok"]);
        seen.push(format!("exit {:?}", out.status.code()));
        let out = w.cli(&["switch-client", "-c", &name, "-r"]);
        seen.push(format!("exit {:?}", out.status.code()));
        seen.push(flags(&w));
        a.keys(b"back\r");
        thread::sleep(Duration::from_millis(300));
        let cap = w.cli(&["capture-pane", "-p", "-t", "a"]);
        seen.push(String::from_utf8_lossy(&cap.stdout).trim().to_owned());
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// `attach -r` starts a client read-only and `-f` sets flags before it takes
/// the session (cmd-attach-session.c:108-121), `new -f` too
/// (cmd-new-session.c:335-336).
#[test]
fn attach_r_and_f_set_client_flags() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        let a = w.attach(&["attach", "-r", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let out = w.cli(&["lsc", "-F", "#{client_readonly}|#{client_flags}"]);
        let mut seen = vec![String::from_utf8_lossy(&out.stdout).trim().to_owned()];
        drop(a);
        let w2 = World::new(bin.clone());
        w2.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w2.cli(&["set", "-g", "status-right", "R"]);
        let b = w2.attach(&[
            "attach",
            "-f",
            "ignore-size,no-detach-on-destroy",
            "-t",
            "a",
        ]);
        b.wait(|b| status_row(b).contains("[a]"));
        let out = w2.cli(&["lsc", "-F", "#{client_readonly}|#{client_flags}"]);
        seen.push(String::from_utf8_lossy(&out.stdout).trim().to_owned());
        drop(b);
        let w3 = World::new(bin.clone());
        let c = w3.attach(&["new", "-f", "read-only", "-s", "n", "-n", "w", "cat"]);
        c.wait(|c| status_row(c).contains("[n]"));
        let out = w3.cli(&["lsc", "-F", "#{client_readonly}|#{client_flags}"]);
        seen.push(String::from_utf8_lossy(&out.stdout).trim().to_owned());
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// cmd-refresh-client.c:196-284 on an attached terminal client: `-A`, `-B`
/// and `-C` are for control clients; plain `refresh-client` and `-S` redraw
/// (here observed as the status line showing a changed option), `-f` and
/// `-F` set flags, the adjustment of the pan flags is checked first, `-t`
/// names the client, and `-r` is accepted.
#[test]
fn refresh_client_on_a_terminal_client() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["set", "-g", "status-interval", "0"]);
        let a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("[a]"));
        let name = client_name(&w, "a");
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let run = |args: &[&str]| {
            let out = w.cli(args);
            // The client's name is its tty, which differs run to run.
            let args = format!("{args:?}").replace(&name, "<CLIENT>");
            seen.borrow_mut().push(format!(
                "{args} exit {:?} out {:?} err {:?}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        };
        run(&["refresh-client", "-A", "%0:on"]);
        run(&["refresh-client", "-B", "x"]);
        run(&["refresh-client", "-C", "80x24"]);
        run(&["refresh-client", "-C", "@0:80x24"]);
        run(&["refresh-client", "-t", "nosuch"]);
        run(&["refresh-client", "-t", &name, "-f", "ignore-size"]);
        run(&["lsc", "-F", "#{client_flags}"]);
        run(&["refresh-client", "-t", &name, "-F", "!ignore-size"]);
        run(&["lsc", "-F", "#{client_flags}"]);
        run(&["refresh-client", "-L", "x"]);
        run(&["refresh-client", "-U", "0"]);
        run(&["refresh-client", "-r", "%0:rgb:ffff/0000/0000"]);
        // The status line after option changes, with and without a redraw
        // being asked for (set-option already asks for one).
        w.cli(&["set", "-g", "status-left", "[L1] "]);
        thread::sleep(Duration::from_millis(300));
        seen.borrow_mut()
            .push(format!("before {}", status_row(&a).contains("L1")));
        run(&["refresh-client", "-S"]);
        a.wait(|a| status_row(a).contains("L1"));
        seen.borrow_mut()
            .push(format!("after -S {}", status_row(&a).contains("L1")));
        w.cli(&["set", "-g", "status-left", "[L2] "]);
        run(&["refresh-client"]);
        a.wait(|a| status_row(a).contains("L2"));
        seen.borrow_mut()
            .push(format!("after plain {}", status_row(&a).contains("L2")));
        seen.into_inner()
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// window-copy.c:3921-3933: a read-only client's copy mode commands that
/// are not `WINDOW_COPY_CMD_FLAG_READONLY` are refused with the status
/// message `client is read-only` and change nothing: no selection from
/// `C-Space`, no buffer or clipboard write from `M-w`
/// (`copy-pipe-and-cancel`), and `send-keys -X` with the client named by
/// `-c` refuses `begin-selection`, `clear-selection`, `cancel` and a pipe
/// while the movement commands still run. Both binaries, same script.
#[test]
fn read_only_client_cannot_run_mutating_copy_commands() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&[
            "new",
            "-d",
            "-s",
            "a",
            "-n",
            "w",
            "-x",
            "40",
            "-y",
            "8",
            "sh",
            "-c",
            "printf 'one\\ntwo\\nthree\\n'; exec cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["set", "-g", "display-time", "0"]);
        w.cli(&["set", "-g", "set-clipboard", "on"]);
        let mut a = w.attach_sized(&["attach", "-t", "a"], 40, 9);
        a.wait(|a| status_row(a).contains("[a]"));
        let name = client_name(&w, "a");
        thread::sleep(Duration::from_millis(300));
        let mut seen = Vec::new();
        let state = |w: &World| {
            let out = w.cli(&[
                "display-message", "-p", "-t", "a",
                "mode=#{pane_in_mode} sel=#{selection_present} y=#{copy_cursor_y} buffers=#{?buffer_size,yes,no}",
            ]);
            let buffers = w.cli(&["list-buffers", "-F", "#{buffer_name}"]);
            format!(
                "{} / [{}]",
                String::from_utf8_lossy(&out.stdout).trim(),
                String::from_utf8_lossy(&buffers.stdout).trim()
            )
        };
        let run = |args: &[&str]| {
            let out = w.cli(args);
            format!(
                "exit {:?} {:?}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            )
        };
        w.cli(&["switch-client", "-c", &name, "-r"]);
        w.cli(&["copy-mode", "-t", "a"]);
        seen.push(state(&w));
        // 1) C-Space (begin-selection), then Down.
        a.keys(b"\x00");
        thread::sleep(Duration::from_millis(300));
        seen.push(status_row(&a));
        a.keys(b"\x1b[B");
        thread::sleep(Duration::from_millis(300));
        seen.push(state(&w));
        // 2) M-w (copy-pipe-and-cancel).
        a.keys(b"\x1bw");
        thread::sleep(Duration::from_millis(300));
        seen.push(state(&w));
        seen.push(format!("osc52 {}", a.text().contains("\x1b]52;")));
        // 3) send-keys -X with the read-only client.
        for cmd in [
            &["begin-selection"][..],
            &["clear-selection"],
            &["copy-selection-and-cancel"],
            &["copy-pipe", "cat"],
            &["search-forward", "two"],
            &["cancel"],
        ] {
            let mut args = vec!["send-keys", "-c", name.as_str(), "-t", "a", "-X"];
            args.extend_from_slice(cmd);
            seen.push(format!("{cmd:?} {}", run(&args)));
            seen.push(state(&w));
        }
        // Movement commands are allowed.
        for cmd in [&["cursor-up"][..], &["history-top"], &["cursor-down"]] {
            let mut args = vec!["send-keys", "-c", name.as_str(), "-t", "a", "-X"];
            args.extend_from_slice(cmd);
            seen.push(format!("{cmd:?} {}", run(&args)));
            seen.push(state(&w));
        }
        // Another client (the CLI, not read-only) is not refused.
        seen.push(run(&["send-keys", "-t", "a", "-X", "begin-selection"]));
        seen.push(state(&w));
        seen.push(run(&["send-keys", "-t", "a", "-X", "cancel"]));
        seen.push(state(&w));
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    // The refusals did something visible on the reference too.
    assert!(
        results[0].iter().any(|l| l.contains("client is read-only")),
        "{:?}",
        results[0]
    );
}

/// cmd-switch-client.c:66-74: with a session (or no) target, the lookup is
/// `CMD_FIND_PREFER_UNATTACHED` (cmd-find.c:134-148): a bare
/// `switch-client -c <tty>` goes to the best session no client is attached
/// to, not the most recently active one, and when every session has a
/// client it is the most recently active. `-t` names one; `-t @N` and
/// `-t %N` pick among the sessions linking it the same way.
#[test]
fn switch_client_prefers_an_unattached_session() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        for s in ["a", "b", "c", "d"] {
            w.cli(&["new", "-d", "-s", s, "-n", "w", "cat"]);
            thread::sleep(Duration::from_millis(20));
        }
        w.cli(&["set", "-g", "status-right", "R"]);
        // A second session links window @1 (the one in `b`).
        w.cli(&["link-window", "-s", "b:0", "-t", "c:5"]);
        let a = w.attach(&["attach", "-t", "b"]);
        a.wait(|a| status_row(a).contains("[b]"));
        let name = client_name(&w, "b");
        let sessions = |w: &World| {
            let out = w.cli(&["lsc", "-F", "#{client_session}"]);
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut seen = Vec::new();
        for args in [
            vec!["switch-client", "-c", &name],
            vec!["switch-client", "-c", &name],
            vec!["switch-client", "-c", &name, "-r"],
            vec!["switch-client", "-c", &name, "-t", "a"],
            vec!["switch-client", "-c", &name],
            vec!["switch-client", "-c", &name, "-t", "@1"],
            vec!["switch-client", "-c", &name, "-t", "%0"],
            vec!["switch-client", "-c", &name, "-t", "d:0"],
            vec!["switch-client", "-c", &name],
        ] {
            let out = w.cli(&args);
            thread::sleep(Duration::from_millis(100));
            seen.push(format!(
                "{} exit {:?} {:?} -> {}",
                args[3..].join(" "),
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim(),
                sessions(&w)
            ));
        }
        // With a client on every session the most recently active wins.
        let others: Vec<Attached> = ["a", "c", "d"]
            .iter()
            .map(|s| {
                let c = w.attach(&["attach", "-t", s]);
                c.wait(|c| status_row(c).contains(&format!("[{s}]")));
                c
            })
            .collect();
        let out = w.cli(&["switch-client", "-c", &name]);
        thread::sleep(Duration::from_millis(100));
        seen.push(format!(
            "all attached exit {:?} -> {}",
            out.status.code(),
            sessions(&w)
        ));
        drop(others);
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// `show-messages` with an attached client (cmd-queue.c:549-563,
/// status.c:354-362): a command run by a key is logged `<tty> key <key>:
/// <command>`, a status-line message `<tty> message: <text>`, a command run
/// by the CLI `client-PID command: ...`; `-T` lists the client's terminal
/// (the reference lists every terminfo capability under the header, which
/// vtmux has no model for: only the header line is compared, D-017).
#[test]
fn show_messages_names_keys_and_terminals() {
    let mut outputs = Vec::new();
    for bin in bins() {
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", "exec cat"]);
        a.wait(|a| a.text().contains("\x1b[?1049h"));
        assert!(
            w.cli(&["bind", "-n", "F5", "display-message", "hi"])
                .status
                .success()
        );
        assert!(
            w.cli(&["bind", "x", "set", "-g", "@x", "1"])
                .status
                .success()
        );
        assert!(
            w.cli(&["bind", "-n", "M-Up", "set", "-g", "@y", "1"])
                .status
                .success()
        );
        a.keys(b"\x1b[15~");
        a.wait(|_| {
            String::from_utf8_lossy(&w.cli(&["show-messages"]).stdout).contains("message: hi")
        });
        a.keys(b"\x02x");
        a.wait(|_| display(&w, "#{@x}") == "1");
        a.keys(b"\x1b\x1b[A");
        a.wait(|_| display(&w, "#{@y}") == "1");
        let tty = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_tty}"]).stdout)
            .trim()
            .to_owned();
        let log = String::from_utf8_lossy(&w.cli(&["show-messages"]).stdout).into_owned();
        let mut text = String::new();
        for line in log.lines().skip(1) {
            let line = line.get(7..).unwrap_or(line).replace(&tty, "TTY");
            if line.starts_with("client-") {
                continue;
            }
            text.push_str(&line);
            text.push('\n');
        }
        let terminals =
            String::from_utf8_lossy(&w.cli(&["show-messages", "-T"]).stdout).into_owned();
        let header = terminals
            .lines()
            .next()
            .unwrap_or_default()
            .replace(&tty, "TTY");
        // flags differ by terminfo (0x20 VT100LIKE is set for both).
        outputs.push((text, header));
        a.keys(b"\x02d");
        a.exited(0);
    }
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// The screen's rows with trailing blanks trimmed.
fn rows_of(a: &Attached) -> Vec<String> {
    let snap = vtmux_vt::snapshot(&a.screen());
    (0..snap.rows)
        .map(|y| {
            (0..snap.cols)
                .map(|x| {
                    let t = &snap.cell(x, y).unwrap().text;
                    if t.is_empty() { " " } else { t }
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Clock mode with the clock pinned (`VTMUX_FAKE_TIME`, debug builds only;
/// the reference ignores it, so this runs against vtmux alone): the exact
/// glyph rows window-clock.c draws for 2026-11-01 13:07:45 UTC in each
/// style, in `clock-mode-colour`, the compact text on a small pane, and
/// any key leaving the mode. The rows were laid out by an independent
/// script from `window_clock_table` and `window_clock_draw_screen`'s
/// arithmetic (`x = sx/2 - 3*len`, `y = sy/2 - 3`, 6 columns a glyph).
#[test]
fn clock_mode_glyphs_at_a_fixed_time() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut a = w.attach_env(
        &["new", "-s", "a", "-n", "w", "cat"],
        80,
        24,
        &[("VTMUX_FAKE_TIME", "1793538465"), ("TZ", "UTC")],
    );
    a.wait(|a| a.text().contains("\x1b[?1049h"));
    for cmd in [
        &["set", "-g", "status", "off"][..],
        &["set", "-w", "clock-mode-colour", "red"],
        &["set", "-w", "clock-mode-style", "24-with-seconds"],
        &["clock-mode", "-t", "a"],
    ] {
        assert!(w.cli(cmd).status.success(), "{cmd:?}");
    }
    let glyphs = |top: [&str; 5]| -> Vec<String> {
        let mut rows = vec![String::new(); 24];
        for (i, r) in top.iter().enumerate() {
            rows[9 + i] = (*r).to_owned();
        }
        rows
    };
    let want = glyphs([
        "                    # #####       ##### #####       #   # #####",
        "                    #     #   #   #   #     #   #   #   # #",
        "                    # #####       #   #     #       ##### #####",
        "                    #     #   #   #   #     #   #       #     #",
        "                    # #####       #####     #           # #####",
    ]);
    a.wait_for(HANG, |a| rows_of(a) == want);
    // Every `#` is the colour on the colour (red is palette 1).
    let snap = vtmux_vt::snapshot(&a.screen());
    let hashes: Vec<_> = snap.cells.iter().filter(|c| c.text == "#").collect();
    assert_eq!(hashes.len(), 79);
    assert!(
        hashes
            .iter()
            .all(|c| c.style.fg == vtmux_vt::Color::Palette(1)
                && c.style.bg == vtmux_vt::Color::Palette(1))
    );
    // 12-hour style: " 1:07 PM".
    assert!(
        w.cli(&["set", "-w", "clock-mode-style", "12"])
            .status
            .success()
    );
    let want = glyphs([
        "                          #       ##### #####       ##### #   #",
        "                          #   #   #   #     #       #   # ## ##",
        "                          #       #   #     #       ##### # # #",
        "                          #   #   #   #     #       #     #   #",
        "                          #       #####     #       #     #   #",
    ]);
    a.wait_for(HANG, |a| rows_of(a) == want);
    // A pane too small for glyphs shows the text, in the colour.
    a.resize(20, 5);
    assert!(
        w.cli(&["set", "-w", "clock-mode-style", "24"])
            .status
            .success()
    );
    a.wait_for(HANG, |a| {
        rows_of(a).get(2).map(String::as_str) == Some("        13:07")
    });
    let snap = vtmux_vt::snapshot(&a.screen());
    assert_eq!(
        snap.cell(8, 2).unwrap().style.fg,
        vtmux_vt::Color::Palette(1)
    );
    // Any key leaves the mode.
    a.keys(b"x");
    a.wait_for(HANG, |_| display(&w, "[#{pane_mode}]") == "[]");
}

/// The titles the client wrote to its terminal so far (`tsl` `title` `fsl`
/// with xterm's `\e]0;` and BEL).
fn titles(a: &Attached) -> Vec<String> {
    let bytes = a.bytes.lock().unwrap().clone();
    let text = String::from_utf8_lossy(&bytes);
    text.split("\x1b]0;")
        .skip(1)
        .filter_map(|rest| rest.split_once('\x07').map(|(t, _)| t.to_owned()))
        .collect()
}

/// server-client.c `server_client_set_title` (2588-2610): with `set-titles`
/// on, a redraw writes `set-titles-string` (expanded for the client) between
/// `tsl` and `fsl`, unless it is the title last written. Reference probe:
/// `\e]0;T:a:neww\a` after `rename-window neww`. Everything is compared
/// raw against tmux 3.8.
#[test]
fn set_titles_emits_the_expanded_string_once_per_change() {
    let steps: &[&[&str]] = &[
        &["set", "-g", "set-titles", "on"],
        &["set", "-g", "set-titles-string", "T:#S:#W"],
        // The same redraw again: nothing is written.
        &["refresh-client"],
        &["rename-window", "neww"],
        &["new-window", "-d", "-n", "other", "cat"],
        &["select-window", "-t", ":other"],
        &["select-window", "-t", ":neww"],
        // The owner's string (~/dotfiles/tmux/.tmux.conf:20) over a user option.
        &["set", "-g", "@win_label", "lbl-#{window_index}"],
        &["set", "-g", "set-titles-string", "#S · #{T:@win_label}"],
        &["set", "-g", "set-titles", "off"],
        &["rename-window", "hidden"],
        &["set", "-g", "set-titles", "on"],
        &["refresh-client"],
        // Same text as the last title written: still nothing.
        &["set", "-g", "set-titles-string", "#S · #{T:@win_label}"],
        &["refresh-client"],
    ];
    let all = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        assert!(
            w.cli(&[
                "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "10", "cat"
            ])
            .status
            .success()
        );
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).starts_with("[a]"));
        // With set-titles off (the default) nothing is written.
        assert_eq!(titles(&a), Vec::<String>::new());
        let mut seen = Vec::new();
        for step in steps {
            assert!(w.cli(step).status.success(), "{step:?}");
            // Let the redraw land before the next step.
            thread::sleep(Duration::from_millis(300));
            seen.push(titles(&a));
        }
        a.keys(b"\x02d");
        a.exited(0);
        seen
    });
    assert_eq!(all[0], all[1], "vtmux (left) vs tmux 3.8 (right)");
    // What the reference wrote, in order (the first is the default string, which has the host name).
    let default = all[0][0][0].clone();
    assert!(default.starts_with("a:0:w - \""), "{default:?}");
    let want = [
        default.as_str(),
        "T:a:w",
        "T:a:neww",
        "T:a:other",
        "T:a:neww",
        "a · lbl-0",
    ];
    // Per step: nothing new for the repeated redraw (step 2), the unchanged
    // string (last) and the title that goes with set-titles off (10).
    let counts: Vec<usize> = all[0].iter().map(Vec::len).collect();
    assert_eq!(
        counts,
        [1, 2, 2, 3, 3, 4, 5, 5, 6, 6, 6, 6, 6, 6, 6][..counts.len()]
    );
    assert_eq!(all[0].last().unwrap(), &want);
}

/// The working directories the client wrote to its terminal so far
/// (`Swd` `path` `fsl` with the `osc7` feature's `\e]7;` and BEL).
fn paths(a: &Attached) -> Vec<String> {
    a.text()
        .split("\x1b]7;")
        .skip(1)
        .filter_map(|rest| rest.split_once('\x07').map(|(p, _)| p.to_owned()))
        .collect()
}

/// server-client.c `server_client_set_path` (2638-2655): with `set-titles`
/// on, a redraw also writes the working directory of the session's active
/// pane (its program's OSC 7, empty without one) between `Swd` and `fsl`,
/// which the `osc7` feature gives (tty-features.c:63-66), unless it is the
/// path last written. Each step ends on a new title, written in the same
/// redraw, so a path that is not written is seen not to be. Compared raw
/// against tmux 3.8.
#[test]
fn set_titles_writes_the_active_pane_path() {
    let steps: &[(&[&str], &str)] = &[
        (
            &[
                "send-keys",
                "-t",
                "%0",
                "-l",
                "\x1b]7;file://h/tmp/x\x1b\\\r",
            ],
            "",
        ),
        (&["rename-window", "w1"], "Tw1"),
        (&["new-window", "-n", "n2", "cat", "-"], "Tn2"),
        (&["select-window", "-t", ":0"], "Tw1"),
        // The same path again: only the title.
        (&["rename-window", "w2"], "Tw2"),
    ];
    let all = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        for args in [
            &[
                "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "10", "cat", "-",
            ][..],
            &["set", "-s", "terminal-features[9]", "xterm*:osc7"],
            &["set", "-g", "set-titles", "on"],
            &["set", "-g", "set-titles-string", "T#W"],
        ] {
            assert!(w.cli(args).status.success(), "{args:?}");
        }
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| titles(a).last().is_some_and(|t| t == "Tw"));
        let mut seen = vec![paths(&a)];
        for (step, title) in steps {
            assert!(w.cli(step).status.success(), "{step:?}");
            if title.is_empty() {
                a.wait(|a| paths(a).len() == 2);
            } else {
                a.wait(|a| titles(a).last().is_some_and(|t| t == title));
            }
            seen.push(paths(&a));
        }
        a.keys(b"\x02d");
        a.exited(0);
        seen
    });
    assert_eq!(all[0], all[1], "vtmux (left) vs tmux 3.8 (right)");
    let x = "file://h/tmp/x";
    assert_eq!(
        all[1].last().unwrap(),
        &["", x, "", x].map(str::to_owned),
        "{:?}",
        all[1]
    );
}

/// `tty_set_title` needs `tsl` and `fsl`: `terminal-features` without
/// `title` writes no title at all, and `title` on `TERM=xterm-256color`
/// is what the default `xterm*` entry gives.
#[test]
fn set_titles_needs_the_title_feature() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        assert!(
            w.cli(&["new", "-d", "-s", "a", "-x", "40", "-y", "10", "cat"])
                .status
                .success()
        );
        for args in [
            &["set", "-s", "terminal-features[10]", "xterm*:title@"][..],
            &["set", "-g", "set-titles", "on"],
            &["set", "-g", "set-titles-string", "X#S"],
        ] {
            assert!(w.cli(args).status.success());
        }
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).starts_with("[a]"));
        assert!(w.cli(&["rename-window", "n"]).status.success());
        thread::sleep(Duration::from_millis(500));
        assert!(!a.text().contains("\x1b]0;"), "{:?}", a.text());
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// The startup config's causes, once a session is attached (cfg.c
/// `cfg_show_causes`, from `cfg_done`, new-session and attach-session): view
/// mode of the session's active pane, each written unparsed
/// (`window_copy_add(wp, 0, ...)`), so an escape in an option name shows as
/// text: `ESC(0` would draw `red` as line-drawing characters. The name has
/// no `[`: for a name `options_parse` rejects, `cmd_set_option_exec` reads
/// `ambiguous` uninitialised (options.c `options_match`, valgrind: "depends
/// on uninitialised value"), so the reference says `invalid` or
/// `ambiguous` depending on the build (CI's Ubuntu build said `invalid`).
/// Then a detached start: the causes wait for the attach (D-009).
#[test]
fn config_causes_show_in_view_mode_once_attached() {
    let mut screens = Vec::new();
    // One short path for both servers: the messages show it, a host's long
    // temp dir (macOS's /var/folders/...) wraps on the screen where no
    // replacement of it can match, and the two servers' random dirs differ.
    let cfg_dir = PathBuf::from(format!("/tmp/vtmux-cc-{}", std::process::id()));
    std::fs::create_dir_all(&cfg_dir).unwrap();
    for bin in bins() {
        let w = World::new(bin);
        let conf = cfg_dir.join("c.conf");
        std::fs::write(
            &conf,
            "set -g status-right ''\nset -g status-left 'S '\nset -g nosuchopt 1\nset -g \"\\033(0red\" 1\nset -g status-interval x\n",
        )
        .unwrap();
        let conf = conf.to_str().unwrap().to_owned();
        let dir = w.home.path().to_str().unwrap().to_owned();
        let shown = |a: &Attached| screen_text(a).replace(&dir, "DIR");
        let mut seen = Vec::new();
        // new-session attached: the causes are in view mode when it ends.
        let mut a = w.attach(&["-f", &conf, "new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|a| screen_text(a).contains("(0red"));
        seen.push(shown(&a));
        // The mode is the pane's own: `q` leaves it, and nothing comes back.
        a.keys(b"q");
        a.wait(|a| !screen_text(a).contains("nosuchopt"));
        seen.push(shown(&a));
        a.keys(b"\x02d");
        a.exited(0);
        // Started detached: the causes wait for the attach. On a fresh
        // server: tmux's may still be exiting, and would drop the `new`.
        assert!(w.cli(&["kill-server"]).status.success());
        w.wait_gone();
        let out = w.cli(&["-f", &conf, "new", "-d", "-s", "b", "-n", "w", "cat", "-"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut b = w.attach(&["attach", "-t", "b"]);
        b.wait(|a| screen_text(a).contains("(0red"));
        seen.push(shown(&b));
        b.keys(b"\x02d");
        b.exited(0);
        // Shown once: a later attach finds a plain shell.
        let mut c = w.attach(&["attach", "-t", "b"]);
        c.wait(|a| status_row(a).contains("0:w"));
        seen.push(shown(&c));
        c.keys(b"\x02d");
        c.exited(0);
        screens.push(seen);
    }
    let _ = std::fs::remove_dir_all(&cfg_dir);
    assert!(screens[0][0].contains("nosuchopt"), "{}", screens[0][0]);
    assert_eq!(screens[0], screens[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// The screen as plain text, trailing spaces trimmed per line.
fn screen_text(a: &Attached) -> String {
    String::from_utf8(capture(&a.screen(), CaptureOpts::default()))
        .unwrap()
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The owner's `bind S choose-tree -sZ -O name` (dotfiles .tmux.conf:132)
/// and the default `s` and `w` bindings (`choose-tree -Zs`, `-Zw`,
/// key-bindings.c:439,443): the tree opens zoomed on the current session
/// or window, sessions by name; Enter switches the client
/// (`switch-client -Zt`) and the window is unzoomed when the mode goes.
#[test]
fn choose_tree_bindings_s_w_and_owner_s() {
    let results = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&[
            "new", "-d", "-s", "mmm", "-n", "a", "-x", "60", "-y", "12", "exec cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["splitw", "-d", "-t", "mmm", "exec cat"]);
        w.cli(&["new", "-d", "-s", "bbb", "-n", "b", "exec cat"]);
        w.cli(&["neww", "-d", "-t", "bbb:1", "-n", "c", "exec cat"]);
        w.cli(&["new", "-d", "-s", "zzz", "-n", "d", "exec cat"]);
        for p in ["%0", "%1", "%2", "%3", "%4"] {
            w.cli(&["select-pane", "-t", p, "-T", "t"]);
        }
        w.cli(&["bind", "S", "choose-tree", "-sZ", "-O", "name"]);
        let mut a = w.attach_sized(&["attach", "-t", "mmm"], 60, 12);
        a.wait(|a| status_row(a).contains("[mmm]"));
        let mut seen = Vec::new();
        let show = |w: &World, f: &str| {
            String::from_utf8_lossy(&w.cli(&["display", "-p", "-t", "mmm", f]).stdout)
                .trim()
                .to_owned()
        };
        let zoomed = |w: &World| show(w, "#{window_zoomed_flag}");
        for keys in [&b"\x02S"[..], b"\x02s", b"\x02w"] {
            a.keys(keys);
            a.wait(|a| screen_text(a).contains("(0)"));
            seen.push(screen_text(&a));
            seen.push(zoomed(&w));
            a.keys(b"q");
            a.wait(|a| !screen_text(a).contains("(0)"));
            seen.push(zoomed(&w));
        }
        // C-b S, to the last session (zzz), Enter: the client moves there
        // and the window it left is unzoomed.
        a.keys(b"\x02S");
        a.wait(|a| screen_text(a).contains("(2)"));
        a.keys(b"G\r");
        a.wait(|a| status_row(a).contains("[zzz]"));
        seen.push(screen_text(&a));
        seen.push(zoomed(&w));
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// input.c `input_dcs_dispatch` and screen-write.c `screen_write_rawstring`
/// (`screen_write_set_client_cb`, 139-161): the payload of `DCS tmux; ... ST`
/// (a doubled ESC is one) is written raw to the clients when the pane's
/// `allow-passthrough` is `on` and the pane's window is the client's current
/// one, or `all` and the client's session has it. `off` drops it, and the
/// pane's grid and title show nothing of it.
#[test]
fn allow_passthrough_delivers_dcs_tmux_payloads_raw() {
    const OSC52: &[u8] = b"\x1b]52;c;aGVsbG8=\x07";
    const APC: &[u8] = b"\x1b_Gi=7,a=q,s=1,v=1,f=24;AAAA\x1b\\";
    // (mode, the pane is in a background window, delivered)
    let cases = [
        ("off", false, false),
        ("on", false, true),
        ("all", false, true),
        ("off", true, false),
        ("on", true, false),
        ("all", true, true),
    ];
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (mode, background, want) in cases {
            let w = World::new(bin.clone());
            let file = w.home.path().join("payload");
            let mut payload = b"X\x1bPtmux;\x1b".to_vec();
            payload
                .extend_from_slice(b"\x1b]52;c;aGVsbG8=\x07\x1b\x1b]2;INNER\x07\x1b\x1b[31m\x1b\\");
            payload.extend_from_slice(b"\x1bPtmux;\x1b");
            payload.extend_from_slice(b"\x1b_Gi=7,a=q,s=1,v=1,f=24;AAAA\x1b\x1b\\\x1b\\Y");
            std::fs::write(&file, payload).unwrap();
            let script = format!("read x; cat {}; exec cat", file.display());
            let a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", &script]);
            // The server is up once the status line draws; then blank
            // status-right: a long host name in it hides the window list
            // of a 40-column client.
            a.wait(|a| status_row(a).starts_with("[a]"));
            w.cli(&["set", "-g", "status-right", ""]);
            a.wait(|a| status_row(a).contains("0:w"));
            w.cli(&["set", "-g", "allow-passthrough", mode]);
            let target = "a:0";
            if background {
                w.cli(&["neww", "-d", "-n", "other", "cat"]);
                // Move the client off the window that prints.
                w.cli(&["select-window", "-t", "a:1"]);
                a.wait(|a| status_row(a).contains("1:other*"));
            }
            let start = a.bytes.lock().unwrap().len();
            w.cli(&["send-keys", "-t", target, "Enter"]);
            common::wait(&format!("{} {mode}: the marker", bin.display()), || {
                let out = w.cli(&["capture-pane", "-p", "-t", target]);
                String::from_utf8_lossy(&out.stdout).contains('Y')
            });
            thread::sleep(Duration::from_millis(300));
            let got = a.bytes.lock().unwrap()[start..].to_vec();
            let has = |needle: &[u8]| got.windows(needle.len()).any(|x| x == needle);
            let what = format!("{} {mode} background={background}", bin.display());
            assert_eq!(has(OSC52), want, "{what}: OSC 52 in {got:?}");
            assert_eq!(has(APC), want, "{what}: APC in {got:?}");
            // Nothing of the payload is drawn or titles the pane, delivered
            // or not.
            let out = w.cli(&["display", "-p", "-t", target, "#{pane_title}"]);
            let title = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            assert!(!title.contains("INNER"), "{what}: title {title:?}");
            let out = w.cli(&["capture-pane", "-p", "-e", "-t", target]);
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            // (the Enter that released `read` echoed a newline first)
            let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
            assert_eq!(lines, ["XY"], "{what}: grid {text:?}");
        }
    });
}

/// A popup's program has no pane (input.c `input_osc_52` and
/// `input_dcs_dispatch` with `wp == NULL`): its OSC 52 sets its client's
/// clipboard and adds a buffer under `set-clipboard on` only, and its
/// `DCS tmux;` payloads go to its client under the global
/// `allow-passthrough` (`on` or `all`; `popup_set_client_cb`).
#[test]
fn popup_osc52_and_passthrough_reach_its_client() {
    // (set-clipboard, allow-passthrough, clipboard set, payload delivered)
    let cases = [
        ("on", "off", true, false),
        ("external", "on", false, true),
        ("off", "all", false, true),
    ];
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (clip, pass, want_clip, want_pass) in cases {
            let w = World::new(bin.clone());
            let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
            a.wait(|a| status_row(a).starts_with("[a]"));
            w.cli(&["set", "-s", "set-clipboard", clip]);
            w.cli(&["set", "-g", "allow-passthrough", pass]);
            let name = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_name}"]).stdout)
                .trim()
                .to_owned();
            // The program waits for a line before it prints. tmux drops a
            // popup's OSC 52 and passthrough while the client's overlay is
            // still to be drawn (`popup_set_client_cb`: CLIENT_REDRAWOVERLAY,
            // set by `server_client_set_overlay` until the next
            // `server_client_check_redraw`, which a pending write to the
            // client defers), so a program that prints at once races that
            // first draw. READY is on the client's screen once it is drawn.
            let script = "printf READY; read x; printf '\\033]52;c;cG9w\\007\\033Ptmux;\\033\\033]52;p;cHQ=\\007\\033\\\\POPUP'; exec cat -";
            // Opening one waits for it to close (cmd-display-menu.c:703).
            let mut opened = Command::new(&w.bin)
                .args(w.args())
                .args(["display-popup", "-c", &name, "-w", "20", "-h", "5"])
                .args(["sh", "-c", script])
                .env_clear()
                .envs(w.env())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // The waits read the screen, not the bytes: a word the popup's
            // program printed can reach the server in two reads and the
            // client in two frames, with cursor and style sequences between
            // its halves (vtmux writes each key to the popup on its own,
            // so the echo of END can come back as E, then ND).
            // (the limits only end a hang)
            let limit = Duration::from_secs(30);
            a.wait_for(limit, |a| pane_text(a).contains("READY"));
            a.keys(b"\r");
            a.wait_for(limit, |a| pane_text(a).contains("POPUP"));
            // Everything before it is in once a later redraw is.
            w.cli(&["refresh-client", "-t", &name]);
            a.keys(b"END");
            a.wait_for(limit, |a| pane_text(a).contains("POPUPEND"));
            let text = a.text();
            let what = format!("{} {clip} {pass}", bin.display());
            assert_eq!(
                text.contains("\x1b]52;c;cG9w\x07"),
                want_clip,
                "{what}: {text:?}"
            );
            assert_eq!(
                text.contains("\x1b]52;p;cHQ=\x07"),
                want_pass,
                "{what}: {text:?}"
            );
            let buffers = w.cli(&["list-buffers", "-F", "#{buffer_sample}"]);
            let buffers = String::from_utf8_lossy(&buffers.stdout).into_owned();
            assert_eq!(buffers, if want_clip { "pop\n" } else { "" }, "{what}");
            w.cli(&["display-popup", "-C", "-c", &name]);
            opened.wait().unwrap();
        }
    });
}

/// input.c:2970, 3099, 3115, 3142, 3158, 3455, 3478: an OSC that changes the
/// pane's palette (4, 104, 10, 11, 110, 111) makes tmux redraw the whole pane
/// (`screen_write_fullredraw`, `PANE_REDRAW`), and `allow-passthrough on`
/// drops a payload that follows in the same redraw cycle
/// (screen-write.c:150). One that changes nothing (a bad colour, a query,
/// OSC 12) does not. Each case is a list of steps, one per Enter; the last
/// ends with the payload.
#[test]
fn palette_oscs_drop_the_next_passthrough_payload_under_on() {
    const OSC52: &[u8] = b"\x1b]52;c;aGk=\x07";
    let cases: &[(&[&[u8]], bool)] = &[
        (&[b"\x1b]4;1;#ff0000\x07"], false),
        (&[b"\x1b]4;1;rgb:ff/00/00\x1b\\"], false),
        (&[b"\x1b]4;1;1,2,3\x07"], false),
        (&[b"\x1b]4;1;red\x07"], false),
        (&[b"\x1b]4;1;zzz\x07"], true),
        (&[b"\x1b]4;1;#ff00\x07"], true),
        (&[b"\x1b]4;999;red\x07"], true),
        (&[b"\x1b]10;#ffffff\x07"], false),
        (&[b"\x1b]11;#000000\x07"], false),
        (&[b"\x1b]12;#ff0000\x07"], true),
        (&[b"\x1b]104\x07"], false),
        (&[b"\x1b]110\x07"], false),
        (&[b"\x1b]111\x07"], false),
        (&[b"\x1b]110;x\x07"], true),
        (&[b"\x1b]112\x07"], true),
        // OSC 104;N redraws only once an entry has been set.
        (&[b"\x1b]104;1\x07"], true),
        (&[b"\x1b]4;1;red\x07", b"\x1b]104;1\x07"], false),
        (&[b"\x1b]4;1;red\x07", b"\x1b]104\x07\x1b]104;1\x07"], false),
        // The redraw of an earlier cycle is over by the next one.
        (&[b"\x1b]4;1;red\x07", b"-"], true),
    ];
    let runs: Vec<_> = bins()
        .into_iter()
        .flat_map(|bin| cases.iter().map(move |case| (bin.clone(), case)))
        .collect();
    par::map(&runs, 8, |(bin, case)| {
        let (steps, want) = case;
        let w = World::new(bin.clone());
        let mut script = String::new();
        for (i, step) in steps.iter().enumerate() {
            let mut data = (*step).to_vec();
            if i + 1 == steps.len() {
                data.extend_from_slice(b"X\x1bPtmux;\x1b");
                data.extend_from_slice(OSC52);
                data.extend_from_slice(b"\x1b\\Y");
            }
            let file = w.home.path().join(format!("step{i}"));
            std::fs::write(&file, data).unwrap();
            write!(script, "read x; cat {}; ", file.display()).unwrap();
        }
        script.push_str("exec cat");
        let a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", &script]);
        // The server is up once the status line draws; then blank
        // status-right: a long host name in it hides the window list
        // of a 40-column client.
        a.wait(|a| status_row(a).starts_with("[a]"));
        w.cli(&["set", "-g", "status-right", ""]);
        a.wait(|a| status_row(a).contains("0:w"));
        w.cli(&["set", "-g", "allow-passthrough", "on"]);
        let mut start = 0;
        for _ in 0..steps.len() {
            start = a.bytes.lock().unwrap().len();
            w.cli(&["send-keys", "-t", "a:0", "Enter"]);
            // Let the redraw of this cycle happen before the next.
            thread::sleep(Duration::from_millis(500));
        }
        common::wait(&format!("{}: the marker", bin.display()), || {
            let out = w.cli(&["capture-pane", "-p", "-t", "a:0"]);
            String::from_utf8_lossy(&out.stdout).contains('Y')
        });
        thread::sleep(Duration::from_millis(300));
        let got = a.bytes.lock().unwrap()[start..].to_vec();
        let n = got.windows(OSC52.len()).filter(|x| *x == OSC52).count();
        assert_eq!(
            n,
            usize::from(*want),
            "{} {steps:?}: OSC 52 in {got:?}",
            bin.display()
        );
    });
}

/// The number after `CNT` in the status row, if any.
fn status_count(a: &Attached) -> Option<u32> {
    let row = status_row(a);
    let rest = row.split_once("CNT")?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// status.c:241-243, format.c `format_job_get`/`format_job_complete`,
/// cmd-refresh-client.c:275-280: a `#()` in the status line shows what its
/// job printed once the job reports, runs again on every `status-interval`
/// tick (a later second) and on `refresh-client -S` (`FORMAT_FORCE`), and
/// with neither nothing runs. The job counts its runs in a file.
#[test]
fn status_jobs_refresh_on_interval_and_refresh_client() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let a = w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        // The server is up once the status line draws; then blank
        // status-right: a long host name in it hides the window list
        // of a 40-column client.
        a.wait(|a| status_row(a).starts_with("[a]"));
        w.cli(&["set", "-g", "status-right", ""]);
        a.wait(|a| status_row(a).contains("0:w"));
        let counter = w.home.path().join("n");
        let script = w.home.path().join("count.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nn=$(cat {c} 2>/dev/null || echo 0)\nn=$((n+1))\necho $n > {c}\necho CNT$n\n",
                c = counter.display()
            ),
        )
        .unwrap();
        w.cli(&["set", "-g", "status-interval", "0"]);
        w.cli(&[
            "set",
            "-g",
            "status-right",
            &format!("#(sh {})", script.display()),
        ]);
        let what = bin.display();
        // The first expansion starts the job; its completion redraws.
        a.wait(|a| status_count(a) == Some(1));
        // No interval, no refresh: the line stays.
        thread::sleep(Duration::from_millis(2200));
        assert_eq!(status_count(&a), Some(1), "{what}: ran without a reason");
        // refresh-client -S forces the job even in the same second.
        w.cli(&["refresh-client", "-S"]);
        a.wait(|a| status_count(a) == Some(2));
        // status-interval: each tick runs the job again.
        w.cli(&["set", "-g", "status-interval", "1"]);
        a.wait_labelled(&what.to_string(), Duration::from_secs(15), |a| {
            status_count(a) >= Some(4)
        });
        let seen = status_count(&a).unwrap();
        // Back to none: no more ticks. A redraw in a later second may still
        // run the job once (format_job_get runs it when fj->last != now,
        // format.c), so check the rate, not an exact count: over 3.5 s an
        // interval of 1 would add 3 or more.
        w.cli(&["set", "-g", "status-interval", "0"]);
        thread::sleep(Duration::from_millis(1500));
        let settled = status_count(&a).unwrap();
        assert!(settled >= seen, "{what}: went back");
        thread::sleep(Duration::from_millis(3500));
        let after = status_count(&a).unwrap();
        assert!(
            after <= settled + 1,
            "{what}: kept running ({settled} -> {after})"
        );
    });
}

/// tty.c `tty_update_features` writes `Eneks` (`\e[>4;2m`, the `extkeys`
/// feature) when `extended-keys` is not off, after a reply to the startup
/// queries or the 5 s start timer (tty.c:311-322, 552-575); `tty_stop_tty`
/// writes `Dseks` (`\e[>4m`) on the way out whatever `extended-keys` says
/// (tty.c:508). The owner's config sets `terminal-features[10]
/// "xterm*:RGB:usstyle:hyperlinks"` and `extended-keys on`: inside Ghostty
/// the XTVERSION reply brings `extkeys`. Each case: (terminal-features,
/// extended-keys, the terminal's reply, Eneks written, Dseks written).
#[test]
fn extended_keys_are_asked_of_a_terminal_with_extkeys() {
    const ENEKS: &[u8] = b"\x1b[>4;2m";
    const DSEKS: &[u8] = b"\x1b[>4m";
    let cases: [(&str, &str, &[u8], bool, bool); 6] = [
        (
            "xterm*:RGB:usstyle:hyperlinks",
            "on",
            b"\x1bP>|ghostty 1.2.3\x1b\\",
            true,
            true,
        ),
        (
            "xterm*:RGB:usstyle:hyperlinks",
            "on",
            b"\x1b[?62;22c",
            false,
            false,
        ),
        ("xterm*:extkeys", "on", b"\x1b[>0;10;1c", true, true),
        ("xterm*:extkeys", "off", b"\x1b[>0;10;1c", false, true),
        ("xterm*:extkeys", "always", b"", true, true),
        ("", "on", b"", false, false),
    ];
    let runs: Vec<_> = bins()
        .into_iter()
        .flat_map(|bin| cases.iter().map(move |case| (bin.clone(), case)))
        .collect();
    par::map(&runs, 6, |(bin, case)| {
        let &(features, ek, reply, eneks, dseks) = *case;
        let w = World::new(bin.clone());
        let mut v = vec!["new", "-d", "-s", "a"];
        v.extend(CAT);
        assert!(w.cli(&v).status.success());
        if !features.is_empty() {
            w.cli(&["set", "-s", "terminal-features[10]", features]);
        }
        w.cli(&["set", "-s", "extended-keys", ek]);
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| a.text().contains("\x1b[?2026$p"));
        let what = format!("{} {features} {ek} {reply:?}", bin.display());
        let has = |a: &Attached, needle: &[u8]| {
            a.bytes
                .lock()
                .unwrap()
                .windows(needle.len())
                .any(|x| x == needle)
        };
        if reply.is_empty() {
            // No reply: the start timer.
            thread::sleep(Duration::from_secs(3));
            assert!(!has(&a, ENEKS), "{what}: Eneks before the start timer");
            a.wait_for(HANG, |a| !eneks || has(a, ENEKS));
        } else {
            a.keys(reply);
            a.wait(|a| !eneks || has(a, ENEKS));
        }
        // The redraw that follows, and no Eneks where none is due.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(has(&a, ENEKS), eneks, "{what}: Eneks");
        let before = a.bytes.lock().unwrap().len();
        a.keys(b"\x02d");
        a.exited(0);
        let tail = a.bytes.lock().unwrap()[before..].to_vec();
        let found = tail.windows(DSEKS.len()).any(|x| x == DSEKS);
        assert_eq!(found, dseks, "{what}: Dseks in {tail:?}");
    });
}

/// `#{client_termtype}` is the XTVERSION text (tty-keys.c:1676-1747), and
/// the features its terminal is known for are added. (tmux hands a second
/// reply to the pane as keys once `TTY_HAVEXDA` is set; vtmux swallows
/// it, as it did every `ESC P > |` string before.)
#[test]
fn xtversion_reply_names_the_terminal() {
    const F: &str = "#{client_termtype}|#{client_termfeatures}";
    let outputs = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut v = vec!["new", "-d", "-s", "a"];
        v.extend(CAT);
        assert!(w.cli(&v).status.success());
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| a.text().contains("\x1b[?2026$p"));
        let lsc =
            |w: &World| String::from_utf8_lossy(&w.cli(&["lsc", "-F", F]).stdout).into_owned();
        let mut out = lsc(&w);
        a.keys(b"\x1bP>|foot(1.2)\x1b\\");
        common::wait("the foot client", || lsc(&w).starts_with("foot"));
        out.push_str(&lsc(&w));
        a.keys(b"x");
        a.wait(|_| pane_line(&w) == "x");
        out
    });
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// Keys typed on the attached terminal reach a pane in modifyOtherKeys 1
/// or 2 extended, in `extended-keys-format csi-u` as the owner's config
/// sets it: C-S-a, S-Enter, C-Tab, M-C-Left and an Escape-prefixed key
/// (input-keys.c `input_key`). The pane copies its input to a file.
#[test]
fn attached_keys_reach_the_pane_in_its_key_mode() {
    let outputs = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut out = Vec::new();
        for mode in ["", r"\033[>4;1m", r"\033[>4;2m"] {
            let w = World::new(bin.clone());
            let file = w.home.path().join("keys");
            let script = format!(
                "stty raw -echo; printf '{mode}'; printf R; exec cat > {}",
                file.display()
            );
            let mut a = w.attach(&[
                "set",
                "-s",
                "extended-keys",
                "on",
                ";",
                "set",
                "-s",
                "extended-keys-format",
                "csi-u",
                ";",
                "new",
                "-s",
                "a",
                "sh",
                "-c",
                &script,
            ]);
            a.wait(|a| pane_text(a).contains('R'));
            // C-S-a and S-Enter as CSI u, C-Tab, M-C-Left as xterm, then
            // Escape + a and a plain `.` to end.
            a.keys(b"\x1b[97;6u\x1b[13;2u\x1b[9;5u\x1b[1;7D\x1b[1;5D\x1ba.");
            let bytes = common::wait_for(
                mode,
                || std::fs::read(&file).unwrap_or_default(),
                |b| b.ends_with(b"."),
            );
            out.push(format!(
                "{mode}: {}",
                String::from_utf8_lossy(&bytes).escape_debug()
            ));
        }
        out
    });
    assert_eq!(
        outputs[1][2],
        r"\033[>4;2m: \u{1b}[97;6u\u{1b}[13;2u\u{1b}[9;5u\u{1b}[1;7D\u{1b}[1;5D\u{1b}[97;3u.",
        "tmux 3.8"
    );
    assert_eq!(outputs[0], outputs[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// A 40x10 client on session `a`: window 0 split left/right (`cat` panes,
/// pane 1 active), window 1 behind it, then `cmds`.
fn mouse_world(bin: PathBuf, cmds: &[&[&str]]) -> (World, Attached) {
    let w = World::new(bin);
    for cmd in [
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
        ][..],
        &["splitw", "-h", "-t", "a", "cat"],
        &["neww", "-d", "-t", "a", "-n", "x", "cat"],
        // The host name in the default status-right would move nothing
        // here, but a long one hides the window list on 40 columns.
        &["set", "-g", "status-right", ""],
    ]
    .iter()
    .chain(cmds)
    {
        assert!(w.cli(cmd).status.success(), "{cmd:?}");
    }
    let a = w.attach(&["attach", "-t", "a"]);
    a.wait(|a| a.text().contains("\x1b[?1049h"));
    a.wait(|a| pane_text(a).contains("[a]"));
    (w, a)
}

/// SGR press and release of button 1 at 1-based `x`, `y`.
fn click(x: u16, y: u16) -> Vec<u8> {
    format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").into_bytes()
}

/// Wait (at most [`HANG`]) for `f` to be `want`; what it was last.
/// The sessions the attached clients are on, and every session.
fn client_sessions(w: &World) -> String {
    let lsc = w.cli(&["lsc", "-F", "#{client_session}"]);
    let ls = w.cli(&["ls", "-F", "#{session_name}"]);
    format!(
        "clients {:?} sessions {:?}",
        String::from_utf8_lossy(&lsc.stdout)
            .split_whitespace()
            .collect::<Vec<_>>(),
        String::from_utf8_lossy(&ls.stdout)
            .split_whitespace()
            .collect::<Vec<_>>(),
    )
}

/// cmd-attach-session.c:118-139 and cmd-new-session.c:335-344 (finding
/// `low_attach_session_new_session_from_a`): `attach` and `new` run from a key binding of
/// an attached client switch that client (no new terminal), and the commands
/// after them run. Also `attach -d` from a second terminal, whose first
/// client goes, and `attach -t a:1` selecting the window.
#[test]
fn attach_and_new_session_from_a_key_binding_switch_the_client() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        for cmd in [
            &["new", "-d", "-s", "s1", "-n", "w"][..],
            &["new", "-d", "-s", "s2", "-n", "w"],
            &["neww", "-d", "-t", "s2:", "-n", "two"],
            &["set", "-g", "status-right", ""],
            &["bind", "a", "attach -t s2:1 ; set -g @e after"],
            &["bind", "n", "new -s s3 ; set -g @n after"],
            &["bind", "A", "new -A -s s1 ; set -g @A after"],
        ] {
            assert!(w.cli(cmd).status.success(), "{cmd:?}");
        }
        let mut got = Vec::new();
        let mut a = w.attach(&["attach", "-t", "s1"]);
        a.wait(|a| pane_text(a).contains("[s1]"));
        got.push(client_sessions(&w));
        for (key, session) in [(b"\x02a", "s2"), (b"\x02n", "s3"), (b"\x02A", "s1")] {
            a.keys(key);
            a.wait(|a| pane_text(a).contains(&format!("[{session}]")));
            got.push(client_sessions(&w));
        }
        got.push(format!(
            "{} {} {} {}",
            user_option(&w, "@e"),
            user_option(&w, "@n"),
            user_option(&w, "@A"),
            display_t(&w, "s2", "#{window_index}")
        ));
        // A second terminal with -d takes the session and the first goes.
        let mut b = w.attach(&["attach", "-d", "-t", "s1"]);
        a.exited(0);
        b.wait(|b| pane_text(b).contains("[s1]"));
        got.push(client_sessions(&w));
        b.keys(b"\x02d");
        b.exited(0);
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(
        seen[1],
        [
            r#"clients ["s1"] sessions ["s1", "s2"]"#,
            r#"clients ["s2"] sessions ["s1", "s2"]"#,
            r#"clients ["s3"] sessions ["s1", "s2", "s3"]"#,
            r#"clients ["s1"] sessions ["s1", "s2", "s3"]"#,
            "after after after 1",
            r#"clients ["s1"] sessions ["s1", "s2", "s3"]"#,
        ]
    );
}

/// server-client.c:211-226 and cmd-attach-session.c:75-79, cmd-new-session.c:
/// 195-198: a client run in one of the server's panes (its `$TMUX` set, its
/// terminal a pane) that would attach is refused; `new -d` and a
/// `switch-client` from a popup (the owner's session picker) work.
#[test]
fn nested_attach_is_refused_and_popup_switch_client_works() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let t = format!("{} -L {}", w.bin.display(), w.label);
        let script = w.home.path().join("nest.sh");
        std::fs::write(
            &script,
            format!(
                "for c in 'attach -t b' 'new -s c' 'new -A -s b' 'attach -d -t b' 'new -d -s d'; do\n\
                 echo \"[$c]\"; {t} $c 2>&1; echo rc=$?; done\n\
                 echo END; exec cat\n"
            ),
        )
        .unwrap();
        for cmd in [
            &[
                "new",
                "-d",
                "-s",
                "a",
                "-n",
                "w",
                "sh",
                script.to_str().unwrap(),
            ][..],
            &["new", "-d", "-s", "b", "-n", "w"],
            &["set", "-g", "status-right", ""],
            &["select-pane", "-t", "a", "-T", "t"],
        ] {
            assert!(w.cli(cmd).status.success(), "{cmd:?}");
        }
        let end = Instant::now() + HANG;
        let mut text;
        loop {
            text = String::from_utf8_lossy(&w.cli(&["capture-pane", "-p", "-J", "-t", "a"]).stdout)
                .into_owned();
            if text.contains("END") || Instant::now() > end {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let mut got = vec![text.trim().to_owned(), client_sessions(&w)];
        // The popup's command is a client of the popup's terminal.
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| pane_text(a).contains("[a]"));
        assert!(
            w.cli(&[
                "bind",
                "s",
                "display-popup",
                "-E",
                &format!("{t} switch-client -t =b")
            ])
            .status
            .success()
        );
        a.keys(b"\x02s");
        a.wait(|a| pane_text(a).contains("[b]"));
        got.push(client_sessions(&w));
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    let nested = "sessions should be nested with care, unset $TMUX to force";
    assert_eq!(seen[1][0].matches(nested).count(), 4, "{}", seen[1][0]);
    assert!(
        seen[1][1].ends_with(r#"sessions ["a", "b", "d"]"#),
        "{}",
        seen[1][1]
    );
    assert_eq!(seen[1][2], r#"clients ["b"] sessions ["a", "b", "d"]"#);
}

fn settles(w: &World, f: &str, want: &str) -> String {
    let end = Instant::now() + HANG;
    loop {
        let got = display(w, f);
        if got == want || Instant::now() >= end {
            return got;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A global user option's value (`show -gv`), empty if unset.
fn user_option(w: &World, name: &str) -> String {
    String::from_utf8_lossy(&w.cli(&["show", "-gv", name]).stdout)
        .trim()
        .to_owned()
}

/// The mouse-mode sequences in `bytes`.
fn mouse_modes(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    let mut rest = &*text;
    while let Some(at) = rest.find("\x1b[?100") {
        let seq = &rest[at + 2..];
        let end = seq.find(['h', 'l']).map_or(seq.len(), |e| e + 1);
        if end <= 6 {
            out.push(seq[..end].to_owned());
        }
        rest = &rest[at + 2..];
    }
    out
}

/// `tty_update_mode` via `server_client_reset_state` (tty.c:904-920,
/// server-client.c:2294-2308): with `mouse` on (the default) the terminal
/// gets button mode, and all-motion while a pane of the window has 1003;
/// with it off the active pane's own mode. Each change clears all and sets
/// again.
#[test]
fn outer_mouse_modes_follow_the_mouse_option_and_panes() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        // The pane prints what it reads, raw: its input is its modes.
        let a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            "stty raw -echo; exec cat",
        ]);
        a.wait(|a| mouse_modes(&a.bytes.lock().unwrap()).contains(&"?1002h".to_owned()));
        thread::sleep(Duration::from_millis(300));
        let mut marks = vec![a.bytes.lock().unwrap().len()];
        let steps: [&[&str]; 5] = [
            &["set", "-g", "mouse", "off"],
            &["send", "-t", "a", "-l", "\x1b[?1000h"],
            &["set", "-g", "mouse", "on"],
            &["send", "-t", "a", "-l", "\x1b[?1003h"],
            &["send", "-t", "a", "-l", "\x1b[?1000l"],
        ];
        for step in steps {
            assert!(w.cli(step).status.success());
            thread::sleep(Duration::from_millis(400));
            marks.push(a.bytes.lock().unwrap().len());
        }
        let bytes = a.bytes.lock().unwrap().clone();
        // Attaching, the modes set; how often depends on how many full
        // redraws the attach made (tmux usually two, vtmux one when the
        // first waits for the startup output to be written,
        // server_client_check_redraw), which leaves the terminal the same.
        let mut on = Vec::new();
        for m in mouse_modes(&bytes[..marks[0]]) {
            if m.ends_with('h') && !on.contains(&m) {
                on.push(m);
            }
        }
        let mut got = vec![on.join(" ")];
        for pair in marks.windows(2) {
            got.push(mouse_modes(&bytes[pair[0]..pair[1]]).join(" "));
        }
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1][1], "?1006l ?1000l ?1002l ?1003l");
    assert_eq!(seen[1][2], "?1006l ?1000l ?1002l ?1003l ?1006h ?1000h");
}

/// The terminal's cursor as an observer of the client's output sees it:
/// shape, blinking and colour.
fn outer_cursor(a: &Attached) -> (vtmux_vt::CursorShape, bool, Option<(u8, u8, u8)>) {
    let t = a.screen();
    let m = t.screen_modes();
    (m.cursor_shape, m.cursor_blinking, t.cursor_colour())
}

/// `tty_update_cursor` and `tty_force_cursor_colour` (tty.c:767-879) via
/// `server_client_reset_state`: the client's terminal gets the cursor the
/// screen it looks at asks for. On xterm-256color (whose `cstyle` and
/// `ccolour` features `terminal-features` gives): the pane's DECSCUSR as
/// `Ss`, its OSC 12 as `Cs`; DECSCUSR 0 is `Se` (xterm's steady block);
/// with no style of its own the pane takes `cursor-style`; copy mode's
/// screen takes the global options (`Cr`, no colour); leaving it gives
/// the pane's back; detaching resets both (`tty_stop_tty`).
#[test]
fn cursor_style_and_colour_reach_the_terminal() {
    use vtmux_vt::CursorShape::{Bar, Block, Default, Underline};
    let red = Some((255, 0, 0));
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let what = bin.display().to_string();
        let w = World::new(bin);
        let mut a = w.attach(&[
            "new",
            "-s",
            "a",
            "-n",
            "w",
            "sh",
            "-c",
            r"printf A; read x; printf '\033[5 qB'; read x; printf '\033]12;red\007C'; read x; printf '\033[0 qD'; exec cat",
        ]);
        a.wait(|a| pane_text(a).starts_with('A'));
        let expect = |a: &Attached, want: (vtmux_vt::CursorShape, bool, Option<(u8, u8, u8)>)| {
            a.wait_labelled(&what, HANG, |a| outer_cursor(a) == want);
        };
        expect(&a, (Default, false, None));
        let steps: [(&[&str], _); 6] = [
            (&["send", "-t", "a", "Enter"], (Bar, true, None)),
            (&["send", "-t", "a", "Enter"], (Bar, true, red)),
            (&["send", "-t", "a", "Enter"], (Block, false, red)),
            (
                &["set", "-g", "cursor-style", "underline"],
                (Underline, false, red),
            ),
            (&["copy-mode", "-t", "a"], (Underline, false, None)),
            (
                &["send", "-t", "a", "-X", "cancel"],
                (Underline, false, red),
            ),
        ];
        for (step, want) in steps {
            assert!(w.cli(step).status.success(), "{step:?}");
            expect(&a, want);
        }
        assert!(w.cli(&["detach-client"]).status.success());
        a.exited(0);
        expect(&a, (Block, false, None));
    });
}

/// The last of the cursor codes xterm-ghostty's entry gives (`cnorm`,
/// `cvvis`, `Ss` and `Se`) in `bytes`: what the terminal's blink and style
/// were last set by.
fn last_cursor_code(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut codes = vec![
        ("cnorm".to_owned(), "\x1b[?12l\x1b[?25h".to_owned()),
        ("cvvis".to_owned(), "\x1b[?12;25h".to_owned()),
    ];
    codes.extend((0..=6).map(|n| (format!("Ss {n}"), format!("\x1b[{n} q"))));
    codes
        .into_iter()
        .filter_map(|(name, code)| text.rfind(&code).map(|at| (at, name)))
        .max()
        .map(|(_, name)| name)
}

/// `tty_update_cursor` (tty.c:789-879) on Ghostty with no cursor settings,
/// whose fresh start and `Se` (`ESC[0 q`) blink: the cursor blinks only
/// while the pane asks (`?12h`) and after the pane's DECSCUSR 0, which
/// tmux writes as `cnorm` then `Se`. Each show after a hide is `cnorm` and
/// the style again (tty.c:827-878), so that blink lasts until a redraw
/// hides the cursor: under tmux a full redraw, under vtmux, which hides it
/// for every frame (D14), the next frame (D-007). For each event: the last
/// cursor code written, and whether Ghostty blinks.
#[test]
fn a_ghostty_cursor_blinks_only_when_the_pane_asks() {
    par::each(&bins(), |bin| {
        let vtmux = *bin == bins()[0];
        let what = bin.display().to_string();
        let w = World::new(bin.clone());
        let script = r"stty -echo; printf A; read x; printf '\033[?12hB'; read x; printf '\033[?12lC'; read x; printf '\033[6 qD'; read x; printf 'E\033[0 q'; read x; printf F; exec cat";
        let new = ["new", "-d", "-s", "a", "-x", "40", "-y", "10"];
        assert!(
            w.cli(&[&new[..], &["sh", "-c", script]].concat())
                .status
                .success()
        );
        assert!(w.cli(&["set", "-g", "status", "off"]).status.success());
        let a = w.attach_env(
            &["attach", "-t", "a"],
            40,
            10,
            &[
                ("TERM", "xterm-ghostty"),
                ("TERMINFO_DIRS", TERMINFO_FIXTURES),
            ],
        );
        let bytes = || a.bytes.lock().unwrap().clone();
        let code = |s: &'static str| Some(s.to_owned());
        let enter: &[&str] = &["send", "-t", "a", "Enter"];
        // Each step's command, the pane's text after it, the last cursor
        // code it wrote and whether Ghostty blinks then.
        let steps = [
            (&[][..], "A", code("cnorm"), false),
            (enter, "AB", code("cvvis"), true),
            (enter, "ABC", code("cnorm"), false),
            (enter, "ABCD", code("Ss 6"), false),
            (enter, "ABCDE", code("Ss 0"), true),
            // tmux writes the cell as it is, with no hide; vtmux a frame.
            (enter, "ABCDEF", vtmux.then(|| "cnorm".to_owned()), !vtmux),
            (&["refresh-client"][..], "ABCDEF", code("cnorm"), false),
        ];
        let mut at = 0;
        for (step, text, last, blinks) in steps {
            if !step.is_empty() {
                assert!(w.cli(step).status.success(), "{what}: {step:?}");
            }
            let end = Instant::now() + HANG;
            loop {
                let all = bytes();
                let seen = (
                    pane_text(&a).starts_with(text),
                    last_cursor_code(&all[at..]),
                    common::ghostty_blinks(&all),
                );
                if seen == (true, last.clone(), blinks) {
                    at = all.len();
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "{what}: after {text}: {seen:?}: {:?}",
                    String::from_utf8_lossy(&all[at..])
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    });
}

/// `server_client_reset_state` (server-client.c:2280-2287) while the
/// active pane is in synchronized output: the terminal keeps the cursor
/// modes and style it has, so a program that sets a blinking bar inside a
/// synchronized update and a steady block before it ends (as an editor
/// redrawing does) never shows the bar, even with a redraw meanwhile,
/// which leaves the cursor hidden as it hid it. For
/// each event: the last cursor code written, whether Ghostty blinks and
/// the cursor's shape.
#[test]
fn a_synchronized_update_keeps_the_terminal_cursor() {
    use vtmux_vt::CursorShape::{Block, Default};
    par::each(&bins(), |bin| {
        let what = bin.display().to_string();
        let w = World::new(bin.clone());
        let synced = w.home.path().join("synced");
        let script = format!(
            r"stty -echo; printf A; read x; printf '\033[?2026h\033[5 qB'; : > '{}'; (while :; do sleep 0.2; printf '\033[?2026h'; done) & read x; kill $!; printf '\033[2 qC\033[?2026l'; exec cat",
            synced.display()
        );
        let new = ["new", "-d", "-s", "a", "-x", "40", "-y", "10"];
        assert!(
            w.cli(&[&new[..], &["sh", "-c", &script]].concat())
                .status
                .success()
        );
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let mut a = w.attach_env(
            &["attach", "-t", "a"],
            40,
            10,
            &[
                ("TERM", "xterm-ghostty"),
                ("TERMINFO_DIRS", TERMINFO_FIXTURES),
            ],
        );
        let code = |s: &'static str| Some(s.to_owned());
        let mut at = 0;
        let mut expect =
            |a: &Attached, text: &str, status: &str, last: Option<String>, blinks, shape| {
                let end = Instant::now() + HANG;
                loop {
                    let all = a.bytes.lock().unwrap().clone();
                    let seen = (
                        pane_text(a).starts_with(text) && status_row(a).starts_with(status),
                        last_cursor_code(&all[at..]),
                        common::ghostty_blinks(&all),
                        outer_cursor(a).0,
                    );
                    if seen == (true, last.clone(), blinks, shape) {
                        at = all.len();
                        return;
                    }
                    assert!(
                        Instant::now() < end,
                        "{what}: after {text}: {seen:?}: {:?}",
                        String::from_utf8_lossy(&all[at..])
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            };
        expect(&a, "A", "[a]", code("cnorm"), false, Default);
        assert!(w.cli(&["send", "-t", "a", "Enter"]).status.success());
        common::wait("the synchronized update", || synced.exists());
        // A redraw while it lasts (kept on past the 1 s timer): a message
        // on the status line, until a key, which then goes to the pane.
        assert!(w.cli(&["display", "-d", "0", "X"]).status.success());
        expect(&a, "A", "X", None, false, Default);
        a.keys(b"\r");
        expect(&a, "ABC", "[a]", code("Ss 2"), false, Block);
    });
}

/// `tty_update_cursor` (tty.c:805) hides the cursor with `civis` and
/// `tty_update_mode` shows it with `cnorm`. On the Linux console those are
/// `ESC[?25l ESC[?1c` and `ESC[?25h ESC[?0c`, so every hide carries the
/// `?1c` (the console keeps its hardware cursor off after a bare
/// `ESC[?25h`), and the last of the two a shown cursor leaves is `cnorm`'s.
#[test]
fn the_console_cursor_is_hidden_with_civis() {
    // The console's cursor is off at the end of `text`: the last of its
    // hides, DECTCEM or `?1c`, is later than the last of its shows.
    let hidden = |text: &str| {
        let last = |pat: &str| text.rfind(pat);
        let off = last("\x1b[?25l").max(last("\x1b[?1c"));
        let on = last("\x1b[?25h").max(last("\x1b[?0c"));
        off > on
    };
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let what = bin.display().to_string();
        let w = World::new(bin);
        let script = r"stty -echo; printf A; read x; printf '\033[?25l'; read x; printf '\033[?25hB'; exec cat";
        let new = ["new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "10"];
        assert!(
            w.cli(&[&new[..], &["sh", "-c", script]].concat())
                .status
                .success()
        );
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let a = w.attach_env(&["attach", "-t", "a"], 40, 10, &[("TERM", "linux")]);
        a.wait(|a| pane_text(a).starts_with('A'));
        a.wait_labelled(&what, HANG, |a| !hidden(&a.text()));
        let at = a.text().len();
        assert!(w.cli(&["send", "-t", "a", "Enter"]).status.success());
        a.wait_labelled(&what, HANG, |a| {
            a.text()[at..].contains("\x1b[?25l\x1b[?1c") && hidden(&a.text())
        });
        assert!(w.cli(&["send", "-t", "a", "Enter"]).status.success());
        a.wait_labelled(&what, HANG, |a| {
            pane_text(a).starts_with("AB") && !hidden(&a.text())
        });
        // No hide anywhere is a bare DECTCEM.
        let text = a.text();
        assert_eq!(
            text.matches("\x1b[?25l").count(),
            text.matches("\x1b[?25l\x1b[?1c").count(),
            "{what}: {text:?}"
        );
    });
}

/// `server_client_reset_state` (server-client.c:2240-2276) hides the
/// pane's cursor, at its place, where `window_visible_ranges` says no
/// window cell shows: under a floating pane, and in the window's last
/// column while a wrap is pending (one past the window). It also hides it
/// in the columns of a shown overlay scrollbar.
#[test]
fn the_cursor_hides_where_its_cell_does_not_show() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let what = bin.display().to_string();
        let w = World::new(bin);
        let script = r"stty -echo; i=0; while [ $i -lt 30 ]; do echo $i; i=$((i+1)); done; printf '\033[2J\033[4;10HA'; read x; printf '\r%079dB' 0; exec cat";
        let new = ["new", "-d", "-s", "a", "-n", "w", "-x", "80", "-y", "23"];
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{what}: {args:?}");
        ok(&[&new[..], &["sh", "-c", script]].concat());
        ok(&["set", "-g", "status-right", ""]);
        ok(&["selectp", "-t", "%0", "-T", "t"]);
        let a = w.attach_sized(&["attach", "-t", "a"], 80, 24);
        let cursor = |shown: bool, at: (u16, u16)| {
            move |a: &Attached| {
                let t = a.screen();
                t.screen_modes().cursor_visible == shown && t.cursor() == at
            }
        };
        a.wait_labelled(&what, HANG, |a| {
            pane_text(a).contains('A') && cursor(true, (10, 3))(a)
        });
        // A floating pane over the cursor's cell (4,2 40x6 by default).
        ok(&["new-pane", "-d", "-t", "a", "cat", "-"]);
        a.wait_labelled(&what, HANG, cursor(false, (10, 3)));
        ok(&["kill-pane", "-t", "%1"]);
        a.wait_labelled(&what, HANG, cursor(true, (10, 3)));
        // A full line: the wrap pending at column 80 is outside the window.
        // tmux's update as the line is written leaves the cursor shown; its
        // redraw (here asked for, else 5 s after the attach) hides it.
        ok(&["send", "-t", "%0", "Enter"]);
        a.wait_labelled(&what, HANG, |a| pane_text(a).contains("0B"));
        ok(&["refresh-client"]);
        a.wait_labelled(&what, HANG, cursor(false, (79, 3)));
        // Copy mode's cursor in the last column, under a modal scrollbar
        // shown by a scroll, and in the first.
        ok(&["set", "-g", "pane-scrollbars", "modal"]);
        ok(&["set", "-g", "pane-scrollbars-timeout", "60000"]);
        ok(&["copy-mode", "-t", "%0"]);
        ok(&["send", "-X", "-t", "%0", "scroll-up"]);
        ok(&["send", "-X", "-t", "%0", "scroll-down"]);
        ok(&["send", "-X", "-t", "%0", "end-of-line"]);
        a.wait_labelled(&what, HANG, cursor(false, (79, 3)));
        ok(&["send", "-X", "-t", "%0", "start-of-line"]);
        a.wait_labelled(&what, HANG, cursor(true, (0, 3)));
    });
}

/// `tty_update_features` and `tty_stop_tty` (tty.c:506, 565): a terminal
/// with the `appesc` feature (mintty's) gets `Enesc` once its features
/// are known and `Dsesc` when the client detaches.
#[test]
fn application_escape_mode_follows_the_appesc_feature() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let what = bin.display().to_string();
        let w = World::new(bin);
        assert!(
            w.cli(&["new", "-d", "-s", "a", "-n", "w", "cat", "-"])
                .status
                .success()
        );
        let features = ["set", "-as", "terminal-features", ",xterm*:appesc"];
        assert!(w.cli(&features).status.success());
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| a.text().contains("\x1b[c"));
        // The terminal's DA reply: its features are known now.
        a.keys(b"\x1b[?62;22c");
        a.wait_labelled(&what, HANG, |a| a.text().contains("\x1b[?7727h"));
        assert!(!a.text().contains("\x1b[?7727l"), "{what}");
        assert!(w.cli(&["detach-client"]).status.success());
        a.exited(0);
        a.wait_labelled(&what, HANG, |a| a.text().contains("\x1b[?7727l"));
    });
}

/// `server_client_reset_state` (server-client.c:2197-2209, 2294-2308) takes
/// the modes from `wp->screen`, which is the mode's own screen while a pane
/// is in copy mode, a tree or the clock (`window_pane_set_mode`), and a
/// mode's screen asks for no mouse. With `mouse` off the terminal stops
/// reporting while the active pane is in a mode, so a drag selects in the
/// terminal; with it on, a pane in a mode does not count for all-motion.
/// For each step: the mouse tracking the client's terminal is left in.
#[test]
fn a_pane_in_a_mode_asks_the_terminal_for_no_mouse() {
    use vtmux_vt::MouseTracking::{All, Button, None as Off};
    par::each(&bins(), |bin| {
        let what = bin.display().to_string();
        let w = World::new(bin.clone());
        // Each pane prints what it reads, raw: its input is its modes.
        let pane = ["sh", "-c", "stty raw -echo; exec cat"];
        let new = ["new", "-d", "-s", "a", "-n", "w", "-x", "80", "-y", "23"];
        assert!(w.cli(&[&new[..], &pane[..]].concat()).status.success());
        assert!(w.cli(&["set", "-g", "mouse", "off"]).status.success());
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let a = w.attach_sized(&["attach", "-t", "a"], 80, 24);
        let steps: [(&[&str], _); 10] = [
            (&["send", "-t", "a:w.0", "-l", "\x1b[?1002h"], Button),
            (&["copy-mode", "-t", "a:w.0"], Off),
            (&["send", "-t", "a:w.0", "-X", "cancel"], Button),
            (&["choose-tree", "-t", "a:w.0"], Off),
            (&["send", "-t", "a:w.0", "q"], Button),
            (&["set", "-g", "mouse", "on"], Button),
            (&["send", "-t", "a:w.0", "-l", "\x1b[?1003h"], All),
            (&["clock-mode", "-t", "a:w.0"], Button),
            // A pane in a mode beside the active one does not count.
            (
                &["splitw", "-d", "-t", "a:w.0", "sh", "-c", "exec cat"],
                Button,
            ),
            (&["selectp", "-t", "a:w.1"], Button),
        ];
        let tracking = |a: &Attached| a.screen().mouse_modes().tracking;
        a.wait_labelled(&what, HANG, |a| status_row(a).starts_with("[a]"));
        for (step, want) in steps {
            assert!(w.cli(step).status.success(), "{what}: {step:?}");
            let end = Instant::now() + HANG;
            while tracking(&a) != want {
                assert!(
                    Instant::now() < end,
                    "{what}: after {step:?}: {:?}, not {want:?}",
                    tracking(&a)
                );
                thread::sleep(Duration::from_millis(10));
            }
            // A step that leaves the tracking as it was must not change it
            // a moment later either.
            thread::sleep(Duration::from_millis(300));
            assert_eq!(tracking(&a), want, "{what}: after {step:?}");
        }
        // Leaving the mode with the other pane active: all-motion again.
        assert!(w.cli(&["send", "-t", "a:w.0", "q"]).status.success());
        a.wait_labelled(&what, HANG, |a| tracking(a) == All);
    });
}

/// `tty_update_features` (tty.c:552-575) ends in `tty_invalidate`
/// (tty.c:2305-2327): every mode is written again, so capabilities a
/// terminal's reply brings take effect at once. On `vt100` (no `kmous`,
/// `Ss` or `Cs`) the pane's mouse mode, cursor style and colour reach the
/// terminal only once its XTVERSION reply names Ghostty, whose features
/// have them (tty-keys.c:1735-1736, tty-features.c:643).
#[test]
fn a_terminal_reply_that_adds_capabilities_writes_the_modes() {
    use vtmux_vt::MouseTracking::{Button, None as Off};
    par::each(&bins(), |bin| {
        let what = bin.display().to_string();
        let w = World::new(bin.clone());
        let pane = ["sh", "-c", "stty raw -echo; exec cat"];
        let new = ["new", "-d", "-s", "a", "-x", "80", "-y", "23"];
        assert!(w.cli(&[&new[..], &pane[..]].concat()).status.success());
        assert!(w.cli(&["set", "-g", "mouse", "off"]).status.success());
        assert!(w.cli(&["set", "-g", "status-right", ""]).status.success());
        let modes = "\x1b[?1002h\x1b[5 q\x1b]12;#ff0000\x07";
        assert!(w.cli(&["send", "-t", "a", "-l", modes]).status.success());
        common::wait("the pane's modes", || {
            display(&w, "#{mouse_button_flag}#{cursor_shape}#{cursor_colour}") == "1bar#ff0000"
        });
        let mut a = w.attach_env(&["attach", "-t", "a"], 80, 24, &[("TERM", "vt100")]);
        let seen = |a: &Attached| {
            let t = a.screen();
            (
                t.mouse_modes().tracking,
                t.screen_modes().cursor_shape,
                t.cursor_colour(),
            )
        };
        a.wait_labelled(&what, HANG, |a| status_row(a).starts_with("[a]"));
        assert_eq!(seen(&a).0, Off, "{what}");
        assert_eq!(seen(&a).2, None, "{what}");
        // XTVERSION's reply, before the queries time out (5 s).
        a.keys(b"\x1bP>|ghostty 1.2.0\x1b\\");
        let want = (Button, vtmux_vt::CursorShape::Bar, Some((255, 0, 0)));
        a.wait_labelled(&what, HANG, |a| seen(a) == want);
    });
}

/// `server_client_reset_state` with a window menu (server-client.c:
/// 2201-2203, menu.c:633-634): the menu's screen gives the modes, all
/// motion when it takes the mouse (opened by a mouse event or with -M),
/// none when it does not, whatever `mouse` is; `mouse on` then adds
/// button mode (server-client.c:2294-2308) but not, under a menu, the
/// panes' all-motion.
#[test]
fn outer_mouse_modes_under_a_menu() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let mut a = w.attach(&["new", "-s", "a", "-n", "w", "cat"]);
        a.wait(|a| mouse_modes(&a.bytes.lock().unwrap()).contains(&"?1002h".to_owned()));
        thread::sleep(Duration::from_millis(300));
        let mut marks = vec![a.bytes.lock().unwrap().len()];
        let menu = |m: &str| -> Vec<String> {
            let mut v = vec!["display-menu".to_owned()];
            v.extend(m.split_whitespace().map(str::to_owned));
            v.extend(["-x", "0", "-y", "5", "A", "a", ""].map(str::to_owned));
            v
        };
        // A CLI step, or None: `q` typed to the client, closing the menu.
        let steps: [Option<Vec<String>>; 7] = [
            Some(menu("")),
            None,
            Some(menu("-M")),
            None,
            Some(vec![
                "set".into(),
                "-g".into(),
                "mouse".into(),
                "off".into(),
            ]),
            Some(menu("-M")),
            None,
        ];
        for step in steps {
            match step {
                Some(args) => {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    assert!(w.cli(&args).status.success());
                }
                None => a.keys(b"q"),
            }
            thread::sleep(Duration::from_millis(400));
            marks.push(a.bytes.lock().unwrap().len());
        }
        let bytes = a.bytes.lock().unwrap().clone();
        let mut got = Vec::new();
        for pair in marks.windows(2) {
            got.push(mouse_modes(&bytes[pair[0]..pair[1]]).join(" "));
        }
        got
    });
    assert_eq!(seen[0], seen[1]);
    let all = "?1006l ?1000l ?1002l ?1003l ?1006h ?1000h ?1002h ?1003h";
    let button = "?1006l ?1000l ?1002l ?1003l ?1006h ?1000h ?1002h";
    let off = "?1006l ?1000l ?1002l ?1003l";
    assert_eq!(seen[1], ["", "", all, button, off, all, off]);
}

/// `server_client_check_mouse` and the default bindings: a click selects the
/// pane under it (`MouseDown1Pane`), a click on a window in the status line
/// switches to it (`MouseDown1Status`), the wheel over the status line
/// moves between windows (`WheelUpStatus`, `WheelDownStatus`).
#[test]
fn clicks_select_panes_and_windows() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(bin, &[]);
        let mut got = vec![display(&w, "#{pane_index}")];
        a.keys(&click(3, 3));
        got.push(settles(&w, "#{pane_index}", "0"));
        a.keys(&click(30, 3));
        got.push(settles(&w, "#{pane_index}", "1"));
        // "[a] 0:w* 1:x": window 1 is at columns 10-12.
        a.keys(&click(11, 10));
        got.push(settles(&w, "#{window_index}", "1"));
        // The wheel over a window in the list.
        a.keys(b"\x1b[<64;6;10M");
        got.push(settles(&w, "#{window_index}", "0"));
        a.keys(b"\x1b[<65;6;10M");
        got.push(settles(&w, "#{window_index}", "1"));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], ["1", "0", "1", "1", "0", "1"]);
}

/// The legacy X10 report (`ESC [ M` and three bytes from 32/33,
/// tty-keys.c:1246-1271) clicks too, positions past 0x7f included.
#[test]
fn x10_reports_click() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(bin, &[&["resize-window", "-t", "a", "-x", "140"]]);
        let mut got = vec![display(&w, "#{pane_index}")];
        // Press at 3,3 (bytes 0x20+0, 0x20+3, 0x20+3), release.
        a.keys(b"\x1b[M\x20\x23\x23\x1b[M\x23\x23\x23");
        got.push(settles(&w, "#{pane_index}", "0"));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], ["1", "0"]);
}

/// A binding's commands run with the mouse event: `=` is the pane under
/// the pointer and the mouse formats describe it (format.c:2032-2125,
/// cmd-find.c:1027-1056); on the status line, the status formats.
#[test]
fn mouse_formats_and_target_in_a_binding() {
    let f =
        "#{mouse_x},#{mouse_y},#{mouse_pane},#{mouse_status_line},#{mouse_status_range}|#{pane_id}";
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(
            bin,
            &[
                &["bind", "-n", "MouseDown1Pane", "set", "-gF", "@m", f],
                &["bind", "-n", "MouseDown1Status", "set", "-gF", "@m", f],
                &["bind", "-n", "MouseDown1StatusLeft", "set", "-gF", "@m", f],
                &[
                    "bind",
                    "-n",
                    "MouseDown3Pane",
                    "set",
                    "-gF",
                    "@m",
                    "#{pane_id}",
                ],
            ],
        );
        let mut got = Vec::new();
        for (x, y) in [(5, 4), (25, 2), (11, 10), (2, 10)] {
            w.cli(&["set", "-gu", "@m"]);
            a.keys(&click(x, y));
            a.wait(|_| !user_option(&w, "@m").is_empty());
            got.push(user_option(&w, "@m"));
        }
        // The binding's current target is the pane under the pointer.
        w.cli(&["set", "-gu", "@m"]);
        a.keys(b"\x1b[<2;5;4M\x1b[<2;5;4m");
        a.wait(|_| !user_option(&w, "@m").is_empty());
        got.push(user_option(&w, "@m"));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(
        seen[1],
        [
            "4,3,%0,,|%0",
            "3,1,%1,,|%1",
            "10,0,%2,0,window|%2",
            "1,0,%1,0,left|%1",
            "%0"
        ]
    );
}

/// `server_client_click_timer`: a second click is `SecondClick` at once and
/// `DoubleClick` only once the 300 ms timeout passes without a third; a
/// third click is `TripleClick` at once and no `DoubleClick` follows.
#[test]
fn double_click_waits_for_the_timeout_triple_click_does_not() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(
            bin,
            &[
                &["bind", "-n", "SecondClick1Pane", "set", "-g", "@s", "1"],
                &["bind", "-n", "DoubleClick1Pane", "set", "-g", "@d", "1"],
                &["bind", "-n", "TripleClick1Pane", "set", "-g", "@t", "1"],
            ],
        );
        let mut c = click(5, 4);
        c.extend(click(5, 4));
        a.keys(&c);
        a.wait(|_| user_option(&w, "@s") == "1");
        let early = user_option(&w, "@d");
        a.wait(|_| user_option(&w, "@d") == "1");
        let mut got = vec![format!("double: early {early:?}")];
        w.cli(&["set", "-gu", "@d"]);
        w.cli(&["set", "-gu", "@s"]);
        thread::sleep(Duration::from_millis(400));
        let mut c = click(5, 4);
        c.extend(click(5, 4));
        c.extend(click(5, 4));
        a.keys(&c);
        a.wait(|_| user_option(&w, "@t") == "1");
        thread::sleep(Duration::from_millis(500));
        got.push(format!(
            "triple: s {:?} d {:?}",
            user_option(&w, "@s"),
            user_option(&w, "@d")
        ));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], ["double: early \"\"", "triple: s \"1\" d \"\""]);
}

/// The owner's `bind -n MouseDown1StatusLeft choose-tree -s`: a click on
/// the session name opens the tree; in the tree a click selects a row and
/// a double click chooses it (mode-tree.c:1582-1617).
#[test]
fn status_left_click_opens_choose_tree_and_rows_click() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(
            bin,
            &[
                &["new", "-d", "-s", "b", "-n", "bw", "cat"],
                &["bind", "-n", "MouseDown1StatusLeft", "choose-tree", "-s"],
            ],
        );
        let mut got = Vec::new();
        a.keys(&click(2, 10));
        got.push(settles(&w, "#{pane_mode}", "tree-mode"));
        // The tree is in the active (right) pane, rows "(0) + a: ..." and
        // "(1) + b: ...". A click on the second selects it, a double click
        // chooses session b.
        a.keys(&click(26, 2));
        thread::sleep(Duration::from_millis(400));
        got.push(pane_text(&a).lines().nth(1).unwrap_or("").to_owned());
        let mut c = click(26, 2);
        c.extend(click(26, 2));
        a.keys(&c);
        let end = Instant::now() + HANG;
        let session = || {
            String::from_utf8_lossy(&w.cli(&["display", "-p", "#{client_session}"]).stdout)
                .trim()
                .to_owned()
        };
        while session() != "b" && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        got.push(session());
        got.push(display(&w, "#{pane_mode}"));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1][2..], ["b", ""]);
}

/// With `status-position top` the status line is row 1 and the panes start
/// below it (server-client.c:1029-1035).
#[test]
fn status_position_top_moves_the_window_down() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(bin, &[&["set", "-g", "status-position", "top"]]);
        let mut got = vec![];
        a.keys(&click(3, 2));
        got.push(settles(&w, "#{pane_index}", "0"));
        a.keys(&click(11, 1));
        got.push(settles(&w, "#{window_index}", "1"));
        got
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], ["0", "1"]);
}

/// A read-only client's mouse events do nothing (server-client.c:1477).
#[test]
fn read_only_client_drops_mouse_events() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        for cmd in [
            &[
                "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
            ][..],
            &["splitw", "-h", "-t", "a", "cat"],
            &["set", "-g", "status-right", ""],
        ] {
            assert!(w.cli(cmd).status.success());
        }
        let mut a = w.attach(&["attach", "-r", "-t", "a"]);
        a.wait(|a| pane_text(a).contains("[a]"));
        a.keys(&click(3, 3));
        thread::sleep(Duration::from_millis(400));
        display(&w, "#{pane_index}")
    });
    assert_eq!(seen[0], seen[1]);
    assert_eq!(seen[1], "1");
}

/// A pane program that turns on the mouse modes `modes` (printf escapes),
/// prints [`RECORDING`], then copies what it reads, raw, to `file`.
fn mouse_recorder(file: &std::path::Path, modes: &str) -> String {
    format!(
        "stty raw -echo; printf '{modes}{RECORDING}'; exec cat > {}",
        file.display()
    )
}

/// What [`mouse_recorder`] prints after its modes.
const RECORDING: &str = "recording";

/// Wait for a [`mouse_recorder`] on `a`'s screen: the server has its
/// modes, so the next event goes by them, not by the shell's. The
/// recording file existing is not enough: it can be there before the
/// server has read the modes (CI flake of
/// `wheel_up_pane_enters_copy_mode_or_forwards`).
fn recorder_ready(a: &Attached, file: &std::path::Path) {
    a.wait(|a| pane_text(a).contains(RECORDING));
    common::wait(&file.display().to_string(), || file.exists());
}

/// Type `.` and wait (at most [`HANG`]) for `file` to end with it: everything
/// before it has reached the pane. The bytes before the `.`; a timeout
/// names case `what` and shows the screen.
fn recorded(a: &mut Attached, file: &std::path::Path, what: &str) -> String {
    a.keys(b".");
    let end = Instant::now() + HANG;
    loop {
        let bytes = std::fs::read(file).unwrap_or_default();
        if let Some(b) = bytes.strip_suffix(b".") {
            return String::from_utf8_lossy(b).escape_debug().to_string();
        }
        assert!(
            Instant::now() < end,
            "{what}: the `.` never reached the pane; recorded {bytes:?}, screen:\n{}",
            pane_text(a)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The events [`mouse_forwarding_matches_tmux`] sends, as SGR or X10 at
/// 1-based client cells: a click on the left pane (no mouse modes), then
/// on the recorder: press, drag, release (a drag end), motion with no
/// button, wheel up and down, buttons 2 and 3, a C- press.
fn forwarded_events(x10: bool) -> Vec<u8> {
    let events: [(u32, u32, u32, bool); 14] = [
        (0, 5, 4, false),
        (0, 5, 4, true),
        (0, 25, 4, false),
        (32, 26, 5, false),
        (0, 26, 5, true),
        (35, 27, 6, false),
        (64, 25, 4, false),
        (65, 25, 4, false),
        (1, 24, 3, false),
        (1, 24, 3, true),
        (2, 28, 7, false),
        (2, 28, 7, true),
        (16, 40, 10, false),
        (16, 40, 10, true),
    ];
    let mut out = Vec::new();
    for (b, x, y, release) in events {
        if x10 {
            let b = if release { 3 } else { b };
            out.extend_from_slice(b"\x1b[M");
            out.extend([b + 32, x + 32, y + 32].map(|v| u8::try_from(v).unwrap()));
        } else {
            let end = if release { 'm' } else { 'M' };
            out.extend(format!("\x1b[<{b};{x};{y}{end}").into_bytes());
        }
    }
    out
}

/// input-keys.c `input_key_get_mouse` through the default bindings
/// (`send -M`) and the unbound path (`input_key_pane`, only to the pane
/// under the pointer): the bytes a program gets for each of 1000, 1002 and
/// 1003 with no extension, 1005 or 1006, for SGR and X10 reports from the
/// terminal, at its own position (the right pane, below a top status line);
/// and with `mouse off`, where every event is forwarded unbound.
#[test]
fn mouse_forwarding_matches_tmux() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut got = Vec::new();
        let mut cases = Vec::new();
        for tracking in ["1000", "1002", "1003"] {
            for ext in ["", "1005", "1006"] {
                for x10 in [false, true] {
                    cases.push((tracking, ext, x10, "on"));
                }
            }
        }
        cases.push(("1002", "1006", false, "off"));
        cases.push(("1003", "", true, "off"));
        for (tracking, ext, x10, mouse) in cases {
            let w = World::new(bin.clone());
            let file = w.home.path().join("mouse");
            let mut modes = format!(r"\033[?{tracking}h");
            if !ext.is_empty() {
                write!(modes, r"\033[?{ext}h").unwrap();
            }
            let script = mouse_recorder(&file, &modes);
            for cmd in [
                &[
                    "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
                ][..],
                &["splitw", "-h", "-t", "a", "sh", "-c", &script],
                &["set", "-g", "status-right", ""],
                &["set", "-g", "status-position", "top"],
                &["set", "-g", "mouse", mouse],
            ] {
                assert!(w.cli(cmd).status.success(), "{cmd:?}");
            }
            common::wait("mouse_any_flag", || {
                display_t(&w, "a:0.1", "#{mouse_any_flag}") == "1"
            });
            let mut a = w.attach(&["attach", "-t", "a"]);
            a.wait(|a| pane_text(a).contains("[a]"));
            a.keys(&forwarded_events(x10));
            let what = format!(
                "{tracking} {ext:4} {} mouse {mouse}",
                if x10 { "x10" } else { "sgr" }
            );
            got.push(format!("{what}: {}", recorded(&mut a, &file, &what)));
        }
        got
    });
    assert_eq!(
        seen[1][16],
        concat!(
            r"1003 1006 sgr mouse on: \u{1b}[<0;4;3M\u{1b}[<32;5;4M\u{1b}[<0;5;4m",
            r"\u{1b}[<35;6;5M\u{1b}[<64;4;3M\u{1b}[<65;4;3M\u{1b}[<1;3;2M\u{1b}[<1;3;2m",
            r"\u{1b}[<2;7;6M\u{1b}[<2;7;6m\u{1b}[<16;19;9M\u{1b}[<16;19;9m"
        ),
        "tmux 3.8"
    );
    for (v, t) in seen[0].iter().zip(&seen[1]) {
        assert_eq!(v, t, "vtmux (left) vs tmux 3.8 (right)");
    }
}

/// input-keys.c:767-789: X10 clamps a position past 0xff - 0x21 to 0xff;
/// UTF-8 (1005) writes it as two bytes; SGR (1006) needs an SGR report
/// from the terminal and falls back to X10 for an X10 one.
#[test]
fn mouse_forwarding_far_columns() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut got = Vec::new();
        for (ext, report) in [
            ("", "sgr"),
            ("1005", "sgr"),
            ("1006", "sgr"),
            ("1006", "x10"),
        ] {
            let w = World::new(bin.clone());
            let file = w.home.path().join("mouse");
            let mut modes = r"\033[?1000h".to_owned();
            if !ext.is_empty() {
                write!(modes, r"\033[?{ext}h").unwrap();
            }
            let mut a = w.attach_sized(
                &[
                    "set",
                    "-g",
                    "status",
                    "off",
                    ";",
                    "new",
                    "-s",
                    "a",
                    "-n",
                    "w",
                    "sh",
                    "-c",
                    &mouse_recorder(&file, &modes),
                ],
                240,
                5,
            );
            common::wait("mouse_any_flag", || display(&w, "#{mouse_any_flag}") == "1");
            // A click at column 230, row 2.
            if report == "sgr" {
                a.keys(b"\x1b[<0;230;2M\x1b[<0;230;2m");
            } else {
                a.keys(b"\x1b[M\x20\xff\x22\x1b[M\x23\xff\x22");
            }
            let what = format!("{ext} {report}");
            got.push(format!("{what}: {}", recorded(&mut a, &file, &what)));
        }
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// The default `WheelUpPane` (`if -F '#{||:#{alternate_on},#{pane_in_mode},
/// #{mouse_any_flag}}' { send -M } { copy-mode -e }`): over a shell the
/// wheel enters copy mode; a pane with `?1000h` gets it; on the alternate
/// screen with no mouse mode nothing happens (tmux does not make arrow
/// keys of it). Motion in the prefix table goes to a `?1003h` pane and
/// keeps the prefix (server-client.c:1655-1661).
#[test]
fn wheel_up_pane_enters_copy_mode_or_forwards() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut got = Vec::new();
        for modes in [
            "",
            r"\033[?1000h",
            r"\033[?1049h",
            r"\033[?1003h\033[?1006h",
        ] {
            let w = World::new(bin.clone());
            let file = w.home.path().join("mouse");
            let mut a = w.attach(&[
                "set",
                "-g",
                "status-right",
                "",
                ";",
                "bind",
                "x",
                "set",
                "-g",
                "@p",
                "1",
                ";",
                "new",
                "-s",
                "a",
                "-n",
                "w",
                "sh",
                "-c",
                &mouse_recorder(&file, modes),
            ]);
            a.wait(|a| pane_text(a).contains("[a]"));
            recorder_ready(&a, &file);
            a.keys(b"\x1b[<64;5;3M");
            if modes.contains("1003") {
                a.keys(b"\x02\x1b[<35;6;4Mx");
                a.wait(|_| user_option(&w, "@p") == "1");
            }
            // Over the shell: copy mode, then out of it so `.` reaches the
            // pane. Otherwise the `.` after the wheel shows it was handled.
            let mode = if modes.is_empty() {
                let mode = settles(&w, "#{pane_in_mode}", "1");
                a.keys(b"q");
                settles(&w, "#{pane_in_mode}", "0");
                mode
            } else {
                String::new()
            };
            let bytes = recorded(&mut a, &file, &format!("modes {modes:?}"));
            let mode = if mode.is_empty() {
                display(&w, "#{pane_in_mode}")
            } else {
                mode
            };
            got.push(format!(
                "{modes}: in mode {mode}, alternate {}, got {}",
                display(&w, "#{alternate_on}"),
                bytes
            ));
        }
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(
        seen[1],
        [
            ": in mode 1, alternate 0, got ",
            r"\033[?1000h: in mode 0, alternate 0, got \u{1b}[M`%#",
            r"\033[?1049h: in mode 0, alternate 1, got ",
            r"\033[?1003h\033[?1006h: in mode 0, alternate 0, got \u{1b}[<64;5;3M\u{1b}[<35;6;4M",
        ]
    );
}

/// The layout and pane sizes of session `a`'s current window.
fn geometry(w: &World) -> String {
    String::from_utf8_lossy(
        &w.cli(&[
            "list-panes",
            "-t",
            "a",
            "-F",
            "#{pane_id} #{pane_left},#{pane_top} #{pane_width}x#{pane_height}",
        ])
        .stdout,
    )
    .trim()
    .to_owned()
}

/// Wait (at most [`HANG`]) for `read` to stop changing and differ from
/// `before`; what it was last.
fn changed(before: &str, read: impl Fn() -> String) -> String {
    let end = Instant::now() + HANG;
    let mut last = read();
    while last == before && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
        last = read();
    }
    stable(Duration::from_millis(300), read)
}

/// `MouseDrag1Border { resize-pane -M }` (cmd-resize-pane.c:194-221,
/// 357-420): dragging the vertical border moves it with the mouse, and so
/// does the horizontal one in a nested split; the drag keeps resizing
/// (`KEYC_DRAGGING`) until the release.
#[test]
fn border_drag_resizes_panes() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = mouse_world(bin, &[&["splitw", "-v", "-t", "a:0.1", "cat"]]);
        let mut got = vec![geometry(&w)];
        // The vertical border is column 20 (1-based 21); drag it to 15,
        // then 12, then release.
        a.keys(b"\x1b[<0;21;3M\x1b[<32;18;3M\x1b[<32;15;3M\x1b[<32;12;3M\x1b[<0;12;3m");
        got.push(changed(&got[0], || geometry(&w)));
        // The horizontal border of the right column is row 4 (1-based 5):
        // up two rows.
        let before = got[1].clone();
        a.keys(b"\x1b[<0;30;5M\x1b[<32;30;4M\x1b[<32;30;3M\x1b[<0;30;3m");
        got.push(changed(&before, || geometry(&w)));
        // Back to the right, past where it started.
        let before = got[2].clone();
        a.keys(b"\x1b[<0;13;3M\x1b[<32;15;3M\x1b[<32;19;3M\x1b[<32;25;3M\x1b[<0;25;3m");
        got.push(changed(&before, || geometry(&w)));
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(seen[1][1], "%0 0,0 11x9\n%1 12,0 28x4\n%3 12,5 28x4");
    assert_eq!(seen[1][2], "%0 0,0 11x9\n%1 12,0 28x2\n%3 12,3 28x6");
    assert_eq!(seen[1][3], "%0 0,0 23x9\n%1 24,0 16x2\n%3 24,3 16x6");
}

/// One write holding a whole border drag (a terminal under load batches
/// motion reports into one read): every motion still fires
/// `window-layout-changed` and a control `%layout-change` with the layout
/// at that step, the clamped ones too (cmd-resize-pane.c:357-420 runs per
/// `KEYC_DRAGGING` event). Hook count and control sequence match tmux 3.8.
#[test]
fn border_drag_in_one_read_fires_each_step() {
    // Press, motions, release; SGR 1-based.
    let drags: [(&str, &[&str], &str); 3] = [
        (
            "horizontal",
            &[],
            "\x1b[<0;21;3M\x1b[<32;18;3M\x1b[<32;15;3M\x1b[<32;12;3M\x1b[<32;9;3M\x1b[<0;9;3m",
        ),
        // 21>10>1>30: the 1-column step is clamped and still reported.
        (
            "clamped",
            &[],
            "\x1b[<0;21;3M\x1b[<32;10;3M\x1b[<32;1;3M\x1b[<32;30;3M\x1b[<0;30;3m",
        ),
        (
            "vertical",
            &["splitw", "-v", "-t", "a:0.1", "cat"],
            "\x1b[<0;30;5M\x1b[<32;30;7M\x1b[<32;30;9M\x1b[<32;30;3M\x1b[<0;30;3m",
        ),
    ];
    for (what, split, bytes) in drags {
        let mut seen = Vec::new();
        for bin in bins() {
            let mut cmds: Vec<&[&str]> = Vec::new();
            if !split.is_empty() {
                cmds.push(split);
            }
            cmds.push(&["set", "-g", "@n", ""]);
            cmds.push(&[
                "set-hook",
                "-g",
                "window-layout-changed",
                "set -gaF @n ' L'",
            ]);
            let (w, mut a) = mouse_world(bin, &cmds);
            let mut control = Command::new(&w.bin)
                .args(w.args())
                .args(["-C", "attach", "-t", "a"])
                .env_clear()
                .envs(w.env())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut out = control.stdout.take().unwrap();
            let reader = thread::spawn(move || {
                let mut s = String::new();
                let _ = std::io::Read::read_to_string(&mut out, &mut s);
                s
            });
            // The control client is attached once it is listed.
            common::wait(what, || {
                String::from_utf8_lossy(&w.cli(&["lsc"]).stdout)
                    .lines()
                    .count()
                    >= 2
            });
            assert!(w.cli(&["set", "-g", "@n", ""]).status.success());
            a.keys(bytes.as_bytes());
            let hooks = stable(Duration::from_millis(500), || {
                String::from_utf8_lossy(&w.cli(&["show", "-gv", "@n"]).stdout).into_owned()
            });
            drop(control.stdin.take());
            let _ = control.wait();
            let layouts: Vec<String> = reader
                .join()
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("%layout-change"))
                .map(|l| l.split(' ').nth(2).unwrap_or_default().to_owned())
                .collect();
            seen.push((hooks, layouts, geometry(&w)));
        }
        assert_eq!(seen[0], seen[1], "{what}: vtmux (left) vs tmux 3.8 (right)");
        let (hooks, layouts, _) = &seen[1];
        assert_eq!(
            hooks.trim().split(' ').count(),
            layouts.len(),
            "{what}: one hook per %layout-change: {hooks:?} {layouts:?}"
        );
        assert!(layouts.len() >= 3, "{what}: {layouts:?}");
    }
}

/// A 40x10 client on session `a`, one pane printing `lines` then reading
/// raw (so the screen is the lines), status-right and the pane title
/// pinned, then `cmds`.
fn text_world(bin: PathBuf, lines: &str, cmds: &[&[&str]]) -> (World, Attached) {
    let w = World::new(bin);
    let script = format!("stty raw -echo; printf '{lines}'; exec cat");
    for cmd in [
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", &script,
        ][..],
        &["set", "-g", "status-right", ""],
        &["select-pane", "-t", "a", "-T", "t"],
    ]
    .iter()
    .chain(cmds)
    {
        assert!(w.cli(cmd).status.success(), "{cmd:?}");
    }
    let a = w.attach(&["attach", "-t", "a"]);
    a.wait(|a| pane_text(a).contains("[a]"));
    a.wait(|a| pane_text(a).contains("gamma"));
    (w, a)
}

/// The top paste buffer, or "" with none.
fn top_buffer(w: &World) -> String {
    String::from_utf8_lossy(&w.cli(&["show-buffer"]).stdout).into_owned()
}

/// Wait (at most [`HANG`]) for a paste buffer; the top one.
fn buffer_settles(w: &World) -> String {
    let end = Instant::now() + HANG;
    while top_buffer(w).is_empty() && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
    top_buffer(w)
}

const TEXT: &str = "alpha beta-gamma delta\\r\\nsecond line here\\r\\ngamma\\r\\n";

/// The default `DoubleClick1Pane` and `TripleClick1Pane` from a shell:
/// `copy-mode -H; send -X select-word` (or `select-line`) at the pointer,
/// not at the cursor (`window_copy_move_mouse`, window-copy.c:3911), then
/// `copy-pipe-and-cancel` 0.3 s later.
#[test]
fn double_and_triple_click_copy_under_the_pointer() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut got = Vec::new();
        for clicks in [2, 3] {
            let (w, mut a) = text_world(bin.clone(), TEXT, &[]);
            // "beta" on the first row, column 8 (1-based 9).
            let mut c = Vec::new();
            for _ in 0..clicks {
                c.extend(click(9, 1));
            }
            a.keys(&c);
            got.push(buffer_settles(&w));
            got.push(settles(&w, "#{pane_in_mode}", "0"));
        }
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(seen[1], ["beta", "0", "alpha beta-gamma delta", "0"]);
}

/// `MouseDrag1Pane { ... copy-mode -M }` from a shell enters copy mode and
/// starts a selection at the press (`window_copy_start_drag`); the drag
/// extends it and `MouseDragEnd1Pane { send -X copy-pipe-and-cancel }`
/// copies it and leaves.
#[test]
fn drag_from_a_shell_selects_and_copies() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let mut got = Vec::new();
        for vi in ["emacs", "vi"] {
            let (w, mut a) = text_world(bin.clone(), TEXT, &[&["set", "-g", "mode-keys", vi]]);
            // From "beta" (column 6, row 0) to "line" (column 9, row 1).
            a.keys(b"\x1b[<0;7;1M\x1b[<32;8;1M\x1b[<32;4;2M\x1b[<32;10;2M\x1b[<0;10;2m");
            got.push(format!("{vi}: {:?}", buffer_settles(&w)));
            got.push(settles(&w, "#{pane_in_mode}", "0"));
        }
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(
        seen[1],
        [
            r#"emacs: "beta-gamma delta\nsecond li""#,
            "0",
            r#"vi: "beta-gamma delta\nsecond lin""#,
            "0"
        ]
    );
}

/// In copy mode, `MouseDrag1Pane { select-pane; send -X begin-selection }`
/// starts a drag at the press; double and triple click there select the
/// word and line under the pointer; the wheel scrolls five lines
/// (`send -N5 -X scroll-up`/`scroll-down`).
#[test]
fn copy_mode_mouse_bindings() {
    let mut lines = String::new();
    for i in 0..30 {
        let _ = write!(lines, "line {i:02}\\r\\n");
    }
    lines.push_str("gamma\\r\\n");
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let (w, mut a) = text_world(bin, &lines, &[]);
        let mut got = Vec::new();
        assert!(w.cli(&["copy-mode", "-t", "a"]).status.success());
        let pos = "#{scroll_position} #{copy_cursor_x},#{copy_cursor_y}";
        got.push(display(&w, pos));
        a.keys(b"\x1b[<64;5;4M");
        got.push(settles(&w, "#{scroll_position}", "5"));
        a.keys(b"\x1b[<64;5;4M\x1b[<65;5;4M\x1b[<64;5;4M");
        thread::sleep(Duration::from_millis(400));
        got.push(display(&w, pos));
        // A drag in copy mode: from row 1 column 2 to row 3 column 4.
        a.keys(b"\x1b[<0;3;2M\x1b[<32;3;3M\x1b[<32;5;4M\x1b[<0;5;4m");
        got.push(buffer_settles(&w));
        got.push(settles(&w, "#{pane_in_mode}", "0"));
        // Double click on a word in copy mode.
        assert!(w.cli(&["delete-buffer"]).status.success());
        assert!(w.cli(&["copy-mode", "-t", "a"]).status.success());
        a.keys(b"\x1b[<64;5;4M");
        thread::sleep(Duration::from_millis(400));
        let mut c = click(7, 3);
        c.extend(click(7, 3));
        a.keys(&c);
        got.push(buffer_settles(&w));
        // Triple click: the whole line.
        assert!(w.cli(&["delete-buffer"]).status.success());
        thread::sleep(Duration::from_millis(400));
        assert!(w.cli(&["copy-mode", "-t", "a"]).status.success());
        let mut c = click(2, 6);
        c.extend(click(2, 6));
        c.extend(click(2, 6));
        a.keys(&c);
        got.push(buffer_settles(&w));
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    assert_eq!(
        seen[1],
        [
            "0 0,8",
            "5",
            "10 7,8",
            "ne 14\nline 15\nline",
            "0",
            "20",
            "line 28"
        ]
    );
}

/// The default pane bindings with drag callbacks and forwarding together:
/// a pane with no mouse mode beside one with `?1000h`. `MouseDrag1Pane`
/// (`if -F '#{||:#{pane_in_mode},#{mouse_any_flag}}' { send -M }
/// { copy-mode -M }`) drag-selects in the first and is forwarded to the
/// second; `DoubleClick1Pane` copies the word in the first and is
/// forwarded to the second; `WheelUpPane` enters copy mode in the first
/// and is forwarded to the second; `MouseDrag1Border` still resizes.
#[test]
fn default_bindings_drag_or_forward() {
    let seen = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        let file = w.home.path().join("mouse");
        let text = format!("stty raw -echo; printf '{TEXT}'; exec cat");
        let recorder = mouse_recorder(&file, r"\033[?1000h");
        // The text pane is made at its final width: printed at 40 columns
        // and then split, its first line would wrap on the resize and (in
        // tmux, keeping the cursor row) go to history, or not, by timing.
        for cmd in [
            &[
                "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", &recorder,
            ][..],
            &["splitw", "-hb", "-t", "a", "sh", "-c", &text],
            &["set", "-g", "status-right", ""],
            &["select-pane", "-t", "a:0.0", "-T", "t"],
            &["select-pane", "-t", "a:0.1", "-T", "t"],
        ] {
            assert!(w.cli(cmd).status.success(), "{cmd:?}");
        }
        common::wait("mouse_any_flag", || {
            display_t(&w, "a:0.1", "#{mouse_any_flag}") == "1"
        });
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| pane_text(a).contains("[a]"));
        a.wait(|a| pane_text(a).contains("gamma"));
        let mut got = Vec::new();
        // Drag in the left pane: "beta" (column 6, row 0) to row 1.
        a.keys(b"\x1b[<0;7;1M\x1b[<32;8;1M\x1b[<32;4;2M\x1b[<0;4;2m");
        got.push(format!("drag {:?}", buffer_settles(&w)));
        got.push(settles(&w, "#{pane_in_mode}", "0"));
        thread::sleep(Duration::from_millis(400));
        // Double click on "beta" in the left pane.
        assert!(w.cli(&["delete-buffer"]).status.success());
        let mut c = click(9, 1);
        c.extend(click(9, 1));
        a.keys(&c);
        got.push(format!("double {:?}", buffer_settles(&w)));
        got.push(settles(&w, "#{pane_in_mode}", "0"));
        thread::sleep(Duration::from_millis(400));
        // The wheel over the left pane: copy mode.
        a.keys(b"\x1b[<64;5;3M");
        let end = Instant::now() + HANG;
        while display_t(&w, "a:0.0", "#{pane_in_mode}") != "1" && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        got.push(format!(
            "wheel left {}",
            display_t(&w, "a:0.0", "#{pane_in_mode}")
        ));
        assert!(
            w.cli(&["send", "-t", "a:0.0", "-X", "cancel"])
                .status
                .success()
        );
        thread::sleep(Duration::from_millis(400));
        // The right pane: a press (which selects it), a drag, a release,
        // the wheel both ways, a double click; all to the program.
        a.keys(b"\x1b[<0;25;3M\x1b[<32;26;4M\x1b[<32;27;4M\x1b[<0;27;4m");
        a.keys(b"\x1b[<64;25;3M\x1b[<65;25;3M");
        thread::sleep(Duration::from_millis(400));
        let mut c = click(30, 5);
        c.extend(click(30, 5));
        a.keys(&c);
        got.push(format!("right {}", recorded(&mut a, &file, "right pane")));
        got.push(format!(
            "right mode {}, buffer {:?}",
            display_t(&w, "a:0.1", "#{pane_in_mode}"),
            top_buffer(&w)
        ));
        // The border (column 20) dragged to column 14.
        let before = geometry(&w);
        a.keys(b"\x1b[<0;21;3M\x1b[<32;18;3M\x1b[<32;15;3M\x1b[<0;15;3m");
        got.push(changed(&before, || geometry(&w)));
        got
    });
    assert_eq!(seen[0], seen[1], "vtmux (left) vs tmux 3.8 (right)");
    // The left pane is 20 wide: row 1 is the wrapped "ta". ?1000h gets
    // the press and release but not the motion between.
    assert_eq!(
        seen[1],
        [
            r#"drag "beta-gamma delta""#,
            "0",
            r#"double "beta""#,
            "0",
            "wheel left 1",
            concat!(
                r"right \u{1b}[M $#\u{1b}[M#&$\u{1b}[M`$#\u{1b}[Ma$#",
                r"\u{1b}[M )%\u{1b}[M#)%\u{1b}[M )%\u{1b}[M#)%"
            ),
            r#"right mode 0, buffer "beta""#,
            "%1 0,0 14x9\n%0 15,0 25x9",
        ]
    );
}

/// Started with no `PATH` at all, a pane gets tmux's `_PATH_DEFPATH`
/// (spawn.c:423-424) after the shim, and a job, which tmux gives none, the
/// same (compat/DIVERGENCES.md D-022).
#[test]
fn a_child_without_path_gets_the_default_path_after_the_shim() {
    #[cfg(not(target_env = "musl"))]
    const DEFPATH: &str = "/usr/bin:/bin";
    #[cfg(target_env = "musl")]
    const DEFPATH: &str = "/usr/local/bin:/bin:/usr/bin";
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let no_path = |args: &[&str]| {
        let mut cmd = w.command(args);
        cmd.env_remove("PATH");
        cmd.output().unwrap()
    };
    let out = no_path(&[
        "new",
        "-d",
        "echo \"P=$PATH\" >\"$HOME/p.tmp\"; mv \"$HOME/p.tmp\" \"$HOME/p\"; exec sleep 100",
    ]);
    assert!(out.status.success(), "{out:?}");
    let socket = String::from_utf8(no_path(&["display", "-p", "#{socket_path}"]).stdout).unwrap();
    let (dir, name) = socket.trim_end().rsplit_once('/').unwrap();
    let want = format!("{dir}/.{name}.bin:{DEFPATH}");
    let file = w.home.path().join("p");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !file.exists() {
        assert!(std::time::Instant::now() < deadline, "the pane never wrote");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pane = std::fs::read_to_string(&file).unwrap();
    assert_eq!(pane.trim_end(), format!("P={want}"), "pane");
    let job = no_path(&["run-shell", "echo \"J=$PATH\""]);
    assert_eq!(
        String::from_utf8_lossy(&job.stdout).trim_end(),
        format!("J={want}"),
        "job"
    );
}

/// D5: every child's `PATH` starts with a private shim dir holding `tmux`
/// -> this server's executable, so scripts that call plain `tmux` reach
/// this server even when it was started as `vtmux` and the `PATH` it was
/// given has another `tmux` first (here one that prints FAKE and fails).
/// The shim, invoked as `tmux`, finds the server through `$TMUX`, for a
/// `-L` and a `-S` socket alike. vtmux only: tmux has no shim
/// (compat/DIVERGENCES.md D-022).
#[test]
fn tmux_shim_reaches_this_server_from_children() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vtmux"));
    let w = World::new(bin.clone());
    let fake = w.home.path().join("fake");
    std::fs::create_dir(&fake).unwrap();
    let fake_tmux = fake.join("tmux");
    std::fs::write(&fake_tmux, "#!/bin/sh\necho FAKE\nexit 1\n").unwrap();
    std::fs::set_permissions(
        &fake_tmux,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let path = format!("{}:/usr/bin:/bin", fake.display());
    let sock = w.home.path().join("s");
    let sock = sock.to_str().unwrap();
    for socket in [["-L", w.label.as_str()], ["-S", sock]] {
        let cli = |args: &[&str]| {
            let out = Command::new(&bin)
                .args(socket)
                .args(["-f", "/dev/null"])
                .args(args)
                .env_clear()
                .envs(w.env())
                .env("PATH", &path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
        };
        let mut cmd = CommandBuilder::new(&bin);
        cmd.args(socket);
        // `sh` as the command, not a login shell: macOS's /etc/profile
        // (path_helper) would reorder PATH and push the shim back.
        cmd.args(["-f", "/dev/null", "new", "-s", "a", "sh"]);
        let a = w.spawn_attached(cmd, 60, 10, &[("PATH", &path)]);
        a.wait(|a| pane_text(a).contains('$'));
        let shim_dir = cli(&["display", "-p", "#{socket_path}"]);
        let (dir, name) = shim_dir.rsplit_once('/').unwrap();
        let shim_dir = format!("{dir}/.{name}.bin");
        let ctx = format!("{socket:?}");

        // run-shell (a job).
        cli(&["run-shell", "tmux set -g @x 1"]);
        assert_eq!(cli(&["show", "-gv", "@x"]), "1", "{ctx}: run-shell");

        // A pane: the shim is first and says tmux 3.8.
        cli(&["send-keys", "-t", "a", "command -v tmux; tmux -V", "Enter"]);
        let want = format!("{shim_dir}/tmux");
        a.wait(|a| {
            let t = pane_text(a).replace('\n', "");
            t.contains(&want.replace('\n', "")) && t.contains("tmux 3.8")
        });
        assert!(!pane_text(&a).contains("FAKE"), "{ctx}: pane");

        // A respawned pane gets the shim once.
        cli(&["respawn-pane", "-k", "-t", "a"]);
        a.wait(|a| !pane_text(a).contains("tmux 3.8"));
        cli(&["run-shell", "-t", "a", "true"]);
        cli(&["send-keys", "-t", "a", "echo \"P=$PATH\"", "Enter"]);
        let once = format!("P={shim_dir}:{path}");
        a.wait(|a| pane_text(a).replace('\n', "").contains(&once));

        // A hook's run-shell, with a command substitution.
        cli(&[
            "set-hook",
            "-g",
            "after-new-window",
            "run-shell 'tmux set -g @hook \"$(tmux display -p ok)\"'",
        ]);
        cli(&["neww", "-d"]);
        common::wait(&format!("{ctx}: hook"), || {
            cli(&["show", "-gv", "@hook"]) == "ok"
        });

        // A #() job in the status line.
        cli(&["set", "-g", "status-interval", "1"]);
        cli(&["set", "-g", "status-right", "<#(tmux display -p fmtjob)>"]);
        a.wait(|a| status_row(a).contains("<fmtjob>"));

        cli(&["kill-server"]);
        common::wait(&format!("{ctx}: shim dir left behind"), || {
            !std::path::Path::new(&shim_dir).exists()
        });
    }
}

/// What the attached terminal received after byte `mark`.
fn since(a: &Attached, mark: usize) -> String {
    String::from_utf8_lossy(&a.bytes.lock().unwrap()[mark..]).into_owned()
}

/// Synchronized output (`?2026`) holds a pane's drawing (tmux's
/// `MODE_SYNC`, screen-write.c:211-240, 1017-1062): while it is on, no byte
/// of the pane's new content reaches the terminal, and the clients keep its
/// last rows; `?2026l` (input.c:1981) draws it whole. Another pane keeps
/// drawing meanwhile. A program that never ends it is drawn anyway one
/// second after its last `?2026h` (the sync timer). Dogfood bug 4: an
/// Ink TUI clears and redraws inside `?2026`, and flashed blank.
/// Modelled on the owner's synccheck.py.
///
/// The hold ends by other means than the program too: the timer is
/// wall-clock, so a starved host can outlast its second between two steps of
/// the test, and a full redraw of the client ends it (`screen_write_stop_sync`;
/// the reference redraws when its terminal queries go unanswered). A check
/// that something is *still* held and fails, with the timer possibly run out or
/// the pane no longer syncing, is inconclusive, not a failure (`SyncWindow`):
/// the phase starts over from a reset screen. A leak with the pane still
/// syncing inside the window fails at once, and so does a hold that ends early
/// on every one of `ATTEMPTS` attempts. Waits for output have no wall-clock
/// bound a loaded host could miss (`LOAD_LIMIT` only ends a hang).
#[test]
#[allow(clippy::too_many_lines)]
fn synchronized_output_holds_the_pane_until_it_ends() {
    /// The sync timer (input.c `INPUT_SYNC_TIMER`, one second after the last `?2026h`).
    const SYNC_TIMER: Duration = Duration::from_secs(1);
    const LOAD_LIMIT: Duration = Duration::from_secs(60);
    const ATTEMPTS: usize = 50;

    struct Retry;
    /// When the last `?2026h` was written: the timer cannot have run out
    /// before `SYNC_TIMER` has passed since.
    struct SyncWindow(Cell<Instant>);
    impl SyncWindow {
        /// Call before writing the `?2026h`.
        fn arm(&self) {
            self.0.set(Instant::now());
        }
        fn open(&self) -> bool {
            self.0.get().elapsed() < SYNC_TIMER
        }
        /// `Err(Retry)` when `ok` is false and the hold may have ended for a
        /// reason other than the program: the timer could have run out, or
        /// `still_syncing` says the pane is no longer in synchronized output
        /// (a full redraw of the client ends it too, `screen_write_stop_sync`
        /// from the redraw; the reference does one when its terminal queries
        /// go unanswered, some seconds after the attach, which a starved
        /// host reaches in the middle of the test). Panics when `ok` is
        /// false while the pane is held inside the window: a real leak.
        fn check(
            &self,
            ok: bool,
            still_syncing: impl FnOnce() -> bool,
            what: impl FnOnce() -> String,
        ) -> Result<(), Retry> {
            if ok {
                Ok(())
            } else if self.open() && still_syncing() {
                panic!("{}", what())
            } else {
                Err(Retry)
            }
        }
    }

    /// Nothing of the held drawing reached the client since `mark`: its text
    /// is not in the bytes and the left pane still shows `word0`..`word4`.
    /// Not "no bytes at all": a redraw of the borders from an earlier event
    /// can land late on a starved host (the reference does that), and is not
    /// the pane's content.
    fn held(a: &Attached, mark: usize, drawing: &str, word: &str) -> bool {
        !since(a, mark).contains(drawing)
            && (0..5).all(|y| {
                pane_text(a)
                    .lines()
                    .nth(y)
                    .is_some_and(|r| r.starts_with(&format!("{word}{y}")))
            })
    }

    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let name = bin.display().to_string();
        let w = World::new(bin);
        let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{name}: {args:?}");
        ok(&[
            "new", "-d", "-s", "a", "-x", "60", "-y", "10", "sleep", "1000",
        ]);
        ok(&["set", "-g", "status", "off"]);
        ok(&["splitw", "-h", "-d", "-t", "a:0.0", "sleep", "1000"]);
        ok(&["selectp", "-t", "a:0.0", "-T", "left"]);
        ok(&["selectp", "-t", "a:0.1", "-T", "right"]);
        let tty = |p: &str| {
            let path = display_t(&w, p, "#{pane_tty}");
            std::fs::OpenOptions::new().write(true).open(&path).unwrap()
        };
        let (mut left, mut right) = (tty("a:0.0"), tty("a:0.1"));
        let sync_flag = || display_t(&w, "a:0.0", "#{synchronized_output_flag}");
        let syncing = || sync_flag() == "1";
        let a = w.attach_sized(&["attach", "-t", "a"], 60, 10);
        let row = |a: &Attached, y: usize| pane_text(a).lines().nth(y).unwrap_or("").to_owned();
        let rows_start =
            |a: &Attached, word: &str| (0..5).all(|y| row(a, y).starts_with(&format!("{word}{y}")));
        let win = SyncWindow(Cell::new(Instant::now()));

        // Ends any sync and draws `word0`..`word4` in the left pane (and
        // clears the right one): the starting point of every attempt.
        let reset = |left: &mut std::fs::File, right: &mut std::fs::File, word: &str| {
            left.write_all(b"\x1b[?2026l\x1b[2J\x1b[H").unwrap();
            for y in 0..5 {
                write!(left, "{word}{y}\r\n").unwrap();
            }
            right.write_all(b"\x1b[2J\x1b[H").unwrap();
            a.wait_labelled(&name, LOAD_LIMIT, |a| {
                rows_start(a, word) && !row(a, 0).contains("OTHER")
            });
            // Output that trails the last row must not count as sent during the sync.
            thread::sleep(Duration::from_millis(200));
        };

        let hold = |left: &mut std::fs::File, right: &mut std::fs::File| {
            // Mid-redraw: the screen is cleared and half drawn.
            let mark = a.bytes.lock().unwrap().len();
            win.arm();
            left.write_all(b"\x1b[?2026h\x1b[2J\x1b[HMIDSYNC").unwrap();
            thread::sleep(Duration::from_millis(300));
            win.check(held(&a, mark, "MIDSYNC", "OLD"), syncing, || {
                format!(
                    "{name}: bytes sent while the pane syncs: {:?}",
                    since(&a, mark)
                )
            })?;
            win.check(syncing(), syncing, || format!("{name}: sync flag off"))?;

            // Another pane is not held back. `?2026h` again re-arms the timer.
            win.arm();
            left.write_all(b"\x1b[?2026h").unwrap();
            right.write_all(b"OTHER").unwrap();
            a.wait_labelled(&name, LOAD_LIMIT, |a| row(a, 0).contains("OTHER"));
            thread::sleep(Duration::from_millis(100));
            win.check(rows_start(&a, "OLD"), syncing, || {
                format!("{name}: the pane's last rows stay: {:?}", pane_text(&a))
            })?;
            win.check(syncing(), syncing, || format!("{name}: sync flag off"))
        };
        let mut attempts = 0;
        loop {
            reset(&mut left, &mut right, "OLD");
            if hold(&mut left, &mut right).is_ok() {
                break;
            }
            attempts += 1;
            assert!(
                attempts < ATTEMPTS,
                "{name}: the hold always ended before the checks ran"
            );
        }

        // ?2026l: the finished drawing, at once. No timer to race: ending
        // the sync after it ran out draws the same rows.
        left.write_all(b"\x1b[2J\x1b[H").unwrap();
        for y in 0..5 {
            write!(left, "NEW{y}\r\n").unwrap();
        }
        left.write_all(b"\x1b[?2026l").unwrap();
        a.wait_labelled(&name, LOAD_LIMIT, |a| rows_start(a, "NEW"));
        assert_eq!(sync_flag(), "0", "{name}");

        // A program that never ends it: drawn once the timer is up, one
        // second after its `?2026h`. The start is taken before the write, so
        // a drawing earlier than the timer shows up as too early whatever the
        // load; one later than three seconds only says the host was slow, and
        // another attempt follows.
        let mut attempts = 0;
        loop {
            thread::sleep(Duration::from_millis(200));
            let mark = a.bytes.lock().unwrap().len();
            let start = Instant::now();
            win.arm();
            left.write_all(b"\x1b[?2026h\x1b[2J\x1b[HSTUCK").unwrap();
            thread::sleep(Duration::from_millis(500));
            let quiet = win.check(held(&a, mark, "STUCK", "NEW"), syncing, || {
                format!(
                    "{name}: bytes sent while the pane syncs: {:?}",
                    since(&a, mark)
                )
            });
            a.wait_labelled(&name, LOAD_LIMIT, |a| row(a, 0).starts_with("STUCK"));
            let took = start.elapsed();
            // Early is a redraw of the whole client (it ends the hold) or a
            // timer that is too short: only an early drawing on every
            // attempt fails.
            if quiet.is_ok() && took >= Duration::from_millis(800) && took < Duration::from_secs(3)
            {
                break;
            }
            attempts += 1;
            assert!(
                attempts < ATTEMPTS,
                "{name}: drawn after {took:?}, in {attempts} attempts"
            );
            reset(&mut left, &mut right, "NEW");
        }
        assert_eq!(sync_flag(), "0", "{name}: the timer ends the mode");
    });
}

/// A process's run state: `T` when stopped (`/proc/PID/stat` on Linux,
/// `ps` elsewhere).
fn proc_state(pid: u32) -> char {
    let state = if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // pid (comm) S ...: comm may hold spaces, the state follows its ')'.
        stat.rsplit_once(") ")
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default()
    } else {
        let out = Command::new(common::program("ps"))
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    state.chars().next().unwrap_or('?')
}

/// `suspend-client` (prefix C-z): the terminal is restored and the client
/// stops itself with SIGTSTP; the server carries on without it (pane
/// output, no listed client); SIGCONT (the shell's `fg`) has it take the
/// terminal back, and the server redraws it in full. The client runs
/// under a job-control shell: in the orphaned process group of a session
/// leader the kernel discards SIGTSTP.
///
/// The shell is dash where installed (macOS ships `/bin/dash`): macOS's
/// `/bin/sh` is bash 3.2, which ignores `-m` with `-c` ("fg: no job
/// control"), so the client stays in the orphaned group and its SIGTSTP
/// is discarded, for tmux as for vtmux.
#[test]
fn suspend_client_stops_and_sigcont_redraws() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let cli = |args: &[&str]| String::from_utf8_lossy(&w.cli(args).stdout).into_owned();
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["select-pane", "-t", "a", "-T", "p"]);
        let go = w.home.path().join("go");
        let script = format!(
            "'{}' -L {} -f /dev/null attach -t a; echo STOPPED; \
             while [ ! -e '{}' ]; do sleep 0.05; done; fg; echo DONE",
            bin.display(),
            w.label,
            go.display()
        );
        let shell = ["/bin/dash", "/bin/sh"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .unwrap();
        let mut cmd = CommandBuilder::new(shell);
        cmd.args(["-m", "-c", &script]);
        let mut a = w.spawn_attached(cmd, 40, 10, &[]);
        let ctx = bin.display().to_string();
        let limit = HANG;
        a.wait_labelled(&ctx, limit, |a| status_row(a).starts_with("[a] 0:w*"));
        let pid: u32 = cli(&["lsc", "-F", "#{client_pid}"]).trim().parse().unwrap();

        a.keys(b"\x02\x1a");
        a.wait_labelled(&ctx, limit, |a| a.text().contains("STOPPED"));
        common::wait(&format!("{ctx}: client {pid} to stop"), || {
            proc_state(pid) == 'T'
        });
        // The terminal was handed back before the stop.
        let text = a.text();
        let stopped = text.rfind("STOPPED").unwrap();
        assert!(
            text[..stopped].contains("\x1b[?1049l"),
            "{ctx}: no teardown"
        );
        // The server keeps going: commands run and the pane takes output.
        // A suspended client is not listed.
        assert_eq!(cli(&["lsc"]), "", "{ctx}");
        w.cli(&["send-keys", "-t", "a", "zebra", "Enter"]);
        common::wait(&format!("{ctx}: pane output"), || {
            cli(&["capture-pane", "-p", "-t", "a"]).contains("zebra")
        });
        let before = a.text().len();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(proc_state(pid), 'T', "{ctx}");
        assert!(
            !a.text()[before..].contains("zebra"),
            "{ctx}: drawn while suspended"
        );

        std::fs::write(&go, "").unwrap();
        a.wait_labelled(&ctx, limit, |a| {
            pane_text(a).contains("zebra") && status_row(a).starts_with("[a] 0:w*")
        });
        assert_ne!(proc_state(pid), 'T', "{ctx}");
        assert_eq!(cli(&["lsc", "-F", "#{client_pid}"]).trim(), pid.to_string());
        // Attached as before: keys reach the pane, prefix d detaches.
        a.keys(b"yak\r");
        a.wait_labelled(&ctx, limit, |a| pane_text(a).contains("yak\nyak"));
        a.keys(b"\x02d");
        a.wait_labelled(&ctx, limit, |a| a.text().contains("DONE"));
        a.exited(0);
    });
}

/// A suspended client detached (`detach-client -s`) leaves on SIGCONT
/// with nothing more written: its terminal was handed back before the
/// stop, and tmux, reading the detach before its `MSG_WAKEUP`, never starts
/// it again (server-client.c:2741-2763: the client has no session by
/// then), so there is no second teardown to clear the shell's screen.
#[test]
fn a_suspended_client_detached_writes_no_second_teardown() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["select-pane", "-t", "a", "-T", "p"]);
        let go = w.home.path().join("go");
        let script = format!(
            "'{}' -L {} -f /dev/null attach -t a; echo STOPPED; \
             while [ ! -e '{}' ]; do sleep 0.05; done; fg; echo DONE",
            bin.display(),
            w.label,
            go.display()
        );
        let shell = ["/bin/dash", "/bin/sh"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .unwrap();
        let mut cmd = CommandBuilder::new(shell);
        cmd.args(["-m", "-c", &script]);
        let mut a = w.spawn_attached(cmd, 40, 10, &[]);
        let ctx = bin.display().to_string();
        let limit = HANG;
        a.wait_labelled(&ctx, limit, |a| status_row(a).starts_with("[a] 0:w*"));
        let out = w.cli(&["lsc", "-F", "#{client_pid}"]).stdout;
        let pid: u32 = String::from_utf8_lossy(&out).trim().parse().unwrap();
        a.keys(b"\x02\x1a");
        a.wait_labelled(&ctx, limit, |a| a.text().contains("STOPPED"));
        common::wait(&format!("{ctx}: client {pid} to stop"), || {
            proc_state(pid) == 'T'
        });
        assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
        std::fs::write(&go, "").unwrap();
        a.wait_labelled(&ctx, limit, |a| a.text().contains("DONE"));
        a.exited(0);
        let text = a.text();
        let stopped = text.rfind("STOPPED").unwrap();
        assert_eq!(
            (
                text.matches("\x1b[?1049h").count(),
                text.matches("\x1b[?1049l").count()
            ),
            (1, 1),
            "{ctx}"
        );
        assert!(
            !text[stopped..].contains("\x1b[2J"),
            "{ctx}: cleared after the stop"
        );
    });
}

/// Lines in `path`, 0 while it does not exist.
fn line_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// Wait until `path` has `n` lines.
fn wait_lines(ctx: &str, path: &std::path::Path, n: usize) {
    let what = format!("{ctx}: {} lines in {}", n, path.display());
    common::wait_for(&what, || line_count(path), |&got| got >= n);
}

/// `server_lock_client` (server-fn.c:197-218) and client.c `MSG_LOCK`: the
/// terminal is handed back in its own modes, `lock-command` runs in the
/// foreground on it, and when it exits the client is raw again and
/// redrawn in full; nothing is drawn meanwhile and the locked client is
/// not listed.
#[test]
fn lock_client_runs_the_lock_command_and_redraws() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let cli = |args: &[&str]| String::from_utf8_lossy(&w.cli(args).stdout).into_owned();
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["select-pane", "-t", "a", "-T", "p"]);
        let home = w.home.path();
        let (modes, go) = (home.join("modes"), home.join("go"));
        let script = home.join("lock.sh");
        std::fs::write(
            &script,
            format!(
                "stty -a >'{}'\necho LOCKED\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                modes.display(),
                go.display()
            ),
        )
        .unwrap();
        w.cli(&[
            "set",
            "-g",
            "lock-command",
            &format!("/bin/sh '{}'", script.display()),
        ]);
        let mut a = w.attach(&["attach", "-t", "a"]);
        let ctx = bin.display().to_string();
        let limit = HANG;
        a.wait_labelled(&ctx, limit, |a| status_row(a).starts_with("[a] 0:w*"));
        a.keys(b"zebra\r");
        a.wait_labelled(&ctx, limit, |a| pane_text(a).contains("zebra\nzebra"));
        let name = cli(&["lsc", "-F", "#{client_name}"]).trim().to_owned();

        let out = w.cli(&["lock-client", "-t", &name]);
        assert!(out.status.success(), "{ctx}: {out:?}");
        a.wait_labelled(&ctx, limit, |a| a.text().contains("LOCKED"));
        wait_lines(&ctx, &modes, 1);
        // The command had the terminal in its own (cooked) modes.
        let stty = std::fs::read_to_string(&modes).unwrap();
        assert!(
            stty.split_whitespace().any(|f| f == "icanon"),
            "{ctx}: not cooked: {stty}"
        );
        // Teardown, then the alternate screen cleared for the command.
        let text = a.text();
        let locked = text.rfind("LOCKED").unwrap();
        let leave = text[..locked].rfind("\x1b[?1049l").expect("teardown");
        assert!(
            text[leave..locked].contains("\x1b[?1049h"),
            "{ctx}: no lock screen"
        );
        // Not listed, and nothing drawn while locked.
        assert_eq!(cli(&["lsc"]), "", "{ctx}");
        w.cli(&["send-keys", "-t", "a", "yak", "Enter"]);
        common::wait(&format!("{ctx}: pane output"), || {
            cli(&["capture-pane", "-p", "-t", "a"]).contains("yak\nyak")
        });
        let before = a.text().len();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(a.text().len(), before, "{ctx}: drawn while locked");

        // The command exits: the client is back, the terminal started
        // again (tty_start_tty), redrawn in full and raw.
        std::fs::write(&go, "").unwrap();
        a.wait_labelled(&ctx, limit, |a| {
            a.text()[before..].contains("\x1b[?1049h")
                && pane_text(a).contains("yak\nyak")
                && status_row(a).starts_with("[a] 0:w*")
        });
        assert_eq!(cli(&["lsc", "-F", "#{client_name}"]).trim(), name, "{ctx}");
        a.keys(b"gnu\r");
        a.wait_labelled(&ctx, limit, |a| pane_text(a).contains("gnu\ngnu"));
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// `server_lock_session` and `server_lock` (server-fn.c:174-194): every
/// client on the session, or every client with a session, runs its
/// session's `lock-command`; each comes back redrawn.
#[test]
fn lock_session_and_lock_server_lock_every_matching_client() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        for s in ["a", "b"] {
            w.cli(&[
                "new", "-d", "-s", s, "-n", "w", "-x", "40", "-y", "9", "cat",
            ]);
            w.cli(&["select-pane", "-t", s, "-T", "p"]);
        }
        w.cli(&["set", "-g", "status-right", "R"]);
        let home = w.home.path();
        let (la, lb) = (home.join("a"), home.join("b"));
        w.cli(&[
            "set",
            "-t",
            "a",
            "lock-command",
            &format!("echo x >>'{}'", la.display()),
        ]);
        w.cli(&[
            "set",
            "-t",
            "b",
            "lock-command",
            &format!("echo x >>'{}'", lb.display()),
        ]);
        let ctx = bin.display().to_string();
        let limit = HANG;
        let clients = [
            w.attach(&["attach", "-t", "a"]),
            w.attach(&["attach", "-t", "a"]),
            w.attach(&["attach", "-t", "b"]),
        ];
        for (c, s) in clients.iter().zip(["[a]", "[a]", "[b]"]) {
            c.wait_labelled(&ctx, limit, |c| status_row(c).starts_with(s));
        }
        // Locked and back: the lock screen and tty_start_tty each enter
        // the alternate screen, then the full redraw shows the status.
        let quiet = |c: &Attached| {
            let n = c.text().len();
            move |c: &Attached| {
                c.text()[n..].matches("\x1b[?1049h").count() >= 2 && status_row(c).starts_with('[')
            }
        };

        let marks: Vec<_> = clients.iter().map(quiet).collect();
        assert!(w.cli(&["lock-session", "-t", "a"]).status.success());
        wait_lines(&ctx, &la, 2);
        // Both of a's clients come back redrawn.
        for (c, m) in clients[..2].iter().zip(&marks) {
            c.wait_labelled(&ctx, limit, m);
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(line_count(&la), 2, "{ctx}");
        assert_eq!(line_count(&lb), 0, "{ctx}");

        let marks: Vec<_> = clients.iter().map(quiet).collect();
        assert!(w.cli(&["lock-server"]).status.success());
        wait_lines(&ctx, &la, 4);
        wait_lines(&ctx, &lb, 1);
        for (c, m) in clients.iter().zip(&marks) {
            c.wait_labelled(&ctx, limit, m);
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(line_count(&la), 4, "{ctx}");
        assert_eq!(line_count(&lb), 1, "{ctx}");
        let listed = String::from_utf8_lossy(&w.cli(&["lsc"]).stdout)
            .lines()
            .count();
        assert_eq!(listed, 3, "{ctx}");
    });
}

/// session.c `session_update_activity` / `session_lock_timer`: an
/// attached session with `lock-after-time` set locks its clients that
/// many seconds after its last activity (attach, a key, an unlock), and
/// the timer goes again after the unlock.
#[test]
fn lock_after_time_locks_an_idle_session() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "cat",
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        w.cli(&["select-pane", "-t", "a", "-T", "p"]);
        let locked = w.home.path().join("locked");
        w.cli(&[
            "set",
            "-g",
            "lock-command",
            &format!("echo x >>'{}'", locked.display()),
        ]);
        w.cli(&["set", "-g", "lock-after-time", "2"]);
        let ctx = bin.display().to_string();
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait_labelled(&ctx, HANG, |a| status_row(a).starts_with("[a] 0:w*"));
        // Keys keep it awake.
        for _ in 0..6 {
            a.keys(b"k");
            thread::sleep(Duration::from_millis(250));
        }
        assert_eq!(line_count(&locked), 0, "{ctx}: locked while active");
        let idle = Instant::now();
        wait_lines(&ctx, &locked, 1);
        assert!(
            idle.elapsed() >= Duration::from_millis(1000),
            "{ctx}: too soon"
        );
        // Unlocking is activity: it locks again two seconds later.
        wait_lines(&ctx, &locked, 2);
        w.cli(&["set", "-g", "lock-after-time", "0"]);
        a.keys(b"\r");
        thread::sleep(Duration::from_millis(2500));
        let n = line_count(&locked);
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(
            line_count(&locked),
            n,
            "{ctx}: locked with lock-after-time 0"
        );
        a.wait_labelled(&ctx, HANG, |a| {
            pane_text(a).contains("kkkkkk") && status_row(a).starts_with("[a] 0:w*")
        });
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// A client that leaves while its lock command runs (detach-client,
/// its session killed) goes as tmux's does once the command exits, with
/// the reason and status of its exit, not as if the server had gone.
/// tmux keeps the connection until the client answers (`MSG_EXITING`
/// after `MSG_UNLOCK`). Detached, the unlock starts the terminal again
/// and the exit tears it down, off the lock screen's alternate screen;
/// with the session gone (`c->session` NULL) neither happens, and tmux
/// leaves the terminal on it.
#[test]
fn a_client_leaving_while_locked_exits_with_its_reason() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (leave, reason, teardown) in [
            (&["detach-client"][..], "[detached (from session a)]", true),
            (&["kill-session", "-t", "a"][..], "[exited]", false),
        ] {
            let w = World::new(bin.clone());
            for s in ["a", "b"] {
                w.cli(&[
                    "new", "-d", "-s", s, "-n", "w", "-x", "40", "-y", "9", "cat",
                ]);
                w.cli(&["select-pane", "-t", s, "-T", "p"]);
            }
            w.cli(&["set", "-g", "status-right", "R"]);
            let go = w.home.path().join("go");
            w.cli(&[
                "set",
                "-g",
                "lock-command",
                &format!(
                    "echo LOCKED; while [ ! -e '{}' ]; do sleep 0.05; done",
                    go.display()
                ),
            ]);
            let mut a = w.attach(&["attach", "-t", "a"]);
            let ctx = format!("{} {leave:?}", bin.display());
            let limit = HANG;
            a.wait_labelled(&ctx, limit, |a| status_row(a).starts_with("[a] 0:w*"));
            assert!(w.cli(&["lock-client"]).status.success(), "{ctx}");
            a.wait_labelled(&ctx, limit, |a| a.text().contains("LOCKED"));
            assert!(w.cli(leave).status.success(), "{ctx}");
            thread::sleep(Duration::from_millis(200));
            std::fs::write(&go, "").unwrap();
            a.wait_labelled(&ctx, limit, |a| a.text().contains(reason));
            a.exited(0);
            let text = a.text();
            let after = &text[text.rfind("LOCKED").unwrap()..];
            match after.rfind("\x1b[?1049l") {
                Some(left) => assert!(
                    teardown && !after[left..].contains("\x1b[?1049h"),
                    "{ctx}: {after:?}"
                ),
                None => assert!(!teardown, "{ctx}: no teardown after the lock: {after:?}"),
            }
            assert!(!text.contains("server exited unexpectedly"), "{ctx}");
        }
    });
}

/// choose-client's info view (`i`, window-client.c
/// `window_client_draw_info`): each line is the client's own expansion, so
/// the feature list and the mouse, clipboard, focus-events and
/// extended-keys lines are what `#{I/f:...}` and `#{I/c:...}` say about its
/// terminal (format.c:6304-6327). The lines above Features hold the pid,
/// times and byte counts, which vary per run; from Features down the view
/// is compared, styles included, for terminals with different features.
#[test]
fn choose_client_info_view_shows_the_terminal() {
    par::each(&["xterm-256color", "screen", "tmux-256color"], |&term| {
        let views = par::map(&bins(), 2, |bin| {
            let mut w = World::new(bin.clone());
            w.term = term;
            assert!(
                w.cli(&[
                    "new", "-d", "-s", "a", "-n", "w", "-x", "100", "-y", "59", "cat"
                ])
                .status
                .success()
            );
            w.cli(&["select-pane", "-t", "%0", "-T", "t0"]);
            w.cli(&["set", "-g", "status-right", "R"]);
            w.cli(&["set", "-g", "extended-keys", "on"]);
            w.cli(&["set", "-g", "mouse", "on"]);
            w.cli(&["set", "-g", "focus-events", "on"]);
            let mut a = w.attach_sized(&["attach", "-t", "a"], 100, 60);
            a.wait(|_| !w.cli(&["lsc", "-F", "x"]).stdout.is_empty());
            // The terminal answers none of the startup queries: wait them out.
            thread::sleep(Duration::from_millis(1500));
            assert!(
                w.cli(&["choose-client", "-t", "a:0.0", "-F", "x"])
                    .status
                    .success()
            );
            a.wait(|a| pane_text(a).contains("(sort: name)"));
            a.keys(b"i");
            a.wait(|a| pane_text(a).contains("escape-time"));
            thread::sleep(Duration::from_millis(200));
            let rows = String::from_utf8(capture(
                &a.screen(),
                CaptureOpts {
                    escapes: true,
                    ..CaptureOpts::default()
                },
            ))
            .unwrap();
            let from = rows.find("Features").expect("a Features line");
            let to = rows.find("escape-time").expect("an escape-time line");
            rows[from..to].to_owned()
        });
        assert_eq!(
            views[0], views[1],
            "{term}: vtmux (left) vs tmux 3.8 (right)"
        );
    });
}

/// `-T utf8` marks a client UTF-8 when its locale does not (`LC_ALL=C`):
/// `tty_apply_features` sets `CLIENT_UTF8` for the utf8 feature
/// (tty-features.c:562-563), so `#{client_utf8}` is 1; without it the
/// client is not UTF-8.
#[test]
fn utf8_terminal_feature_sets_client_utf8() {
    let outputs = par::map(&bins(), 2, |bin| {
        let bin = bin.clone();
        let w = World::new(bin);
        w.cli(&["new", "-d", "-s", "s", "-n", "w", "cat"]);
        w.cli(&["set", "-g", "status", "off"]);
        let mut seen = Vec::new();
        for features in [&["-T", "utf8"][..], &[][..]] {
            let mut args = features.to_vec();
            args.extend(["attach", "-t", "s"]);
            let mut a = w.attach_env(&args, 40, 10, &[("LC_ALL", "C")]);
            a.wait(|a| a.text().contains("\x1b[?1049h"));
            let out = w.cli(&["lsc", "-F", "u8=#{client_utf8} f=#{I/f:utf8}"]);
            seen.push(String::from_utf8_lossy(&out.stdout).into_owned());
            w.cli(&["detach-client", "-s", "s"]);
            a.exited(0);
        }
        w.cli(&["kill-server"]);
        seen
    });
    assert_eq!(outputs[0], ["u8=1 f=1\n", "u8=0 f=0\n"]);
    assert_eq!(outputs[0], outputs[1], "left vtmux, right tmux 3.8");
}

/// `clear-on-attach` (tty.c `tty_start_tty`, `tty_stop_tty`): on, the
/// client's terminal goes to the alternate screen and is cleared, and back
/// at the end; off, its contents are scrolled into its history (`csr`,
/// `cup`, `indn` of the height plus one) and the alternate screen is never
/// used, the screen cleared on the way out instead (clear-on-attach.sh).
#[test]
fn clear_on_attach_off_scrolls_instead_of_the_alternate_screen() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for (setting, start, end) in [
            (
                "on",
                "\x1b[?1049h\x1b[22;0;0t\x1b[H\x1b[2J",
                "\x1b[?1049l\x1b[23;0;0t\x1b[?2031l",
            ),
            (
                "off",
                "\x1b[1;10r\x1b[1;10H\x1b[11S",
                "\x1b[?1004l\x1b[H\x1b[2J\x1b[?2031l",
            ),
        ] {
            let w = World::new(bin.clone());
            let mut v = vec!["new", "-d", "-s", "a"];
            v.extend(CAT);
            assert!(w.cli(&v).status.success());
            w.cli(&["set", "-g", "clear-on-attach", setting]);
            let mut a = w.attach(&["attach", "-t", "a"]);
            a.wait(|a| a.text().contains("\x1b[?2026$p"));
            let what = format!("{} {setting}", bin.display());
            assert!(a.text().starts_with(start), "{what}: {:?}", a.text());
            assert!(w.cli(&["detach-client", "-s", "a"]).status.success());
            a.exited(0);
            let text = a.text();
            assert!(
                text.contains(&format!("{end}[detached")),
                "{what}: {text:?}"
            );
            assert_eq!(
                text.contains("\x1b[?1049"),
                setting == "on",
                "{what}: alternate screen"
            );
        }
    });
}

/// The inactive blend the D26 tests set: text half way to the terminal's
/// background, backgrounds half way to white.
const BLEND: &str = "fg=bg/50,bg=#ffffff/50";
/// [`BLEND`]'s background over a black terminal.
const GREY: vtmux_vt::Color = vtmux_vt::Color::Rgb(128, 128, 128);

/// What a terminal answers to OSC 10 and 11: white text on black.
const COLOUR_REPLY: &[u8] = b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x1b\\";

/// D26: a 40x6 client (status off) on two side-by-side `cat` panes, each
/// showing `RED` in `38;2;200;0;0`, the right one active; `cmds` run before
/// it attaches, `env` is extra client environment. Waits for both panes.
fn blend_world(cmds: &[&[&str]], env: &[(&str, &str)]) -> (World, Attached) {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let pane = r"printf '\033[38;2;200;0;0mRED\033[0m'; exec cat";
    let ok = |args: &[&str]| assert!(w.cli(args).status.success(), "{args:?}");
    ok(&[
        "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "6", "sh", "-c", pane,
    ]);
    ok(&["set", "-g", "status", "off"]);
    ok(&["splitw", "-h", "-t", "a", "sh", "-c", pane]);
    for cmd in cmds {
        ok(cmd);
    }
    // Both panes have drawn before the client attaches, so its frames do
    // not depend on when their output arrived.
    for t in ["a:0.0", "a:0.1"] {
        common::wait(&format!("pane {t}"), || {
            String::from_utf8_lossy(&w.cli(&["capture-pane", "-p", "-t", t]).stdout)
                .starts_with("RED")
        });
    }
    let a = w.attach_env(&["attach", "-t", "a"], 40, 6, env);
    a.wait(|a| blend_cell(a, 0).text == "R" && blend_cell(a, RIGHT).text == "R");
    (w, a)
}

/// The right pane's first column (the left pane is 20 wide, then the border).
const RIGHT: u16 = 21;

fn blend_cell(a: &Attached, x: u16) -> vtmux_vt::Cell {
    vtmux_vt::snapshot(&a.screen())
        .cell(x, 0)
        .cloned()
        .unwrap_or_default()
}

/// The foreground of `R` in the left and the right pane.
fn blend_fgs(a: &Attached) -> (vtmux_vt::Color, vtmux_vt::Color) {
    (blend_cell(a, 0).style.fg, blend_cell(a, RIGHT).style.fg)
}

fn settle_on<T: PartialEq + std::fmt::Debug>(a: &Attached, want: &T, got: impl Fn(&Attached) -> T) {
    let end = Instant::now() + HANG;
    while got(a) != *want && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(got(a), *want);
}

/// D26 on a truecolour client that told us its colours (white on black):
/// the inactive pane's explicitly coloured text is blended toward black
/// and its default background toward white, the active pane's are not; `select-pane` swaps
/// them, the first frame after it showing the whole swap (no stale rows).
#[test]
fn pane_blend_dims_the_inactive_pane() {
    use vtmux_vt::Color;
    let (w, mut a) = blend_world(
        &[&["set", "-g", "vtmux-pane-inactive-blend", BLEND]],
        &[("COLORTERM", "truecolor")],
    );
    // No reply yet: no blend.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        blend_fgs(&a),
        (Color::Rgb(200, 0, 0), Color::Rgb(200, 0, 0))
    );
    a.keys(COLOUR_REPLY);
    settle_on(
        &a,
        &(Color::Rgb(100, 0, 0), Color::Rgb(200, 0, 0)),
        blend_fgs,
    );
    // Every row of the inactive pane, blank ones included, is grey;
    // the active pane and the border keep the terminal's default.
    let screen = vtmux_vt::snapshot(&a.screen());
    for y in 0..6 {
        assert_eq!(screen.cell(5, y).unwrap().style.bg, GREY, "row {y}");
        assert_eq!(
            screen.cell(RIGHT + 5, y).unwrap().style.bg,
            Color::Default,
            "row {y}"
        );
        assert_eq!(
            screen.cell(20, y).unwrap().style.bg,
            Color::Default,
            "border row {y}"
        );
    }
    let before = a.bytes.lock().unwrap().len();
    assert!(w.cli(&["select-pane", "-t", "a:0.0"]).status.success());
    settle_on(
        &a,
        &(Color::Rgb(200, 0, 0), Color::Rgb(100, 0, 0)),
        blend_fgs,
    );
    // The first frame after select-pane: up to the next frame's start.
    let bytes = a.bytes.lock().unwrap().clone();
    let start = before + find(&bytes[before..], b"\x1b[?25l").expect("a frame");
    let end = find(&bytes[start + 1..], b"\x1b[?25l").map_or(bytes.len(), |n| start + 1 + n);
    let mut t = PaneTerm::new(40, 6, 0);
    t.feed(&bytes[..end]);
    let first = vtmux_vt::snapshot(&t);
    for y in 0..6 {
        assert_eq!(
            first.cell(5, y).unwrap().style.bg,
            Color::Default,
            "row {y}"
        );
        assert_eq!(first.cell(RIGHT + 5, y).unwrap().style.bg, GREY, "row {y}");
    }
    assert_eq!(
        first.cell(RIGHT, 0).unwrap().style.fg,
        Color::Rgb(100, 0, 0)
    );
    // Zoomed, the one pane shown is the active one: not blended.
    assert!(
        w.cli(&["resize-pane", "-Z", "-t", "a:0.1"])
            .status
            .success()
    );
    settle_on(&a, &Color::Rgb(200, 0, 0), |a| blend_cell(a, 0).style.fg);
    // An active-pane blend reaches the active pane.
    assert!(
        w.cli(&["resize-pane", "-Z", "-t", "a:0.1"])
            .status
            .success()
    );
    assert!(
        w.cli(&["set", "-g", "vtmux-pane-active-blend", "fg=#000000/100"])
            .status
            .success()
    );
    settle_on(&a, &(Color::Rgb(100, 0, 0), Color::Rgb(0, 0, 0)), blend_fgs);
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// D26 off state and no reply: with the options unset, or set on a client
/// whose terminal never answered OSC 10/11, the client gets byte for byte
/// what it gets with neither (the startup queries included); a reply alone
/// changes nothing either.
#[test]
fn pane_blend_off_and_without_a_reply_is_byte_identical() {
    let set: &[&str] = &["set", "-g", "vtmux-pane-inactive-blend", BLEND];
    let mut outputs = Vec::new();
    for (cmds, reply) in [(&[][..], false), (&[set][..], false), (&[][..], true)] {
        let (_w, mut a) = blend_world(cmds, &[("COLORTERM", "truecolor")]);
        if reply {
            a.keys(COLOUR_REPLY);
        }
        thread::sleep(Duration::from_millis(500));
        a.keys(b"\x02d");
        a.exited(0);
        outputs.push(a.text());
    }
    assert!(outputs[0].contains("\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;0;?\x1b\\"));
    assert_eq!(outputs[1], outputs[0], "set, no reply");
    assert_eq!(outputs[2], outputs[0], "a reply, unset");
}

/// D26 colour depth: a 256-colour client gets the blended colour's nearest
/// palette entry ((200,0,0) is 160, (100,0,0) is 52, grey 128 is 244);
/// a 16-colour or smaller one gets SGR 2 on the inactive pane and no colour change.
#[test]
fn pane_blend_256_and_16_colour_fallbacks() {
    use vtmux_vt::Color;
    let set: &[&str] = &["set", "-g", "vtmux-pane-inactive-blend", BLEND];
    let (_w, mut a) = blend_world(&[set], &[]);
    a.keys(COLOUR_REPLY);
    settle_on(&a, &(Color::Palette(52), Color::Palette(160)), blend_fgs);
    assert_eq!(blend_cell(&a, 5).style.bg, Color::Palette(244), "grey");
    for term in ["xterm", "xterm-16color"] {
        let (_w, mut a) = blend_world(&[set], &[("TERM", term)]);
        let faint = |a: &Attached| {
            (
                blend_cell(a, 0).style.faint,
                blend_cell(a, RIGHT).style.faint,
            )
        };
        assert_eq!(faint(&a), (false, false));
        a.keys(COLOUR_REPLY);
        settle_on(&a, &(true, false), faint);
        assert_eq!(
            blend_cell(&a, 0).style.fg,
            blend_cell(&a, RIGHT).style.fg,
            "{term}"
        );
        assert_eq!(blend_cell(&a, 5).style.bg, Color::Default, "{term}");
    }
}

/// `tty_repeat_requests(force)` after a theme report (`CSI ? 997 ; 1 n`):
/// the colours are asked for again, so the blend follows a theme change.
#[test]
fn pane_blend_follows_a_theme_change() {
    use vtmux_vt::Color;
    let set: &[&str] = &["set", "-g", "vtmux-pane-inactive-blend", "fg=bg/100"];
    let (_w, mut a) = blend_world(&[set], &[("COLORTERM", "truecolor")]);
    a.keys(COLOUR_REPLY);
    settle_on(&a, &Color::Rgb(0, 0, 0), |a| blend_cell(a, 0).style.fg);
    let before = a.bytes.lock().unwrap().len();
    a.keys(b"\x1b[?997;2n");
    a.wait(|a| find(&a.bytes.lock().unwrap()[before..], b"\x1b]11;?\x1b\\").is_some());
    a.keys(b"\x1b]10;#000000\x1b\\\x1b]11;#ffffff\x1b\\");
    settle_on(&a, &Color::Rgb(255, 255, 255), |a| {
        blend_cell(a, 0).style.fg
    });
}

/// `server_client_update_theme_colours` (server-client.c:1274): under
/// `theme detect` the `theme*` colours come from the client's theme, its
/// last `CSI ? 997 ; 1|2 n` report (`server_client_report_theme`, 3305,
/// which redraws), else its OSC 11 background's brightness
/// (`colour_totheme(c->tty.bg)`, tty-keys.c:834; no redraw of its own, so
/// `refresh-client -S` shows it). Dark while neither is known.
#[test]
fn client_theme_reaches_the_theme_colours() {
    use vtmux_vt::Color;
    let status = |a: &Attached| {
        vtmux_vt::snapshot(&a.screen())
            .cell(0, 9)
            .cloned()
            .unwrap_or_default()
            .style
            .bg
    };
    let (dark, light) = (Color::Palette(100), Color::Palette(200));
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        for report in [true, false] {
            let w = World::new(bin.clone());
            let mut v = vec!["new", "-d", "-s", "a", "-n", "w"];
            v.extend(CAT);
            assert!(w.cli(&v).status.success());
            for set in [
                ["set", "-g", "status-right", ""],
                ["set", "-g", "status-style", "bg=themegreen"],
                ["set", "-g", "dark-theme-green", "colour100"],
                ["set", "-g", "light-theme-green", "colour200"],
            ] {
                assert!(w.cli(&set).status.success());
            }
            let mut a = w.attach(&["attach", "-t", "a"]);
            settle_on(&a, &dark, status);
            if report {
                a.keys(b"\x1b[?997;2n");
                settle_on(&a, &light, status);
                a.keys(b"\x1b[?997;1n");
                settle_on(&a, &dark, status);
            } else {
                a.keys(b"\x1b]10;#000000\x1b\\\x1b]11;#ffffff\x1b\\");
                // The reply is in before the redraw.
                thread::sleep(Duration::from_millis(200));
                assert!(w.cli(&["refresh-client", "-S"]).status.success());
                settle_on(&a, &light, status);
            }
            a.keys(b"\x02d");
            a.exited(0);
        }
    });
}

/// tty.c `tty_send_requests` (tty.c:420): after the DECRQM 2026 query
/// both ask for the default colours (OSC 10, 11); a theme report
/// (`CSI ? 997 ; 1 n`) asks again (`server_client_report_theme` ->
/// `tty_repeat_requests(force)`, server-client.c:3315). vtmux follows
/// each with OSC 4 for palette entries 0-15 (the pane blend, D26).
#[test]
fn colour_queries_at_attach_and_on_a_theme_report() {
    const COLOURS: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\";
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        let mut v = vec!["new", "-d", "-s", "a"];
        v.extend(CAT);
        assert!(w.cli(&v).status.success());
        let mut a = w.attach(&["attach", "-t", "a"]);
        let mut wanted = b"\x1b[?2026$p".to_vec();
        wanted.extend_from_slice(COLOURS);
        a.wait(|a| find(&a.bytes.lock().unwrap(), &wanted).is_some());
        let what = bin.display().to_string();
        let vtmux = bin.as_path() == std::path::Path::new(env!("CARGO_BIN_EXE_vtmux"));
        let palette = |a: &Attached| find(&a.bytes.lock().unwrap(), b"\x1b]4;15;?\x1b\\").is_some();
        assert_eq!(palette(&a), vtmux, "{what}: OSC 4");
        let before = a.bytes.lock().unwrap().len();
        a.keys(b"\x1b[?997;1n");
        a.wait(|a| find(&a.bytes.lock().unwrap()[before..], COLOURS).is_some());
        a.keys(b"\x02d");
        a.exited(0);
    });
}

/// tty.c `tty_resize` (130-143): a terminal that reports 0 columns or 0
/// rows (a PTY nobody sized) is taken as 80 columns or 24 rows, so the
/// window it attaches to is 80x23, not shrunk to a column; the same
/// after a resize (`MSG_RESIZE`, server-client.c:2712-2730).
#[test]
fn zero_size_terminal_is_80x24() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let w = World::new(bin.clone());
        assert!(w.cli(&["new", "-d", "-s", "a", "cat -"]).status.success());
        let mut a = w.attach_sized(&["attach", "-t", "a"], 0, 0);
        let client = || {
            String::from_utf8_lossy(
                &w.cli(&["lsc", "-F", "#{client_width}x#{client_height}"])
                    .stdout,
            )
            .trim()
            .to_owned()
        };
        a.wait(|_| !client().is_empty());
        assert_eq!(client(), "80x24", "{}", bin.display());
        let window = || {
            display(
                &w,
                "#{window_width}x#{window_height} #{pane_width}x#{pane_height}",
            )
        };
        a.wait_labelled(&bin.display().to_string(), HANG, |_| {
            window() == "80x23 80x23"
        });
        // A later resize to 0x0 (MSG_RESIZE) is taken the same way.
        a.resize(40, 10);
        a.wait_labelled(&bin.display().to_string(), HANG, |_| client() == "40x10");
        a.resize(0, 0);
        a.wait_labelled(&bin.display().to_string(), HANG, |_| client() == "80x24");
    });
}

/// The server's open descriptors: `/proc/<pid>/fd` where there is one,
/// `lsof` elsewhere (macOS), its numbered descriptors only.
fn open_fds(pid: &str) -> Vec<String> {
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
        let mut fds: Vec<String> = entries
            .filter_map(|e| {
                let e = e.ok()?;
                let to = std::fs::read_link(e.path()).ok()?;
                Some(format!(
                    "{} {}",
                    e.file_name().to_string_lossy(),
                    to.display()
                ))
            })
            .collect();
        fds.sort();
        return fds;
    }
    let lsof = if std::path::Path::new("/usr/sbin/lsof").exists() {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let out = Command::new(lsof)
        .args(["-n", "-P", "-p", pid, "-F", "fn"])
        .output()
        .expect("lsof");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fds = Vec::new();
    let mut fd = None;
    for line in text.lines() {
        if let Some(f) = line.strip_prefix('f') {
            fd = f.parse::<u32>().ok();
        } else if let (Some(n), Some(f)) = (line.strip_prefix('n'), fd.take()) {
            fds.push(format!("{f} {n}"));
        }
    }
    fds
}

/// `args` succeed; their output, trimmed.
fn cli_ok(w: &World, args: &[&str]) -> String {
    let out = w.cli(args);
    assert!(
        out.status.success(),
        "{}: {args:?}: {}",
        w.bin.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Every way a pane, popup or job comes and goes, once, in session `a`
/// (window `w`, pane `a:w.0` running `cat -`, client `a` attached).
fn lifecycle_round(w: &World, a: &Attached) {
    let ok = |args: &[&str]| cli_ok(w, args);
    let until = |what: &str, f: &dyn Fn() -> bool| {
        let what = format!("{} {what}", w.bin.display());
        a.wait_labelled(&what, HANG, |_| f());
    };
    let panes = || {
        ok(&["lsp", "-s", "-t", "a", "-F", "#{pane_id}"])
            .lines()
            .count()
    };
    let split = |cmd: &[&str]| {
        let mut args = vec!["splitw", "-d", "-P", "-F", "#{pane_id}", "-t", "a:w"];
        args.extend(cmd);
        ok(&args)
    };
    ok(&["respawn-pane", "-k", "-t", "a:w.0", "cat", "-"]);
    ok(&["killp", "-t", &split(&["cat", "-"])]);
    split(&["sh", "-c", "exit 0"]);
    until("exited pane gone", &|| panes() == 1);
    ok(&["set", "-g", "remain-on-exit", "on"]);
    let p = split(&["sh", "-c", "exit 0"]);
    let dead = || ok(&["display", "-p", "-t", &p, "#{pane_dead}"]) == "1";
    until("pane dead", &dead);
    ok(&["respawn-pane", "-t", &p, "sh", "-c", "exit 0"]);
    until("respawned pane dead", &dead);
    ok(&["killp", "-t", &p]);
    ok(&["set", "-g", "remain-on-exit", "off"]);
    ok(&["neww", "-d", "-n", "x", "-t", "a:", "cat", "-"]);
    ok(&["killw", "-t", "a:x"]);
    ok(&["new", "-d", "-s", "b", "cat", "-"]);
    ok(&["kill-session", "-t", "b"]);
    let p = ok(&[
        "new-pane",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "a:w",
        "cat",
        "-",
    ]);
    ok(&["killp", "-t", &p]);
    ok(&["display-popup", "-t", "a", "-E", "true"]);
    // A CLI display-popup waits until the popup closes.
    let mut popup = Command::new(&w.bin)
        .args(w.args())
        .args(["display-popup", "-t", "a", "-T", "pp", "exec cat"])
        .env_clear()
        .envs(w.env())
        .spawn()
        .unwrap();
    a.wait(|a| pane_text(a).contains("pp"));
    ok(&["display-popup", "-C", "-t", "a"]);
    popup.wait().unwrap();
    ok(&["run-shell", "true"]);
    ok(&["run-shell", "-b", "true"]);
    ok(&["if-shell", "true", "set -g @x 1"]);
    ok(&["display", "-p", "#(echo hi)"]);
    ok(&["copy-mode", "-t", "a:w.0"]);
    ok(&["send", "-t", "a:w.0", "-X", "cancel"]);
    ok(&["pipe-pane", "-t", "a:w.0", "cat >/dev/null"]);
    ok(&["pipe-pane", "-t", "a:w.0"]);
}

/// A pane's master closes when the pane goes, by whatever way it goes, and
/// a popup's and a job's descriptors when they end (window.c
/// `window_pane_destroy`, popup.c `popup_free_cb`, job.c `job_free`), so
/// the server holds as many descriptors (so PTYs) after any number of
/// lifecycles as after the first: a leak of one per respawn exhausts
/// macOS's 511 PTYs (`kern.tty.ptmx_max`) over a test run.
#[test]
fn pane_lifecycles_leave_no_descriptor_behind() {
    par::each(&bins(), |bin| {
        let bin = bin.clone();
        let vtmux = bin.as_os_str() == env!("CARGO_BIN_EXE_vtmux");
        let w = World::new(bin.clone());
        let a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
        a.wait(|_| w.cli(&["lsc"]).stdout.len() > 1);
        cli_ok(&w, &["set", "-g", "status-right", "x"]);
        let pid = cli_ok(&w, &["display", "-p", "#{pid}"]);
        // The first round may open what lasts (a job's first use).
        lifecycle_round(&w, &a);
        let settled = |want: Option<usize>| {
            // Jobs, popups and exited panes finish on their own time.
            let end = Instant::now() + HANG;
            let mut last = open_fds(&pid);
            loop {
                thread::sleep(Duration::from_millis(200));
                let now = open_fds(&pid);
                let done = want.map_or(now == last, |n| now.len() == n);
                if done || Instant::now() > end {
                    return now;
                }
                last = now;
            }
        };
        let before = settled(None);
        for _ in 0..5 {
            lifecycle_round(&w, &a);
        }
        let same = |what: &str| {
            let after = settled(Some(before.len()));
            assert_eq!(
                after.len(),
                before.len(),
                "{} {what}: descriptors before {before:#?} after {after:#?}",
                bin.display()
            );
        };
        same("after 5 rounds");
        // A live upgrade keeps the descriptors it chose to, no more.
        if vtmux {
            cli_ok(&w, &["vtmux-upgrade"]);
            a.wait(|_| w.cli(&["lsc"]).stdout.len() > 1);
            same("after an upgrade");
        }
    });
}

/// Wait (at most 10 s) until the file a `cat > file` pane writes holds
/// exactly `want`.
fn file_is(path: &std::path::Path, want: &[u8]) {
    let what = format!(
        "{} to be {:?}",
        path.display(),
        String::from_utf8_lossy(want)
    );
    let read = || String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned();
    common::wait_for(&what, read, |got| got.as_bytes() == want);
}

/// D29 on (spec, *Protocol extensions (D28)*): a program that pushes kitty
/// flag 1 while `vtmux-kitty-keys` is on gets `CSI ? 1 u` for its query,
/// and every key that reaches it, typed at the attached client or named
/// by `send-keys`, as libghostty encodes it: Escape `CSI 27u`, C-c
/// `CSI 99;5u`, Enter `\r`, text as text, a typed Shift+Enter and C-i
/// apart from Enter and Tab. Root and prefix bindings still take their
/// keys, and the prefix sent on by `send-prefix` is a kitty key;
/// `send-keys -l` stays text and `#{pane_key_mode}` stays tmux's. Turning
/// the option off keeps the granted program's encoding (rule 5).
/// vtmux only: tmux 3.8 has no such option (the off state is the oracle
/// scenario `kitty_keys_off`).
#[test]
fn kitty_keys_reach_a_granted_pane_typed_and_sent() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let out = w.home.path().join("out");
    let reply = w.home.path().join("reply");
    let script = format!(
        "stty raw -echo; tmux wait-for go; printf '\\033[>1u\\033[?u'; \
         dd bs=1 count=5 of={} 2>/dev/null; printf R; exec cat > {}",
        reply.display(),
        out.display()
    );
    let mut a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", &script]);
    a.wait(|a| a.text().contains("\x1b[?1049h"));
    for c in [
        &["set", "-s", "vtmux-kitty-keys", "on"][..],
        &["set", "-s", "escape-time", "0"],
        &["bind", "-n", "F5", "set", "-g", "@k", "F5"],
        &["bind", "x", "set", "-g", "@p", "yes"],
        &["wait-for", "-S", "go"],
    ] {
        cli_ok(&w, c);
    }
    a.wait(|_| pane_line(&w) == "R");
    file_is(&reply, b"\x1b[?1u");
    assert_eq!(cli_ok(&w, &["display", "-p", "#{pane_key_mode}"]), "VT10x");
    let mut want: Vec<u8> = Vec::new();
    for (typed, sent) in [
        (&b"\x1b"[..], &b"\x1b[27u"[..]),
        (b"\x03", b"\x1b[99;5u"),
        (b"\r", b"\r"),
        (b"hi", b"hi"),
        (b"\x1b[13;2u", b"\x1b[13;2u"),
        (b"\x1b[105;5u", b"\x1b[105;5u"),
        (b"\t", b"\t"),
        (b"\x02\x02", b"\x1b[98;5u"),
    ] {
        a.keys(typed);
        want.extend_from_slice(sent);
        file_is(&out, &want);
    }
    // Bindings take their keys before the pane encoding is reached.
    a.keys(b"\x1b[15~");
    a.wait(|_| cli_ok(&w, &["display", "-p", "#{@k}"]) == "F5");
    a.keys(b"\x02x");
    a.wait(|_| cli_ok(&w, &["display", "-p", "#{@p}"]) == "yes");
    cli_ok(&w, &["send-keys", "-t", "a", "Escape", "C-c", "Enter", "a"]);
    cli_ok(&w, &["send-keys", "-t", "a", "-l", "C-c"]);
    want.extend_from_slice(b"\x1b[27u\x1b[99;5u\raC-c");
    file_is(&out, &want);
    cli_ok(&w, &["set", "-s", "vtmux-kitty-keys", "off"]);
    cli_ok(&w, &["send-keys", "-t", "a", "Escape"]);
    a.keys(b"\x03");
    want.extend_from_slice(b"\x1b[27u\x1b[99;5u");
    file_is(&out, &want);
}

/// D29's grant (spec, *Protocol extensions (D28)*): a pop back to 0, or a
/// push made on the alternate screen and left with it, gives tmux's
/// encoding back; a push made while the option is off stays ungranted
/// after it is turned on; one made while it is on outlives turning it
/// off; a respawn ends it. Each stage respawns the pane with a program
/// that writes what it gets to its own file.
#[test]
fn kitty_keys_grant_follows_the_program() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let a = w.attach(&["new", "-s", "a", "-n", "w", "cat", "-"]);
    a.wait(|a| a.text().contains("\x1b[?1049h"));
    let stages: [(&str, &str, &str, &[u8]); 5] = [
        ("popped", "on", "\\033[>1u\\033[<u", b"\x1b"),
        (
            "alternate",
            "on",
            "\\033[?1049h\\033[>1u\\033[?1049l",
            b"\x1b",
        ),
        ("pushed off", "off", "\\033[>1u", b"\x1b"),
        ("pushed on", "on", "\\033[>1u", b"\x1b[27u"),
        ("respawned", "on", "", b"\x1b"),
    ];
    for (i, (what, option, push, want)) in stages.into_iter().enumerate() {
        cli_ok(&w, &["set", "-s", "vtmux-kitty-keys", option]);
        let out = w.home.path().join(format!("out{i}"));
        let script = format!(
            "stty raw -echo; printf '{push}R'; exec cat > {}",
            out.display()
        );
        cli_ok(&w, &["respawn-pane", "-k", "-t", "a", "sh", "-c", &script]);
        common::wait(&format!("{what}: the pane's R"), || pane_line(&w) == "R");
        // The option flips after the program's push: neither way changes
        // what it was granted.
        let flipped = if option == "on" { "off" } else { "on" };
        cli_ok(&w, &["set", "-s", "vtmux-kitty-keys", flipped]);
        cli_ok(&w, &["send-keys", "-t", "a", "Escape"]);
        cli_ok(&w, &["send-keys", "-t", "a", "-H", "2e"]);
        let mut full = want.to_vec();
        full.push(b'.');
        file_is(&out, &full);
    }
}

/// D29's grant ends with the process group that pushed it: a program
/// killed without popping its flags leaves the shell its keys as tmux
/// sends them, not `CSI 99;5u` until a `reset`. The pane's shell runs the
/// program as a foreground job (`set -m`, its own process group), which
/// pushes flag 1 and is killed (SIGKILL). A key sent while it runs is kitty
/// (rule 5: a running program keeps its grant; it sits in the tty's queue
/// for the `cat` the shell then becomes), and the key sent after the shell
/// has reaped it is not. The shell signals the reap on a channel, not on
/// the screen: a job-control shell may report the kill there (dash prints
/// `Killed`, bash does not), so the pane's text is the host's. vtmux only
/// (tmux 3.8 has no such option).
#[test]
fn kitty_keys_grant_ends_when_the_pushing_program_is_killed() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let out = w.home.path().join("out");
    let pid = w.home.path().join("pid");
    let script = format!(
        "stty raw -echo; tmux wait-for go; set -m; \
         sh -c 'echo $$ > {}; printf \"\\033[>1uP\"; exec sleep 1000'; \
         tmux wait-for -S reaped; exec cat > {}",
        pid.display(),
        out.display()
    );
    let mut a = w.attach(&["new", "-s", "a", "-n", "w", "sh", "-c", &script]);
    a.wait(|a| a.text().contains("\x1b[?1049h"));
    cli_ok(&w, &["set", "-s", "vtmux-kitty-keys", "on"]);
    cli_ok(&w, &["wait-for", "-S", "go"]);
    // The program pushed (its `P` is on the screen) and is running.
    a.wait(|_| pane_line(&w) == "P");
    cli_ok(&w, &["send-keys", "-t", "a", "C-c"]);
    let program = std::fs::read_to_string(&pid).unwrap();
    let killed = std::process::Command::new(common::program("kill"))
        .args(["-9", program.trim()])
        .status()
        .unwrap();
    assert!(killed.success());
    // The shell reaped it and goes on to `cat`: no key is kitty now.
    cli_ok(&w, &["wait-for", "reaped"]);
    cli_ok(&w, &["send-keys", "-t", "a", "C-c", "Escape"]);
    file_is(&out, b"\x1b[99;5u\x03\x1b");
    // A pane that is typed at gets the same.
    a.keys(b"\x03");
    file_is(&out, b"\x1b[99;5u\x03\x1b\x03");
}

/// The desktop notifications in a terminal's bytes: each OSC 9 (not the
/// `9;4` progress bar) and OSC 777, whole, terminator included.
fn notifications(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(at) = bytes[i..].windows(2).position(|x| x == b"\x1b]") {
        let start = i + at;
        let body = &bytes[start + 2..];
        let Some(e) = body.iter().position(|&b| b == 0x07 || b == 0x1b) else {
            break;
        };
        let end = start + 2 + e + if body[e] == 0x1b { 2 } else { 1 };
        if (body.starts_with(b"9;") && !body.starts_with(b"9;4;")) || body.starts_with(b"777;") {
            out.push(bytes[start..end.min(bytes.len())].to_vec());
        }
        i = end.min(bytes.len());
    }
    out
}

/// A world for the D30 tests: session `a`, whose window 0 (`w`) runs a
/// program that writes each file named on a line of its input, and is
/// not current (window 1, `cat -`, is); `allow-passthrough all`; a client
/// attached that says it is Ghostty when `ghostty`.
fn notify_world(bin: PathBuf, ghostty: bool) -> (World, Attached) {
    let w = World::new(bin);
    let mut a = w.attach(&[
        "new",
        "-s",
        "a",
        "-n",
        "w",
        "sh",
        "-c",
        "while read -r f; do cat \"$f\"; done",
    ]);
    a.wait(|a| status_row(a).starts_with("[a]"));
    w.cli(&["set", "-g", "status-right", ""]);
    w.cli(&["set", "-g", "allow-passthrough", "all"]);
    w.cli(&["neww", "-n", "other", "cat", "-"]);
    a.wait(|a| status_row(a).contains("1:other*"));
    if ghostty {
        a.keys(b"\x1bP>|ghostty 1.2.3\x1b\\");
        common::wait("the termtype", || {
            String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_termtype}"]).stdout)
                .starts_with("ghostty ")
        });
    }
    (w, a)
}

/// The background pane of [`notify_world`] writes `bytes`, then a
/// passthrough marker: the client's bytes from before it up to the
/// marker, once the marker is there. A notification sent goes ahead of
/// passthrough read with or after it, so what is not there by then never
/// comes.
fn notify_emit(w: &World, a: &Attached, n: usize, bytes: &[u8]) -> Vec<u8> {
    let marker = format!("\x1b]1337;mark={n}\x07");
    let mut payload = bytes.to_vec();
    payload.extend_from_slice(format!("\x1bPtmux;\x1b\x1b]1337;mark={n}\x07\x1b\\").as_bytes());
    let file = w.home.path().join(format!("emit{n}"));
    std::fs::write(&file, payload).unwrap();
    let start = a.bytes.lock().unwrap().len();
    w.cli(&["send-keys", "-t", "a:0", "-l", &file.display().to_string()]);
    w.cli(&["send-keys", "-t", "a:0", "Enter"]);
    let has = |a: &Attached| {
        a.bytes.lock().unwrap()[start..]
            .windows(marker.len())
            .any(|x| x == marker.as_bytes())
    };
    a.wait_for(Duration::from_secs(20), has);
    let got = a.bytes.lock().unwrap()[start..].to_vec();
    let end = got
        .windows(marker.len())
        .position(|x| x == marker.as_bytes())
        .unwrap();
    got[..end].to_vec()
}

/// What D30's tests have a pane write: OSC 9 and 777, by BEL and by ST.
const NOTIFY: &[u8] = b"\x1b]9;one\x07\x1b]777;notify;Two;body two\x1b\\";

/// D30 off (the default): a Ghostty client gets no notification from a
/// pane, as from tmux 3.8, which drops them (input.c `input_osc_9`,
/// `input_exit_osc`).
#[test]
fn notifications_off_reach_no_terminal() {
    par::each(&bins(), |bin| {
        let (w, a) = notify_world(bin.clone(), true);
        let got = notify_emit(&w, &a, 0, NOTIFY);
        assert_eq!(
            notifications(&got),
            Vec::<Vec<u8>>::new(),
            "{}",
            bin.display()
        );
    });
}

/// D30 on: a Ghostty client gets a background pane's OSC 9 and OSC 777,
/// each in its own form, within Ghostty's limits (one a second, an
/// identical one once in 5 s): a flood comes down to its first. `9;4`
/// and the `ConEmu` forms are not notifications, and an OSC 9 by
/// `DCS tmux;` passthrough arrives once, as passthrough.
#[test]
fn notifications_on_reach_a_ghostty_client() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), true);
    w.cli(&["set", "-s", "vtmux-notifications", "on"]);
    let ours = |n: &[u8]| notifications(n);
    let got = notify_emit(
        &w,
        &a,
        0,
        b"\x1b]9;4;1;50\x07\x1b]9;2;box\x07\x1b]9;one\x07",
    );
    assert_eq!(ours(&got), [b"\x1b]9;one\x1b\\".to_vec()]);
    // Later than a second after the one before, so this one goes too.
    thread::sleep(Duration::from_millis(1100));
    let got = notify_emit(&w, &a, 1, b"\x1b]777;notify;Two;body two\x1b\\");
    assert_eq!(ours(&got), [b"\x1b]777;notify;Two;body two\x1b\\".to_vec()]);
    thread::sleep(Duration::from_millis(1100));
    let got = notify_emit(
        &w,
        &a,
        2,
        b"\x1b]9;f1\x07\x1b]9;f2\x07\x1b]777;notify;F;3\x07\x1b]9;f1\x07",
    );
    assert_eq!(ours(&got), [b"\x1b]9;f1\x1b\\".to_vec()], "a flood");
    // Passthrough is as before: the payload raw, with nothing added
    // (and a second after the flood, so an addition would not be cut).
    thread::sleep(Duration::from_millis(1100));
    let got = notify_emit(&w, &a, 3, b"\x1bPtmux;\x1b\x1b]9;wrapped\x07\x1b\\");
    assert_eq!(ours(&got), [b"\x1b]9;wrapped\x07".to_vec()], "passthrough");
}

/// D30 on: a client whose terminal is not Ghostty gets nothing.
#[test]
fn notifications_on_skip_other_terminals() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), false);
    w.cli(&["set", "-s", "vtmux-notifications", "on"]);
    let got = notify_emit(&w, &a, 0, NOTIFY);
    assert_eq!(notifications(&got), Vec::<Vec<u8>>::new());
}

/// A popup of [`notify_world`]'s client `a` runs a program that writes
/// `bytes` then a passthrough marker (a popup's passthrough goes to its
/// client under the global `allow-passthrough`, as does its notification,
/// ahead of the payloads of the read it came in): the client's bytes from
/// before it up to the marker. The popup is closed again.
fn popup_emit(w: &World, a: &Attached, bytes: &[u8]) -> Vec<u8> {
    let marker = "\x1b]1337;mark=popup\x07";
    let mut payload = bytes.to_vec();
    payload.extend_from_slice(b"\x1bPtmux;\x1b\x1b]1337;mark=popup\x07\x1b\\");
    let file = w.home.path().join("popup-emit");
    std::fs::write(&file, payload).unwrap();
    let name = String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_name}"]).stdout)
        .trim()
        .to_owned();
    let start = a.bytes.lock().unwrap().len();
    // Opening one waits for it to close (cmd-display-menu.c:703).
    let mut opened = Command::new(&w.bin)
        .args(w.args())
        .args(["display-popup", "-c", &name, "-w", "20", "-h", "5"])
        .arg(format!("cat {}; exec cat -", sh_quote(&file)))
        .env_clear()
        .envs(w.env())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    a.wait_for(Duration::from_secs(20), |a| {
        a.bytes.lock().unwrap()[start..]
            .windows(marker.len())
            .any(|x| x == marker.as_bytes())
    });
    let got = a.bytes.lock().unwrap()[start..].to_vec();
    let end = got
        .windows(marker.len())
        .position(|x| x == marker.as_bytes())
        .unwrap();
    w.cli(&["display-popup", "-C", "-c", &name]);
    opened.wait().unwrap();
    got[..end].to_vec()
}

/// D30 off (the default): a popup's notifications reach no terminal, as
/// from tmux 3.8, which drops them like a pane's.
#[test]
fn popup_notifications_off_reach_no_terminal() {
    par::each(&bins(), |bin| {
        let (w, a) = notify_world(bin.clone(), true);
        let got = popup_emit(&w, &a, NOTIFY);
        assert_eq!(
            notifications(&got),
            Vec::<Vec<u8>>::new(),
            "{}",
            bin.display()
        );
    });
}

/// D30 on: a popup's program (a `display-popup -E` agent) notifies like a
/// pane: its client, a Ghostty, gets its OSC 9 and 777 within Ghostty's
/// limits (a second apart: the two written together come down to the
/// first), and `9;4` is not one.
#[test]
fn popup_notifications_on_reach_its_ghostty_client() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), true);
    w.cli(&["set", "-s", "vtmux-notifications", "on"]);
    let got = popup_emit(
        &w,
        &a,
        b"\x1b]9;4;1;50\x07\x1b]777;notify;Pop;body\x1b\\\x1b]9;two\x07",
    );
    assert_eq!(
        notifications(&got),
        [b"\x1b]777;notify;Pop;body\x1b\\".to_vec()]
    );
}

/// D30 on: a popup's notification goes to a Ghostty client only.
#[test]
fn popup_notifications_on_skip_other_terminals() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), false);
    w.cli(&["set", "-s", "vtmux-notifications", "on"]);
    let got = popup_emit(&w, &a, NOTIFY);
    assert_eq!(notifications(&got), Vec::<Vec<u8>>::new());
}

/// D31 (spec, *Protocol extensions*): a pane program for the in-band resize
/// tests, and what it reads. The program puts its tty in raw mode, logs
/// everything it reads (mode 2048 reports and the test's markers) to a file
/// with a background `cat`, sets `?2048h` if asked, then prints `S`.
struct InbandLog<'a> {
    w: &'a World,
    log: PathBuf,
    /// What the log must hold by now.
    want: String,
    marks: usize,
}

impl<'a> InbandLog<'a> {
    fn new(w: &'a World) -> Self {
        Self {
            w,
            log: w.home.path().join("inband.log"),
            want: String::new(),
            marks: 0,
        }
    }

    /// The program's script: `set` sets mode 2048; `lower` waits for
    /// `wait-for -S lower`, then resets it and prints `L` (a pane waiting
    /// on `wait-for` holds a live upgrade back, so only where asked).
    fn program(&self, set: bool, lower: bool) -> String {
        let mode = if set { "\\033[?2048h" } else { "" };
        let lower = if lower {
            "tmux wait-for lower </dev/null && printf '\\033[?2048lL'; "
        } else {
            ""
        };
        format!(
            "stty raw -echo; exec 3<&0; cat <&3 >>'{}' & printf '{mode}S'; {lower}wait",
            self.log.display()
        )
    }

    /// A granted program that resets mode 2048 and prints `L` at SIGUSR1
    /// (no `wait-for`, which would hold a live upgrade back).
    fn program_lowered_by_usr1(&self) -> String {
        format!(
            "stty raw -echo; trap \"printf '\\033[?2048lL'\" USR1; exec 3<&0; \
             cat <&3 >>'{}' & printf '\\033[?2048hS'; while :; do wait; done",
            self.log.display()
        )
    }

    /// `pane`'s plain text once it holds `has`.
    fn shows(&self, pane: &str, has: &str) {
        common::wait_for(
            &format!("{pane} to show {has:?}"),
            || cli_ok(self.w, &["capture-pane", "-p", "-t", pane]),
            |text| text.contains(has),
        );
    }

    /// `pane`'s size, columns and rows.
    fn size(&self, pane: &str) -> (u16, u16) {
        let out = cli_ok(
            self.w,
            &["display", "-p", "-t", pane, "#{pane_width} #{pane_height}"],
        );
        let (x, y) = out.split_once(' ').unwrap();
        (x.parse().unwrap(), y.parse().unwrap())
    }

    /// The size `pane`'s program reads from its tty (`TIOCGWINSZ`).
    fn tty_size(&self, pane: &str) -> (u16, u16) {
        let tty = cli_ok(self.w, &["display", "-p", "-t", pane, "#{pane_tty}"]);
        let fd = rustix::fs::open(
            tty.as_str(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let ws = rustix::termios::tcgetwinsize(&fd).unwrap();
        (ws.ws_col, ws.ws_row)
    }

    /// The report of a pane of `cols` x `rows`: `CSI 48 ; rows ; cols ;
    /// height ; width t`, tmux's 16x32 pixel cells (D-014).
    fn report((cols, rows): (u16, u16)) -> String {
        let (x, y) = (u32::from(cols), u32::from(rows));
        format!("\x1b[48;{y};{x};{};{}t", y * 32, x * 16)
    }

    /// A marker typed into `pane` after everything before it, then the
    /// log must be exactly what it should be: each report once, in order.
    fn mark(&mut self, pane: &str) {
        self.marks += 1;
        let m = format!("<{}>", self.marks);
        cli_ok(self.w, &["send-keys", "-t", pane, "-l", &m]);
        self.want.push_str(&m);
        common::wait_for(
            &format!("the log to be {:?}", self.want),
            || String::from_utf8_lossy(&std::fs::read(&self.log).unwrap_or_default()).into_owned(),
            |got| *got == self.want,
        );
    }

    /// The program in `pane` has started; `granted`: it was sent a report
    /// of the pane's size at its `?2048h`.
    fn started(&mut self, pane: &str, granted: bool) {
        self.shows(pane, "S");
        if granted {
            self.want.push_str(&Self::report(self.size(pane)));
        }
        self.mark(pane);
    }

    /// `f` changes `pane`'s size. Once its tty has the new size the
    /// program has had its report, if `reported`, and the marker follows.
    fn change(&mut self, pane: &str, reported: bool, what: &str, f: impl FnOnce()) {
        let before = self.size(pane);
        f();
        let after = self.size(pane);
        assert_ne!(before, after, "{what} changes {pane}'s size");
        common::wait(&format!("{what}: {pane}'s tty never {after:?}"), || {
            self.tty_size(pane) == after
        });
        if reported {
            self.want.push_str(&Self::report(after));
        }
        self.mark(pane);
    }
}

/// Wait until window `a:w` is `size` (`WxH`): a client's resize reaches the
/// server on its own time.
fn window_is(w: &World, size: &str) {
    let format = "#{window_width}x#{window_height}";
    common::wait_for(
        &format!("window {size}"),
        || cli_ok(w, &["display", "-p", "-t", "a:w", format]),
        |got| got == size,
    );
}

/// D31 on: a program that sets `?2048h` gets a report at once, then one
/// after every size change of its pane, once its pty has the size: a
/// layout change, zoom, a client attaching and resizing, a swap, break and
/// join across sizes, `resize-window`. A respawn ends the grant: the new
/// program gets none until it sets the mode itself. Each path is checked
/// on its own, so one that misses its report fails here. vtmux only.
#[test]
fn inband_resize_reports_every_size_change() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut l = InbandLog::new(&w);
    cli_ok(
        &w,
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "60", "-y", "20", "cat", "-",
        ],
    );
    cli_ok(&w, &["set", "-s", "vtmux-inband-resize", "on"]);
    cli_ok(
        &w,
        &[
            "split-window",
            "-d",
            "-t",
            "%0",
            "sh",
            "-c",
            &l.program(true, false),
        ],
    );
    l.started("%1", true);
    l.change("%1", true, "a layout", || {
        cli_ok(&w, &["select-layout", "-t", "a:w", "even-horizontal"]);
    });
    l.change("%1", true, "zoom", || {
        cli_ok(&w, &["resize-pane", "-Z", "-t", "%1"]);
    });
    l.change("%1", true, "unzoom", || {
        cli_ok(&w, &["resize-pane", "-Z", "-t", "%1"]);
    });
    let mut client = None;
    l.change("%1", true, "an attach", || {
        client = Some(w.attach_sized(&["attach", "-t", "a"], 70, 22));
        window_is(&w, "70x21");
    });
    let mut client = client.unwrap();
    l.change("%1", true, "a client resize", || {
        client.resize(64, 18);
        window_is(&w, "64x17");
    });
    l.change("%1", true, "resize-pane", || {
        cli_ok(&w, &["resize-pane", "-t", "%0", "-x", "10"]);
    });
    l.change("%1", true, "a swap", || {
        cli_ok(&w, &["swap-pane", "-d", "-s", "%1", "-t", "%0"]);
    });
    l.change("%1", true, "a break", || {
        cli_ok(&w, &["break-pane", "-d", "-s", "%1"]);
    });
    l.change("%1", true, "a join", || {
        cli_ok(&w, &["join-pane", "-d", "-s", "%1", "-t", "%0"]);
    });
    l.change("%1", true, "resize-window", || {
        cli_ok(&w, &["resize-window", "-t", "a:w", "-x", "50", "-y", "15"]);
    });
    // A respawn: the new program is not granted until it sets the mode.
    let program = l.program(false, false);
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%1", "sh", "-c", &program],
    );
    l.started("%1", false);
    l.change("%1", false, "resize-window after a respawn", || {
        cli_ok(&w, &["resize-window", "-t", "a:w", "-x", "56", "-y", "14"]);
    });
    let program = l.program(true, false);
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%1", "sh", "-c", &program],
    );
    l.started("%1", true);
    l.change("%1", true, "resize-window after a granted respawn", || {
        cli_ok(&w, &["resize-window", "-t", "a:w", "-x", "50", "-y", "15"]);
    });
}

/// D31's grant follows the program, not the option (D28 rule 5): a set
/// while the option is off stays ungranted after it is turned on; a
/// granted program keeps its reports after it is turned off, until it
/// resets the mode. With the option off nothing is reported, as in tmux.
#[test]
fn inband_resize_grant_follows_the_program() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut l = InbandLog::new(&w);
    let program = l.program(true, true);
    cli_ok(
        &w,
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "60", "-y", "20", "sh", "-c", &program,
        ],
    );
    l.started("%0", false);
    let resize = |x: &str, y: &str| {
        cli_ok(&w, &["resize-window", "-t", "a:w", "-x", x, "-y", y]);
    };
    l.change("%0", false, "option off", || resize("50", "15"));
    cli_ok(&w, &["set", "-s", "vtmux-inband-resize", "on"]);
    l.change("%0", false, "set while off", || resize("40", "12"));
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%0", "sh", "-c", &program],
    );
    l.started("%0", true);
    l.change("%0", true, "granted", || resize("50", "15"));
    cli_ok(&w, &["set", "-s", "vtmux-inband-resize", "off"]);
    l.change("%0", true, "granted, option off", || resize("40", "12"));
    cli_ok(&w, &["wait-for", "-S", "lower"]);
    l.shows("%0", "SL");
    l.change("%0", false, "after ?2048l", || resize("50", "15"));
}

/// D31 across a live upgrade: the grant is carried, and a client resized
/// while the server moves onto its binary is reported once, at its new
/// size, whether the old image, the re-attach or the new image sees it
/// (spec D31, *Live upgrade*).
#[test]
fn inband_resize_carries_across_an_upgrade() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut l = InbandLog::new(&w);
    cli_ok(&w, &["new", "-d", "-s", "a", "-n", "w", "cat", "-"]);
    cli_ok(&w, &["set", "-g", "status-right", "R"]);
    cli_ok(&w, &["set", "-s", "vtmux-inband-resize", "on"]);
    let mut client = w.attach_sized(&["attach", "-t", "a"], 60, 20);
    window_is(&w, "60x19");
    let program = l.program(true, false);
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%0", "sh", "-c", &program],
    );
    l.started("%0", true);
    l.change("%0", true, "a client resized across an upgrade", || {
        thread::scope(|s| {
            let up = s.spawn(|| w.cli(&["vtmux-upgrade"]));
            client.resize(50, 16);
            let up = up.join().unwrap();
            assert!(up.status.success(), "{up:?}");
        });
        window_is(&w, "50x15");
    });
    l.change("%0", true, "a client resized after an upgrade", || {
        client.resize(56, 18);
        window_is(&w, "56x17");
    });
}

/// D31 and a downgrade (orchestrator, `d31_inband_resize` round 2): a
/// granted program stopped handling `SIGWINCH` (neovim), so a binary that
/// can't keep the grant would leave it drawing at its old size. The
/// snapshot then requires `inband-resize-grant`, and an upgrade onto a
/// build that lacks it (the dry run reads as one, `VTMUX_TEST_RESUME_FAIL`
/// `lacks ...`) is refused, saying why; the program keeps its reports. Once
/// the program resets the mode, or exits, the same upgrade goes through.
#[test]
fn inband_resize_grant_refuses_a_downgrade_until_released() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let mut l = InbandLog::new(&w);
    let older = w.home.path().join("vtmux-older");
    std::fs::write(
        &older,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n--vtmux-check-snapshot) \
             VTMUX_TEST_RESUME_FAIL='lacks inband-resize-grant'; \
             export VTMUX_TEST_RESUME_FAIL;;\nesac\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_vtmux")
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&older, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let older = older.to_str().unwrap();
    let program = l.program_lowered_by_usr1();
    cli_ok(
        &w,
        &[
            "new", "-d", "-s", "a", "-n", "w", "-x", "60", "-y", "20", "cat", "-",
        ],
    );
    cli_ok(&w, &["set", "-s", "vtmux-inband-resize", "on"]);
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%0", "sh", "-c", &program],
    );
    l.started("%0", true);
    let pid = cli_ok(&w, &["display", "-p", "#{pid}"]);
    let resize = |x: &str, y: &str| {
        cli_ok(&w, &["resize-window", "-t", "a:w", "-x", x, "-y", y]);
    };
    let refused = |w: &World| {
        let up = w.cli(&["vtmux-upgrade", "-b", older]);
        let err = String::from_utf8_lossy(&up.stderr).into_owned();
        assert_eq!(up.status.code(), Some(1), "{up:?}");
        assert!(
            err.starts_with("a program relies on in-band resize in %0: ")
                && err.contains("once it turns mode 2048 off or exits")
                && err.contains("snapshot requires `inband-resize-grant`"),
            "{err:?}"
        );
        assert_eq!(cli_ok(w, &["display", "-p", "#{pid}"]), pid);
    };
    refused(&w);
    l.change("%0", true, "granted, after the refusal", || {
        resize("50", "15");
    });
    // The program resets the mode: nothing is required any more.
    let sh = cli_ok(&w, &["display", "-p", "-t", "%0", "#{pane_pid}"]);
    let sh = rustix::process::Pid::from_raw(sh.parse().unwrap()).unwrap();
    rustix::process::kill_process(sh, rustix::process::Signal::USR1).unwrap();
    l.shows("%0", "SL");
    let up = w.cli(&["vtmux-upgrade", "-b", older]);
    assert!(up.status.success(), "{up:?}");
    l.change("%0", false, "after ?2048l and the upgrade", || {
        resize("40", "12");
    });
    // Granted again, then the program exits: the upgrade goes through.
    cli_ok(
        &w,
        &["respawn-pane", "-k", "-t", "%0", "sh", "-c", &program],
    );
    l.started("%0", true);
    refused(&w);
    cli_ok(&w, &["respawn-pane", "-k", "-t", "%0", "cat", "-"]);
    let up = w.cli(&["vtmux-upgrade", "-b", older]);
    assert!(up.status.success(), "{up:?}");
}

/// The OSC 8 sequences in `text` (ended by ST or BEL), each once, sorted:
/// what is written when differs with how the screen is drawn.
fn osc8(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (at, _) in text.match_indices("\x1b]8;") {
        let rest = &text[at..];
        let end = [
            rest.find("\x1b\\").map(|e| e + 2),
            rest.find('\x07').map(|e| e + 1),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
        let seq = rest[..end].escape_debug().to_string();
        if !out.contains(&seq) {
            out.push(seq);
        }
    }
    out.sort();
    out
}

/// The client's screen as `capture-pane -e` of the terminal shows it:
/// each cell's style and its link, the id the terminal was given and the
/// URI.
fn linked_screen(a: &Attached) -> String {
    let opts = CaptureOpts {
        escapes: true,
        ..CaptureOpts::default()
    };
    String::from_utf8_lossy(&capture(&a.screen(), opts)).replace('\x1b', "\\e")
}

/// What a pane program prints: links as `ls --hyperlink=always` writes
/// them (one link of its own per name, no `id=`; a URI with a backslash,
/// which tmux keeps escaped, hyperlinks.c `hyperlinks_put`), one link
/// with an `id=` in two places, and a link without one wrapped over two
/// lines.
fn link_lines() -> String {
    let mut s = String::new();
    for name in ["a.txt", "b c", "d\\e"] {
        write!(s, "\x1b]8;;file://h/t/{name}\x1b\\{name}\x1b]8;;\x1b\\  ").unwrap();
    }
    s.push_str("\r\n\x1b]8;id=x;http://e/\x1b\\one\x1b]8;;\x1b\\ mid ");
    s.push_str("\x1b]8;id=x;http://e/\x1b\\two\x1b]8;;\x1b\\\r\n");
    write!(
        s,
        "\x1b]8;;http://w/\x1b\\{}\x1b]8;;\x1b\\\r\n",
        "W".repeat(50)
    )
    .unwrap();
    s
}

/// `ls --hyperlink=always` is GNU's (macOS's `ls` has no such flag).
fn ls_has_hyperlink() -> bool {
    // The `ls` a pane finds (`World::env`'s PATH), not the test's own.
    Command::new("ls")
        .env("PATH", "/usr/bin:/bin")
        .args(["--hyperlink=always", "/"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// tty.c `tty_hyperlink`: a terminal with the `hyperlinks` feature
/// (tty-features.c:96-109, `Hls`) is given each link as tmux words it,
/// `OSC 8 ; id=tmuxN ; URI ST` with the link's external id (hyperlinks.c
/// `hyperlinks_put`: one for each link without an `id=`, one for a URI and
/// `id=` however often written, so a wrapped link is one link), and
/// `OSC 8 ; ; ST` where it ends; the links of real `ls --hyperlink=always`
/// output where the host has it; and a `link=` style in the status line
/// (format-draw.c, whose URI is its id). A terminal without the feature
/// (xterm-256color's own entry) is given none.
#[test]
fn hyperlinks_reach_a_terminal_with_the_feature() {
    let dir = tempfile::tempdir().unwrap();
    for f in ["one", "two words", "three"] {
        std::fs::write(dir.path().join(f), b"").unwrap();
    }
    let ls = ls_has_hyperlink();
    if !ls {
        common::skip("ls has no --hyperlink: the links of real ls output are not compared");
    }
    let lines = link_lines();
    let dir_arg = dir.path().to_str().unwrap().to_owned();
    let results = par::map(&bins(), 2, |bin| {
        let mut seen = Vec::new();
        for case in ["printf", "ls", "status", "plain", "xtversion"] {
            if case == "ls" && !ls {
                continue;
            }
            let w = World::new(bin.clone());
            let program = match case {
                "ls" => "cd \"$0\" && ls --hyperlink=always && printf END; exec cat -",
                "status" => "printf END; exec cat -",
                _ => "printf %s \"$0\"; printf END; exec cat -",
            };
            let arg = if case == "ls" { &dir_arg } else { &lines };
            w.cli(&[
                "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", program, arg,
            ]);
            w.cli(&["set", "-g", "status-right", "R"]);
            if case == "status" {
                w.cli(&[
                    "set",
                    "-g",
                    "status-left",
                    "#[link=https://s.example/]SL#[link=] ",
                ]);
            }
            let features: &[&str] = if matches!(case, "plain" | "xtversion") {
                &[]
            } else {
                &["-T", "hyperlinks"]
            };
            let mut a = w.attach(&[features, &["attach", "-t", "a"]].concat());
            a.wait(|a| pane_text(a).contains("END") && status_row(a).contains("0:w"));
            if case == "xtversion" {
                // tty-keys.c `tty_keys_extended_device_attributes`: the
                // terminal names itself; Ghostty has the feature
                // (tty-features.c), and the client is drawn again.
                assert_eq!(osc8(&a.text()), Vec::<String>::new());
                a.keys(b"\x1bP>|ghostty 1.2.3\x1b\\");
                a.wait(|a| osc8(&a.text()).len() > 2);
            }
            let ids = osc8(&a.text());
            if case == "plain" {
                assert!(ids.is_empty(), "{}: {ids:?}", bin.display());
            }
            let mut screen = linked_screen(&a);
            if case == "xtversion" {
                // The status line's colours follow the new features
                // (RGB) in vtmux's redraw, not yet in tmux's.
                screen.truncate(screen.trim_end().rfind('\n').unwrap_or(0));
            }
            seen.push(format!("{case}: {ids:?}\n{screen}"));
        }
        seen
    });
    for (v, t) in results[0].iter().zip(&results[1]) {
        assert_eq!(v, t, "vtmux (left) vs tmux 3.8 (right)");
    }
    // The terminal (as the observer's capture shows it, escaping a
    // backslash again) was given tmux's ids and URIs.
    let printf = &results[0][0];
    for want in [
        r"\e]8;id=tmux1;file://h/t/a.txt\e\a.txt\e]8;;\e\",
        r"\e]8;id=tmux3;file://h/t/d\\\\e\e\d\e",
        r"\e]8;id=tmux4;http://e/\e\one",
        r"\e]8;id=tmux4;http://e/\e\two",
        r"\e]8;id=tmux5;http://w/\e\WWWW",
    ] {
        assert!(printf.contains(want), "{want} in {printf}");
    }
    assert!(!printf.contains("tmux6"), "{printf}");
}

/// tty-draw.c `tty_draw_line_get_empty`: a cell in a link is never empty
/// (`gc->link == 0`), so linked spaces at the end of a row, or a row of
/// them, are written with their link and not erased by `\e[K`, which
/// would end it; the terminal's cells (`capture-pane -e` of the observer
/// shows an erased cell apart from a space) are tmux's, on a terminal with
/// the `hyperlinks` feature and on one without.
#[test]
fn linked_spaces_at_the_end_of_a_row_stay_linked() {
    let lines = "\x1b]8;;http://sp/\x1b\\cd        \x1b]8;;\x1b\\\r\n\
                 \x1b]8;;http://sp/\x1b\\            \x1b]8;;\x1b\\\r\n\
                 ab\x1b]8;;http://sp/\x1b\\ \x1b]8;;\x1b\\";
    let results = par::map(&bins(), 2, |bin| {
        ["hyperlinks", "plain"]
            .map(|case| {
                let w = World::new(bin.clone());
                w.cli(&[
                    "new",
                    "-d",
                    "-s",
                    "a",
                    "-n",
                    "w",
                    "-x",
                    "12",
                    "-y",
                    "6",
                    "sh",
                    "-c",
                    "printf %s \"$0\"; printf END; exec cat -",
                    lines,
                ]);
                w.cli(&["set", "-g", "status-right", "R"]);
                let features: &[&str] = if case == "plain" {
                    &[]
                } else {
                    &["-T", "hyperlinks"]
                };
                let a = w.attach(&[features, &["attach", "-t", "a"]].concat());
                a.wait(|a| pane_text(a).contains("END") && status_row(a).contains("0:w"));
                format!("{case}: {:?}\n{}", osc8(&a.text()), linked_screen(&a))
            })
            .join("\n")
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// A terminal that is given no links (no `hyperlinks` feature) shows none,
/// so text a program prints again with only a new link id (a new implicit
/// id each time, as `ls --hyperlink` or a status loop does) is not sent to
/// it again; one that is given links is sent each new id. (vtmux only: tmux
/// writes what the program wrote, tty.c `tty_cmd_cells`.)
#[test]
fn unchanged_linked_text_is_not_sent_again_to_a_terminal_without_links() {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let program = "show() { printf '\\033[1;1H\\033]8;;http://l/\\033\\\\SAME-LINK-TEXT\\033]8;;\\033\\\\ #%s ' \"$1\"; }; \
                   show n0; while read x; do show \"$x\"; done";
    w.cli(&[
        "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "6", "sh", "-c", program,
    ]);
    w.cli(&["set", "-g", "status-right", "R"]);
    let with = w.attach(&["-T", "hyperlinks", "attach", "-t", "a"]);
    let without = w.attach(&["attach", "-t", "a"]);
    let shows = |a: &Attached, n: &str| pane_text(a).contains(&format!("SAME-LINK-TEXT #{n}"));
    for n in ["n0", "n1", "n2", "n3", "n4"] {
        if n != "n0" {
            w.cli(&["send", "-t", "a", n, "Enter"]);
        }
        for a in [&with, &without] {
            a.wait(|a| shows(a, n));
        }
    }
    let sent = |a: &Attached| a.text().matches("SAME-LINK-TEXT").count();
    assert_eq!(sent(&without), 1, "{:?}", without.text());
    assert_eq!(sent(&with), 5, "{:?}", with.text());
}

/// Links in copy mode and in a popup reach the terminal as the pane's do:
/// copy mode draws the pane's links (window-copy.c
/// `window_copy_init` shares the pane's `hyperlinks`), here ones scrolled
/// into history before anything drew them, with the ids tmux gave them;
/// a popup's links are its own screen's (popup.c `popup_draw_cb`).
#[test]
fn hyperlinks_in_copy_mode_and_a_popup() {
    // No space inside a link: copy mode draws a space by moving the
    // cursor over it (`\e[C`), leaving the terminal's cell as it was.
    let lines = link_lines().replace("b c", "b_c");
    let popup_lines =
        "\x1b]8;id=p;http://p/\x1b\\in popup\x1b]8;;\x1b\\ \x1b]8;;http://q/\x1b\\q\x1b]8;;\x1b\\";
    let results = par::map(&bins(), 2, |bin| {
        let w = World::new(bin.clone());
        let program = "printf %s \"$0\"; i=0; while [ $i -lt 12 ]; do echo; i=$((i+1)); done; printf END; exec cat -";
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", program, &lines,
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        // The default shows the top line's time.
        w.cli(&[
            "set",
            "-g",
            "copy-mode-position-format",
            "#[align=right]P#{scroll_position}",
        ]);
        let a = w.attach(&["-T", "hyperlinks", "attach", "-t", "a"]);
        a.wait(|a| pane_text(a).contains("END") && status_row(a).contains("0:w"));
        let mut seen = vec![format!("pane: {:?}", osc8(&a.text()))];
        w.cli(&["copy-mode", "-t", "a"]);
        w.cli(&["send", "-t", "a", "-X", "history-top"]);
        a.wait(|a| pane_text(a).contains("b_c") && pane_text(a).contains("P8"));
        seen.push(format!(
            "copy mode: {:?}\n{}",
            osc8(&a.text()),
            linked_screen(&a)
        ));
        w.cli(&["send", "-t", "a", "-X", "cancel"]);
        a.wait(|a| !pane_text(a).contains("a.txt"));
        let client = client_name(&w, "a");
        let popup = format!("printf %s '{popup_lines}'; exec cat -");
        // display-popup waits for the popup to close (CMD_RETURN_WAIT).
        let mut shown = Command::new(&w.bin)
            .args(w.args())
            .args(["display-popup", "-c", &client, "-w", "30", "-h", "5"])
            .args(["sh", "-c", &popup])
            .env_clear()
            .envs(w.env())
            .spawn()
            .unwrap();
        a.wait(|a| pane_text(a).contains("in popup q"));
        seen.push(format!(
            "popup: {:?}\n{}",
            osc8(&a.text()),
            linked_screen(&a)
        ));
        w.cli(&["display-popup", "-C", "-c", &client]);
        let end = Instant::now() + HANG;
        while shown.try_wait().unwrap().is_none() {
            if Instant::now() > end {
                let _ = shown.kill();
                panic!("display-popup did not return");
            }
            thread::sleep(Duration::from_millis(10));
        }
        seen
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
    let [pane, copy, popup] = &results[0][..] else {
        panic!("{:?}", results[0])
    };
    assert_eq!(pane, "pane: []", "the links scrolled away undrawn");
    assert!(
        copy.contains(r"\e]8;id=tmux1;file://h/t/a.txt\e\a.txt"),
        "{copy}"
    );
    assert!(copy.contains(r"\e]8;id=tmux5;http://w/\e\WWWW"), "{copy}");
    assert!(
        popup.contains(r"\e]8;id=tmux6;http://p/\e\in popup"),
        "{popup}"
    );
    assert!(popup.contains(r"\e]8;id=tmux7;http://q/\e\q"), "{popup}");
}

/// Two clients on one window at one size, one with the `hyperlinks`
/// feature and one without: only the first is given the links, so the
/// two are never sent one frame (`render/share.rs` shares frames between
/// clients of the same terminal capabilities only).
#[test]
fn clients_with_and_without_hyperlinks_get_their_own_frames() {
    let lines = link_lines();
    let results = par::map(&bins(), 2, |bin| {
        let w = World::new(bin.clone());
        let program = "read x; printf %s \"$0\"; printf END; exec cat -";
        w.cli(&[
            "new", "-d", "-s", "a", "-n", "w", "-x", "40", "-y", "9", "sh", "-c", program, &lines,
        ]);
        w.cli(&["set", "-g", "status-right", "R"]);
        let with = w.attach(&["-T", "hyperlinks", "attach", "-t", "a"]);
        with.wait(|a| status_row(a).contains("0:w"));
        let without = w.attach(&["attach", "-t", "a"]);
        without.wait(|a| status_row(a).contains("0:w"));
        w.cli(&["send", "-t", "a", "Enter"]);
        for a in [&with, &without] {
            a.wait(|a| pane_text(a).contains("END"));
        }
        let (a, b) = (osc8(&with.text()), osc8(&without.text()));
        assert!(b.is_empty(), "{}: {b:?}", bin.display());
        assert!(!a.is_empty(), "{}", bin.display());
        // Both show the same text.
        assert_eq!(pane_text(&with), pane_text(&without), "{}", bin.display());
        format!("{a:?}\n{}", linked_screen(&with))
    });
    assert_eq!(results[0], results[1], "vtmux (left) vs tmux 3.8 (right)");
}

/// D33: a pane drawn with an image keeps tmux's cursor for a wrap
/// pending, on the border right of the pane (`s->cx` is the width,
/// server-client.c `server_client_reset_state`), as without graphics.
#[test]
fn a_pending_wrap_beside_an_image_puts_the_cursor_on_the_border() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), true);
    w.cli(&["set", "-s", "vtmux-graphics", "on"]);
    w.cli(&["select-window", "-t", "a:0"]);
    w.cli(&["split-window", "-h", "-d", "-t", "a:0", "cat", "-"]);
    let out = w.cli(&["display", "-p", "-t", "a:0.0", "#{pane_width}"]);
    let width: u16 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    a.wait(|a| status_row(a).contains("0:w*"));
    let mut bytes = b"\x1b[H\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\\x1b[3;1H".to_vec();
    bytes.extend(std::iter::repeat_n(b'x', usize::from(width)));
    notify_emit(&w, &a, 0, &bytes);
    a.wait(|a| a.screen().cursor() == (width, 2));
}

/// D33, as README says: images are drawn for Ghostty clients only. Two
/// clients whose terminal has RGB and underline colours, one identifying
/// as kitty and one as Ghostty: both get the text, only Ghostty the upload.
#[test]
fn graphics_are_drawn_for_a_ghostty_client_only() {
    for (version, drawn) in [("kitty(0.45.0)", false), ("ghostty 1.2.3", true)] {
        let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
        let program = "while read -r f; do cat \"$f\"; done";
        w.cli(&["new", "-d", "-s", "a", "-n", "w", "sh", "-c", program]);
        w.cli(&["set", "-g", "status-right", ""]);
        w.cli(&["set", "-g", "allow-passthrough", "all"]);
        w.cli(&["set", "-s", "terminal-features", "*:RGB:usstyle"]);
        w.cli(&["set", "-s", "vtmux-graphics", "on"]);
        let mut a = w.attach(&["attach", "-t", "a"]);
        a.wait(|a| status_row(a).contains("0:w*"));
        a.keys(format!("\x1bP>|{version}\x1b\\").as_bytes());
        common::wait("the termtype", || {
            String::from_utf8_lossy(&w.cli(&["lsc", "-F", "#{client_termtype}"]).stdout)
                .starts_with(&version[..4])
        });
        let got = notify_emit(&w, &a, 0, b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\TEXT");
        let upload = b"\x1b_Ga=t,";
        let uploaded = got.windows(upload.len()).any(|x| x == upload);
        assert_eq!(
            uploaded,
            drawn,
            "{version}: {:?}",
            String::from_utf8_lossy(&got)
        );
        a.wait(|a| pane_text(a).contains("TEXT"));
    }
}

/// D33 across a live upgrade: a Ghostty client gets vtmux's id range freed
/// then the upload at its first graphics frame, and again after
/// `vtmux-upgrade` (its re-exec attaches afresh). The grant comes over,
/// the image does not: the program's next image is drawn, uploaded anew.
#[test]
fn graphics_range_is_freed_and_uploaded_again_after_an_upgrade() {
    let (w, a) = notify_world(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")), true);
    w.cli(&["set", "-s", "vtmux-graphics", "on"]);
    w.cli(&["select-window", "-t", "a:0"]);
    a.wait(|a| status_row(a).contains("0:w*"));
    let image: &[u8] = b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\";
    let range = b"\x1b_Ga=d,d=R,x=3992977408,y=4009754623,q=2\x1b\\";
    let upload = b"\x1b_Ga=t,f=24,s=1,v=1,o=z,i=";
    let has = |got: &[u8], what: &[u8]| got.windows(what.len()).position(|x| x == what);
    let got = notify_emit(&w, &a, 0, image);
    let (r, u) = (has(&got, range), has(&got, upload));
    assert!(
        r.is_some() && u.is_some() && r < u,
        "{:?}",
        String::from_utf8_lossy(&got)
    );
    // Only the restored grant may admit the next image.
    let off = w.cli(&["set", "-s", "vtmux-graphics", "off"]);
    assert!(off.status.success(), "{off:?}");
    let before = a.bytes.lock().unwrap().len();
    let up = w.cli(&["vtmux-upgrade"]);
    assert!(up.status.success(), "{up:?}");
    a.wait(|a| status_row(a).contains("0:w*"));
    notify_emit(&w, &a, 1, image);
    let got = a.bytes.lock().unwrap()[before..].to_vec();
    let (r, u) = (has(&got, range), has(&got, upload));
    assert!(
        r.is_some() && u.is_some() && r < u,
        "after the upgrade: {:?}",
        String::from_utf8_lossy(&got)
    );
    // Still granted: the image was no title.
    let title = w.cli(&["display", "-p", "-t", "a:0", "#{pane_title}"]);
    assert!(
        !String::from_utf8_lossy(&title.stdout).starts_with("Ga="),
        "{title:?}"
    );
}

// ---------------------------------------------------------------------
// D34 (OSC 7501 program status) and D35 (OSC 7577 program resume), the
// options on. The options off are the oracle's `osc_7501_off` and
// `osc_7577_off`.
// ---------------------------------------------------------------------

/// The pane program of these tests: it writes each file named on a line
/// of its input (as [`notify_world`]'s), after an optional `prelude`.
fn osc_loop(prelude: &str) -> String {
    format!("{prelude}while read -r f; do cat \"$f\"; done")
}

/// `p` as one single-quoted shell word (a `TMPDIR` may hold spaces).
fn sh_quote(p: &std::path::Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
}

/// A shell prelude that publishes `$OSC7577_TOKEN` to `file` atomically
/// (a temp file, then `mv`), so a reader never sees a half-written one.
fn token_prelude(file: &std::path::Path) -> String {
    let tmp = file.with_extension("part");
    format!(
        "printf %s \"$OSC7577_TOKEN\" > {t} && mv {t} {f}; ",
        t = sh_quote(&tmp),
        f = sh_quote(file)
    )
}

/// A world for the D34 and D35 tests: session `a` whose window 0 (`w`,
/// pane `%0`) runs [`osc_loop`] and is not current (window 1 is), the
/// status line pinned; it writes its `OSC7577_TOKEN` to `tok-initial` in
/// the home dir. `extra` is the environment of the client that
/// starts the server.
fn osc_world(extra: &[(&str, &str)]) -> (World, Attached) {
    let w = World::new(PathBuf::from(env!("CARGO_BIN_EXE_vtmux")));
    let program = osc_loop(&token_prelude(&w.home.path().join("tok-initial")));
    let a = w.attach_env(
        &["new", "-s", "a", "-n", "w", "sh", "-c", &program],
        40,
        10,
        extra,
    );
    a.wait(|a| status_row(a).starts_with("[a]"));
    w.cli(&["set", "-g", "status-right", ""]);
    w.cli(&["set", "-g", "automatic-rename", "off"]);
    w.cli(&["neww", "-n", "other", "cat", "-"]);
    a.wait(|a| status_row(a).contains("1:other*"));
    (w, a)
}

fn out(w: &World, args: &[&str]) -> String {
    let o = w.cli(args);
    assert!(o.status.success(), "{args:?}: {o:?}");
    String::from_utf8_lossy(&o.stdout)
        .trim_end_matches('\n')
        .to_owned()
}

/// `format` of `pane`.
fn fmt(w: &World, pane: &str, format: &str) -> String {
    out(w, &["display", "-p", "-t", pane, format])
}

fn wait_fmt(w: &World, pane: &str, format: &str, want: &str) {
    let got = common::wait_for(
        &format!("{format} of {pane} to be {want:?}"),
        || fmt(w, pane, format),
        |g| g == want,
    );
    assert_eq!(got, want);
}

/// `pane` (a [`osc_loop`] pane) writes `bytes`, then sets its title to a
/// marker: once the title shows it, the server has handled every byte
/// before it.
fn osc_emit(w: &World, pane: &str, bytes: &[u8]) {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mark = format!("mark{n}");
    let mut payload = bytes.to_vec();
    payload.extend_from_slice(format!("\x1b]2;{mark}\x07").as_bytes());
    let file = w.home.path().join(format!("emit{n}"));
    std::fs::write(&file, payload).unwrap();
    out(
        w,
        &["send-keys", "-t", pane, "-l", &file.display().to_string()],
    );
    out(w, &["send-keys", "-t", pane, "Enter"]);
    wait_fmt(w, pane, "#{pane_title}", &mark);
}

fn b64(s: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::new();
    for c in s.as_bytes().chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            o.push(if i <= c.len() {
                char::from(T[((n >> shift) & 63) as usize])
            } else {
                '='
            });
        }
    }
    o
}

const SHA_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA_K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [
                t1.wrapping_add(t2),
                v[0],
                v[1],
                v[2],
                v[3].wrapping_add(t1),
                v[4],
                v[5],
                v[6],
            ];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().fold(String::new(), |mut o, x| {
        let _ = write!(o, "{x:08x}");
        o
    })
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// An OSC 7577 report of `prefix`, signed with `token` (SHA-256 of the
/// prefix, `:` and the token).
fn signed(prefix: &str, token: &str) -> Vec<u8> {
    let mac = sha256_hex(format!("{prefix}:{token}").as_bytes());
    format!("\x1b]7577;{prefix}:mac={mac}\x07").into_bytes()
}

fn argv_field(argv: &[&str]) -> String {
    argv.iter().map(|a| b64(a)).collect::<Vec<_>>().join(",")
}

/// A report that `argv` runs under `pid`, at `time`.
fn resume_prefix(pid: &str, time: u64, argv: &[&str]) -> String {
    format!("pid={pid}:time={time}:argv={}", argv_field(argv))
}

/// A D35 pane: a new background window `name` running [`osc_loop`] after
/// it wrote its `OSC7577_TOKEN` to a file. Its id, token (possibly empty)
/// and pid.
fn resume_pane(w: &World, name: &str) -> (String, String, String) {
    let file = w.home.path().join(format!("tok-{name}"));
    let program = osc_loop(&token_prelude(&file));
    let id = out(
        w,
        &[
            "neww",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-n",
            name,
            "sh",
            "-c",
            &program,
        ],
    );
    common::wait("the token file", || file.exists());
    let token = std::fs::read_to_string(&file).unwrap();
    let pid = fmt(w, &id, "#{pane_pid}");
    (id, token, pid)
}

const STATUS_FORMATS: &str = "#{pane_program_state}|#{pane_program_kind}|#{pane_program_progress}|#{pane_program_app}|#{pane_program_title}|#{pane_program_message}";

/// D34: a pane's `OSC 7501 ; ?` is answered (a pane that reads its own
/// input sees the reply), granted by the query alone.
#[test]
fn osc_7501_query_is_answered_when_on() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    let file = w.home.path().join("reply");
    let program = format!(
        "stty raw -echo; printf '\\033]7501;?\\007'; exec cat > {}",
        sh_quote(&file)
    );
    out(&w, &["neww", "-d", "-n", "q", "sh", "-c", &program]);
    let got = common::wait_for(
        "the reply",
        || std::fs::read(&file).unwrap_or_default(),
        |s| s.ends_with(b"\x07"),
    );
    assert!(got.starts_with(b"\x1b]7501;?:"), "{got:?}");
}

/// D34 rule 5: a query alone grants; the option off right after it
/// (before any report) leaves the pane's first report accepted.
#[test]
fn osc_7501_query_alone_grants_past_the_option_off() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    let go = w.home.path().join("go");
    let program = format!(
        "stty raw -echo; printf '\\033]7501;?\\007\\033]2;queried\\007'; \
         while [ ! -e {} ]; do sleep 0.1; done; \
         printf '\\033]7501;id=a:state=working\\007'; exec sleep 600",
        sh_quote(&go)
    );
    let id = out(
        &w,
        &["neww", "-d", "-P", "-F", "#{pane_id}", "sh", "-c", &program],
    );
    wait_fmt(&w, &id, "#{pane_title}", "queried");
    assert_eq!(fmt(&w, &id, "#{pane_program_state}"), "");
    w.cli(&["set", "-s", "vtmux-program-status", "off"]);
    std::fs::write(&go, "").unwrap();
    wait_fmt(&w, &id, "#{pane_program_state}", "working");
}

/// D34: reports fill the six formats, a child record inherits its
/// ancestor's `app`, the hook fires on a state change, and clearing the
/// parent removes the subtree.
#[test]
fn osc_7501_reports_fill_formats_hierarchy_and_hook() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    w.cli(&[
        "set-hook",
        "-g",
        "vtmux-pane-program-status",
        "set -agF @log '|#{pane_id}:#{pane_program_state}'",
    ]);
    // Parent: working, with an app. Child: blocked, no app.
    osc_emit(&w, "%0", b"\x1b]7501;id=job:state=working:app=builder\x07");
    assert_eq!(fmt(&w, "%0", STATUS_FORMATS), "working|none||builder||");
    assert_eq!(fmt(&w, "%0", "#{pane_program_app}"), "builder");
    osc_emit(
        &w,
        "%0",
        format!(
            "\x1b]7501;id=job/step:state=blocked:kind=permission:progress=40:title={}:msg={}\x07",
            b64("Title"),
            b64("Msg")
        )
        .as_bytes(),
    );
    assert_eq!(
        fmt(&w, "%0", STATUS_FORMATS),
        "blocked|permission|40|builder|Title|Msg"
    );
    common::wait("the hook", || {
        out(&w, &["show", "-gqv", "@log"]) == "|%0:working|%0:blocked"
    });
    // Clearing the parent takes the child with it.
    osc_emit(&w, "%0", b"\x1b]7501;id=job:state=clear\x07");
    assert_eq!(fmt(&w, "%0", STATUS_FORMATS), "|||||");
    common::wait("the hook", || {
        out(&w, &["show", "-gqv", "@log"]) == "|%0:working|%0:blocked|%0:"
    });
}

/// D34: RIS clears every record; `OSC 133;A` clears `working` but not
/// `done`; focus clears `done` and `error`.
#[test]
fn osc_7501_ris_prompt_and_focus_clear() {
    let (w, a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=working\x07\x1bc");
    assert_eq!(fmt(&w, "%0", STATUS_FORMATS), "|||||");
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=working\x07\x1b]133;A\x07");
    assert_eq!(fmt(&w, "%0", STATUS_FORMATS), "|||||");
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=done\x07\x1b]133;A\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state}"), "done");
    // The pane is in the background window: seen once it is focused.
    w.cli(&["select-window", "-t", "a:0"]);
    a.wait(|a| status_row(a).contains("0:w*"));
    wait_fmt(&w, "%0", "#{pane_program_state}", "");
    // Error likewise, now that the pane is in view: seen at once? No: the
    // gain is the edge, so leave and come back.
    w.cli(&["select-window", "-t", "a:1"]);
    a.wait(|a| status_row(a).contains("1:other*"));
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=error\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state}"), "error");
    w.cli(&["select-window", "-t", "a:0"]);
    wait_fmt(&w, "%0", "#{pane_program_state}", "");
}

/// D34 rule 5: the grant a first report made outlives the option going
/// off, and ends with a respawn.
#[test]
fn osc_7501_grant_outlives_the_option_and_a_respawn_ends_it() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=idle\x07");
    w.cli(&["set", "-s", "vtmux-program-status", "off"]);
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=working\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state}"), "working");
    out(&w, &["respawn-pane", "-k", "-t", "%0"]);
    wait_fmt(&w, "%0", "#{pane_program_state}", "");
    osc_emit(&w, "%0", b"\x1b]7501;id=a:state=working\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state}"), "");
}

/// D34 across a live upgrade: the records and the grant (the option off
/// by then) come over.
#[test]
fn osc_7501_records_and_grant_survive_an_upgrade() {
    let (w, a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    osc_emit(
        &w,
        "%0",
        format!("\x1b]7501;id=j:state=working:app=x:title={}\x07", b64("T")).as_bytes(),
    );
    w.cli(&["set", "-s", "vtmux-program-status", "off"]);
    let before = fmt(&w, "%0", STATUS_FORMATS);
    assert_eq!(before, "working|none||x|T|");
    let up = w.cli(&["vtmux-upgrade"]);
    assert!(up.status.success(), "{up:?}");
    a.wait(|a| status_row(a).contains("1:other*"));
    assert_eq!(fmt(&w, "%0", STATUS_FORMATS), before);
    // Still granted with the option off.
    osc_emit(&w, "%0", b"\x1b]7501;id=j:state=blocked\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state}"), "blocked");
}

/// D34 rollups: the window and session states take the highest priority
/// of their panes, `#{pane_program_state_time}` moves only with the state
/// (and survives an upgrade), `#{pane_program_id}` names the winner and
/// `#{pane_program_root_state}` the root alone. The status line of another
/// window redraws with no `refresh-client -S`.
#[test]
fn osc_7501_rollups_time_id_and_root_state() {
    let (w, a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    w.cli(&["set", "-g", "status-right", "S=#{session_program_state}"]);
    let roll = "#{window_program_state}|#{session_program_state}";
    assert_eq!(fmt(&w, "%0", roll), "|");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state_time}"), "");
    osc_emit(&w, "%0", b"\x1b]7501;state=idle\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_root_state}"), "idle");
    osc_emit(
        &w,
        "%0",
        b"\x1b]7501;id=build:state=working:progress=20\x07",
    );
    let t1 = fmt(&w, "%0", "#{pane_program_state_time}");
    assert!(t1.parse::<u64>().unwrap() > 1_000_000_000, "{t1}");
    assert_eq!(fmt(&w, "%0", "#{pane_program_id}"), "build");
    assert_eq!(fmt(&w, "%0", "#{pane_program_root_state}"), "idle");
    assert_eq!(fmt(&w, "%0", roll), "working|working");
    // The current window is the other one: its status line shows the
    // session's state at once.
    a.wait(|a| status_row(a).ends_with("S=working"));
    // Progress alone keeps the time.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    osc_emit(
        &w,
        "%0",
        b"\x1b]7501;id=build:state=working:progress=40\x07",
    );
    assert_eq!(fmt(&w, "%0", "#{pane_program_state_time}"), t1);
    // Another window's pane outranks it in the session, not in %0's window.
    let program = osc_loop(&token_prelude(&w.home.path().join("tok-third")));
    let third = out(
        &w,
        &["neww", "-d", "-P", "-F", "#{pane_id}", "sh", "-c", &program],
    );
    osc_emit(&w, &third, b"\x1b]7501;id=x:state=blocked\x07");
    assert_eq!(fmt(&w, "%0", roll), "working|blocked");
    assert_eq!(fmt(&w, &third, roll), "blocked|blocked");
    a.wait(|a| status_row(a).ends_with("S=blocked"));
    // A state change moves the time.
    osc_emit(&w, "%0", b"\x1b]7501;id=build:state=error\x07");
    let t2 = fmt(&w, "%0", "#{pane_program_state_time}");
    assert!(
        t2.parse::<u64>().unwrap() > t1.parse::<u64>().unwrap(),
        "{t2}"
    );
    // Upgrade: the time stays.
    w.cli(&["set", "-s", "vtmux-program-status", "off"]);
    let up = w.cli(&["vtmux-upgrade"]);
    assert!(up.status.success(), "{up:?}");
    a.wait(|a| status_row(a).ends_with("S=blocked"));
    assert_eq!(fmt(&w, "%0", "#{pane_program_state_time}"), t2);
    assert_eq!(fmt(&w, "%0", "#{pane_program_root_state}"), "idle");
    // Clearing every record empties the time and the rollups.
    osc_emit(&w, "%0", b"\x1b]7501;state=clear\x07");
    assert_eq!(fmt(&w, "%0", "#{pane_program_state_time}"), "");
    assert_eq!(fmt(&w, "%0", "#{pane_program_id}"), "");
    assert_eq!(fmt(&w, "%0", roll), "|blocked");
}

/// D34 rollups: killing a `blocked` pane in a window that is not current
/// redraws `#{session_program_state}` at once; the time format never reads
/// the environment; a same-state winner `id` change is no redraw bug.
#[test]
fn osc_7501_pane_removal_redraws_and_time_ignores_environment() {
    let (w, a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-status", "on"]);
    w.cli(&["set", "-g", "status-right", "S=#{session_program_state}"]);
    w.cli(&["set", "-g", "status-interval", "0"]);
    w.cli(&["set-environment", "-g", "pane_program_state_time", "leak"]);
    assert_eq!(fmt(&w, "%0", "#{pane_program_state_time}"), "");
    let program = osc_loop(&token_prelude(&w.home.path().join("tok-split")));
    let split = out(
        &w,
        &[
            "splitw",
            "-d",
            "-t",
            "%0",
            "-P",
            "-F",
            "#{pane_id}",
            "sh",
            "-c",
            &program,
        ],
    );
    osc_emit(&w, &split, b"\x1b]7501;id=x:state=blocked\x07");
    a.wait(|a| status_row(a).ends_with("S=blocked"));
    w.cli(&["kill-pane", "-t", &split]);
    // Well under any timer redraw.
    a.wait_for(Duration::from_secs(2), |a| status_row(a).ends_with("S="));
}

/// D35: an inherited `OSC7577_TOKEN` never reaches a pane (server,
/// global environment and `new-window -e` alike), and no token is minted
/// while the option is off.
#[test]
fn osc_7577_strips_the_outer_token_with_the_option_off() {
    let (w, _a) = osc_world(&[("OSC7577_TOKEN", "outer-client")]);
    // The initial pane, before the global environment changes.
    let initial = w.home.path().join("tok-initial");
    common::wait("the initial token file", || initial.exists());
    assert_eq!(std::fs::read_to_string(&initial).unwrap(), "");
    w.cli(&["set-environment", "-g", "OSC7577_TOKEN", "outer-global"]);
    let (_, token, _) = resume_pane(&w, "t1");
    assert_eq!(token, "");
    let file = w.home.path().join("tok-e");
    let program = format!("{}exec cat -", token_prelude(&file));
    out(
        &w,
        &[
            "neww",
            "-d",
            "-e",
            "OSC7577_TOKEN=outer-e",
            "sh",
            "-c",
            &program,
        ],
    );
    common::wait("the file", || file.exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
    // The first pane's own environment too.
    let (_, token, _) = resume_pane(&w, "t2");
    assert_eq!(token, "");
}

/// D35: with the option on every pane spawned gets its own token (32
/// characters of `[A-Za-z0-9_-]`, never the inherited one), a respawn
/// a new one; a pane already running gets none, and the option going off
/// takes none back.
#[test]
fn osc_7577_mints_unique_tokens_on_spawn_and_respawn() {
    let (w, _a) = osc_world(&[("OSC7577_TOKEN", "outer-client")]);
    let (_, before, _) = resume_pane(&w, "early");
    assert_eq!(before, "");
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    let (p1, t1, _) = resume_pane(&w, "p1");
    let (_, t2, _) = resume_pane(&w, "p2");
    for t in [&t1, &t2] {
        assert_eq!(t.len(), 32, "{t}");
        assert!(
            t.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "{t}"
        );
        assert_ne!(t, "outer-client");
    }
    assert_ne!(t1, t2);
    // Respawn: a fresh token.
    let file = w.home.path().join("tok-p1");
    std::fs::remove_file(&file).unwrap();
    out(&w, &["respawn-pane", "-k", "-t", &p1]);
    common::wait("the new token", || file.exists());
    let t3 = std::fs::read_to_string(&file).unwrap();
    assert_eq!(t3.len(), 32);
    assert_ne!(t3, t1);
    // Option off: no token for a new pane.
    w.cli(&["set", "-s", "vtmux-program-resume", "off"]);
    let (_, t4, _) = resume_pane(&w, "p3");
    assert_eq!(t4, "");
}

/// D35: real signed reports from a pane's own process fill the formats
/// and fire the hook; a bad MAC, a stale time and an unknown pid are
/// ignored or rejected as the protocol says; `clear=1` removes the
/// record; RIS and the alternate screen do not.
#[test]
fn osc_7577_signed_reports_fill_formats_and_fire_the_hook() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    w.cli(&[
        "set-hook",
        "-g",
        "vtmux-pane-program-resume",
        "set -agF @log '|#{pane_resume_pid}'",
    ]);
    let (p, token, pid) = resume_pane(&w, "r");
    assert_eq!(token.len(), 32);
    let formats = "#{pane_resume_command}|#{pane_resume_cwd}|#{pane_resume_pid}";
    assert_eq!(fmt(&w, &p, formats), "||");
    let now = unix_now();
    let argv = ["nvim", "-S", "/tmp/my session.vim"];
    let mut good = resume_prefix(&pid, now, &argv);
    let _ = write!(good, ":cwd={}", b64("/tmp"));
    osc_emit(&w, &p, &signed(&good, &token));
    let want = format!("nvim -S '/tmp/my session.vim'|/tmp|{pid}");
    assert_eq!(fmt(&w, &p, formats), want);
    common::wait("the hook", || {
        out(&w, &["show", "-gqv", "@log"]) == format!("|{pid}")
    });
    // Bad MAC: one hex digit changed. Ignored, the record stays.
    let mut bad = signed(&resume_prefix(&pid, now + 1, &["vim"]), &token);
    let at = bad.len() - 2;
    bad[at] = if bad[at] == b'0' { b'1' } else { b'0' };
    osc_emit(&w, &p, &bad);
    assert_eq!(fmt(&w, &p, formats), want);
    // The wrong token: ignored too.
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now + 1, &["vim"]), "not-the-token"),
    );
    assert_eq!(fmt(&w, &p, formats), want);
    // Stale time (an hour old): ignored.
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now - 3600, &["vim"]), &token),
    );
    assert_eq!(fmt(&w, &p, formats), want);
    // RIS and the alternate screen leave it.
    osc_emit(&w, &p, b"\x1bc\x1b[?1049h\x1b[?1049l");
    assert_eq!(fmt(&w, &p, formats), want);
    // A newer report replaces it.
    osc_emit(
        &w,
        &p,
        &signed(
            &resume_prefix(&pid, now + 2, &["/usr/bin/vim", "a"]),
            &token,
        ),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "/usr/bin/vim a",);
    // Strict reject (relative argv[0] with a good MAC and time): the
    // owner's record goes.
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now + 3, &["./vim"]), &token),
    );
    assert_eq!(fmt(&w, &p, formats), "||");
    // Report again, then clear=1.
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now + 4, &["nvim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
    osc_emit(
        &w,
        &p,
        &signed(&format!("pid={pid}:time={}:clear=1", now + 5), &token),
    );
    assert_eq!(fmt(&w, &p, formats), "||");
}

/// D35 rule 5: the token outlives the option going off, so the pane's
/// reports are still accepted; a respawn ends it.
#[test]
fn osc_7577_grant_outlives_the_option() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    let (p, token, pid) = resume_pane(&w, "g");
    w.cli(&["set", "-s", "vtmux-program-resume", "off"]);
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, unix_now(), &["nvim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
    // A respawn with the option off: no token, so nothing is accepted,
    // not even the old token signed with the new pane's own pid.
    out(&w, &["respawn-pane", "-k", "-t", &p]);
    wait_fmt(&w, &p, "#{pane_resume_command}", "");
    let new_pid = common::wait_for("the new pid", || fmt(&w, &p, "#{pane_pid}"), |n| *n != pid);
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&new_pid, unix_now(), &["nvim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "");
}

/// D35: a respawn with the option on mints a new token; the old one,
/// signed with the new pane's pid, is ignored and the new one accepted.
#[test]
fn osc_7577_old_token_is_dead_after_a_respawn() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    let (p, old, pid) = resume_pane(&w, "o");
    let file = w.home.path().join("tok-o");
    std::fs::remove_file(&file).unwrap();
    out(&w, &["respawn-pane", "-k", "-t", &p]);
    common::wait("the new token", || file.exists());
    let new = std::fs::read_to_string(&file).unwrap();
    assert_ne!(new, old);
    let new_pid = common::wait_for("the new pid", || fmt(&w, &p, "#{pane_pid}"), |n| *n != pid);
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&new_pid, unix_now(), &["nvim"]), &old),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "");
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&new_pid, unix_now(), &["nvim"]), &new),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
}

/// D35: the 60 s window holds on its own, whatever the pid's last time:
/// a first report an hour ahead or an hour behind is ignored.
#[test]
fn osc_7577_time_window_is_enforced_independently() {
    let (w, _a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    let (p, token, pid) = resume_pane(&w, "tw");
    let now = unix_now();
    for time in [now + 3600, now - 3600] {
        osc_emit(
            &w,
            &p,
            &signed(&resume_prefix(&pid, time, &["nvim"]), &token),
        );
        assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "", "time {time}");
    }
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, unix_now(), &["nvim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
}

/// D35 across a live upgrade: the token and the records come over, and a
/// new report is verified with the same token.
#[test]
fn osc_7577_token_and_records_survive_an_upgrade() {
    let (w, a) = osc_world(&[]);
    w.cli(&["set", "-s", "vtmux-program-resume", "on"]);
    let (p, token, pid) = resume_pane(&w, "u");
    let now = unix_now();
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now, &["nvim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
    w.cli(&["set", "-s", "vtmux-program-resume", "off"]);
    let up = w.cli(&["vtmux-upgrade"]);
    assert!(up.status.success(), "{up:?}");
    a.wait(|a| status_row(a).contains("1:other*"));
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
    assert_eq!(fmt(&w, &p, "#{pane_resume_pid}"), pid);
    // The same token still verifies; an older time than the last one
    // accepted does not (last_times came over).
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now - 10, &["stale"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "nvim");
    osc_emit(
        &w,
        &p,
        &signed(&resume_prefix(&pid, now + 1, &["vim"]), &token),
    );
    assert_eq!(fmt(&w, &p, "#{pane_resume_command}"), "vim");
}
