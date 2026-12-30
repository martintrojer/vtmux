//! A rich model built through commands, snapshotted, encoded, decoded and
//! rebuilt into a fresh server: every `list-*` and `show-*` output and a
//! dump of every format variable come out byte-identical (D27 decision
//! 13).

use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use vtmux_core::ids::PaneId;
use vtmux_core::protocol::{
    ClientFlags, ControlMode, Hello, PROTOCOL_VERSION, ServerMsg, TtyInfo, decode,
};
use vtmux_snapshot as snap;

use super::super::{Client, ClientId, Server, ServerConfig};

/// A temp directory per test thread. Under `/tmp`, not `$TMPDIR`: a socket
/// in it must fit `sun_path` (104 bytes on macOS, where `$TMPDIR` is
/// `/var/folders/...`).
pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    let thread = format!("{:?}", std::thread::current().id()).replace(['(', ')'], "");
    let dir = Path::new("/tmp").join(format!("vtmux-snap-{tag}-{}-{thread}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The test directories do not move with `$TMPDIR`, so a socket in one
/// has a short path whatever it is.
#[test]
fn test_directories_are_under_tmp() {
    let dir = temp_dir("under-tmp");
    assert!(dir.starts_with("/tmp"), "{}", dir.display());
    let (_l, socket) = listener(&dir, "s");
    assert!(socket.as_os_str().len() < 104, "{}", socket.display());
    let _ = std::fs::remove_dir_all(&dir);
}

pub(crate) fn listener(dir: &Path, name: &str) -> (std::os::unix::net::UnixListener, PathBuf) {
    let socket = dir.join(name);
    let _ = std::fs::remove_file(&socket);
    (
        std::os::unix::net::UnixListener::bind(&socket).unwrap(),
        socket,
    )
}

pub(crate) fn hello(
    words: &[&str],
    dir: &Path,
    tty: Option<TtyInfo>,
    control: ControlMode,
) -> Hello {
    Hello {
        version: PROTOCOL_VERSION,
        invocation: vtmux_core::socket::Invocation::Vtmux,
        pid: 4242,
        argv: words.iter().map(|w| w.as_bytes().to_vec()).collect(),
        cwd: dir.to_path_buf(),
        env: vec![("TERM".into(), "xterm-256color".into())],
        tty,
        flags: ClientFlags {
            control,
            utf8: true,
            no_start: false,
        },
        ext: vtmux_core::protocol::HelloExt::default(),
    }
}

/// A client connected through a socket pair, its hello handled; the peer
/// end of its socket.
pub(crate) fn connect(server: &mut Server, h: Hello) -> (ClientId, mio::net::UnixStream) {
    let (ours, peer) = mio::net::UnixStream::pair().unwrap();
    let id = ClientId(server.next_client);
    server.next_client += 1;
    let activity = server.model.touch();
    server.clients.insert(id, Client::new(ours, activity));
    server.on_hello(id, h);
    (id, peer)
}

/// Every message the server has written to `peer`. A socket pair's buffer
/// is small on macOS, so the server's queue is flushed between reads until
/// both are empty.
pub(crate) fn messages(
    server: &mut Server,
    id: ClientId,
    peer: &mut mio::net::UnixStream,
) -> Vec<ServerMsg> {
    let mut wire = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let before = wire.len();
        while let Ok(n @ 1..) = peer.read(&mut buf) {
            wire.extend_from_slice(&buf[..n]);
        }
        server.flush_client(id);
        while let Ok(n @ 1..) = peer.read(&mut buf) {
            wire.extend_from_slice(&buf[..n]);
        }
        if wire.len() == before {
            break;
        }
    }
    let mut out = Vec::new();
    let mut at = 0;
    while at < wire.len() {
        let (msg, len) = decode::<ServerMsg>(&wire[at..]).unwrap();
        out.push(msg);
        at += len;
    }
    out
}

/// Run one command as a command client: its stdout, stderr and exit
/// code, as one text.
pub(crate) fn run(server: &mut Server, dir: &Path, words: &[&str]) -> String {
    let (id, mut peer) = connect(server, hello(words, dir, None, ControlMode::None));
    let pending = std::mem::take(&mut server.pending_exits);
    for (c, code) in pending {
        server.finish_client(c, code);
    }
    let mut out = String::new();
    let mut err = String::new();
    let mut code = None;
    for m in messages(server, id, &mut peer) {
        match m {
            ServerMsg::Stdout(b) => out.push_str(&String::from_utf8_lossy(&b)),
            ServerMsg::Stderr(b) => err.push_str(&String::from_utf8_lossy(&b)),
            ServerMsg::Exit { code: c, .. } => code = Some(c),
            _ => {}
        }
    }
    server.drop_client(id);
    format!(
        "$ {}\n{out}--stderr--\n{err}--exit {code:?}--\n",
        words.join(" ")
    )
}

/// Every format variable vtmux knows, as one `name=value` line each.
const VARIABLES: &[&str] = &[
    "session_name",
    "session_id",
    "session_windows",
    "last_window_index",
    "active_window_index",
    "session_stack",
    "session_created",
    "session_activity",
    "session_last_attached",
    "session_marked",
    "session_grouped",
    "session_group",
    "session_group_size",
    "session_group_list",
    "session_group_attached",
    "session_group_many_attached",
    "session_group_attached_list",
    "session_attached",
    "session_active",
    "session_many_attached",
    "session_attached_list",
    "session_alert",
    "session_alerts",
    "session_activity_flag",
    "session_bell_flag",
    "session_silence_flag",
    "session_path",
    "window_id",
    "window_index",
    "window_name",
    "window_activity",
    "window_marked_flag",
    "window_panes",
    "window_width",
    "window_height",
    "window_cell_width",
    "window_cell_height",
    "window_manual_width",
    "window_manual_height",
    "window_zoomed_flag",
    "window_modal_pane",
    "window_active",
    "window_last_flag",
    "window_start_flag",
    "window_end_flag",
    "window_flags",
    "window_raw_flags",
    "window_linked",
    "window_linked_sessions",
    "window_linked_sessions_list",
    "window_activity_flag",
    "window_bell_flag",
    "window_silence_flag",
    "window_layout",
    "window_visible_layout",
    "window_stack_index",
    "window_active_sessions",
    "window_active_sessions_list",
    "window_active_clients",
    "window_active_clients_list",
    "pane_id",
    "pane_index",
    "pane_pid",
    "pane_width",
    "pane_unzoomed_width",
    "pane_unzoomed_height",
    "pane_height",
    "pane_left",
    "pane_x",
    "pane_top",
    "pane_y",
    "pane_right",
    "pane_bottom",
    "pane_at_left",
    "pane_at_right",
    "pane_at_top",
    "pane_at_bottom",
    "pane_title",
    "pane_fg",
    "pane_bg",
    "pane_active",
    "pane_last",
    "pane_flags",
    "pane_floating_flag",
    "pane_modal_flag",
    "pane_z",
    "pane_zoomed_flag",
    "pane_input_off",
    "pane_synchronized",
    "pane_marked",
    "pane_marked_set",
    "pane_pipe",
    "pane_pipe_pid",
    "pane_unseen_changes",
    "pane_dead",
    "pane_dead_status",
    "pane_dead_signal",
    "pane_dead_time",
    "pane_output_generation",
    "pane_last_output_time",
    "pane_last_prompt_time",
    "pane_command_start_time",
    "pane_command_end_time",
    "pane_command_running",
    "pane_command_duration",
    "pane_command_status",
    "pane_start_command",
    "pane_start_command_list",
    "pane_start_path",
    "pane_tty",
    "pane_current_command",
    "pane_current_path",
    "cursor_x",
    "cursor_y",
    "cursor_character",
    "alternate_on",
    "alternate_saved_x",
    "alternate_saved_y",
    "synchronized_output_flag",
    "mouse_any_flag",
    "mouse_standard_flag",
    "mouse_button_flag",
    "mouse_all_flag",
    "mouse_sgr_flag",
    "mouse_utf8_flag",
    "pane_key_mode",
    "history_size",
    "history_limit",
    "pane_in_mode",
    "pane_mode",
    "pane_search_string",
    "scroll_position",
    "copy_position",
    "copy_position_limit",
    "copy_line_numbers",
    "copy_cursor_x",
    "copy_cursor_y",
    "top_line_time",
    "copy_cursor_line",
    "copy_cursor_word",
    "selection_mode",
    "rectangle_toggle",
    "selection_active",
    "selection_present",
    "selection_start_x",
    "selection_start_y",
    "selection_end_x",
    "selection_end_y",
    "search_present",
    "search_timed_out",
    "search_count",
    "search_count_partial",
    "search_match",
    "refresh_active",
    "copy_cursor_hyperlink",
    "socket_path",
    "pid",
    "start_time",
    "uid",
    "user",
    "version",
    "config_files",
    "host",
    "host_short",
    "buffer_name",
    "buffer_sample",
    "buffer_full",
    "buffer_size",
    "buffer_created",
    "@user",
    "@pane-opt",
    "status-right",
    "history-limit",
    "mode-keys",
];

const CLIENT_VARIABLES: &[&str] = &[
    "client_name",
    "client_termfeatures",
    "client_colours",
    "client_theme",
    "client_session",
    "client_last_session",
    "client_width",
    "client_height",
    "client_cell_width",
    "client_cell_height",
    "client_termname",
    "client_termtype",
    "client_tty",
    "client_flags",
    "client_control_mode",
    "client_readonly",
    "client_utf8",
    "client_pid",
    "client_key_table",
    "client_prefix",
    "client_discarded",
    "client_written",
    "client_activity",
    "client_created",
    "client_uid",
    "client_user",
];

fn dump(vars: &[&str]) -> String {
    vars.iter()
        .map(|v| format!("{v}=#{{{v}}}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The commands whose output must not change across the snapshot.
fn observations(dir: &Path) -> Vec<Vec<String>> {
    let all = dump(VARIABLES);
    let clients = dump(CLIENT_VARIABLES);
    let mut out: Vec<Vec<String>> = [
        vec!["list-sessions"],
        vec!["list-windows", "-a"],
        vec!["list-panes", "-a"],
        vec!["list-clients"],
        vec!["list-buffers"],
        vec!["list-keys"],
        vec!["list-keys", "-N"],
        vec!["list-keys", "-T", "custom"],
        vec!["show-options", "-g"],
        vec!["show-options", "-s"],
        vec!["show-options", "-gw"],
        vec!["show-options", "-gH"],
        vec!["show-options", "-t", "main"],
        vec!["show-options", "-w", "-t", "main:0"],
        vec!["show-options", "-p", "-t", "%0"],
        vec!["show-options", "-A", "-p", "-t", "%1"],
        vec!["show-hooks", "-g"],
        vec!["show-hooks", "-t", "main"],
        vec!["show-environment", "-g"],
        vec!["show-environment", "-gh"],
        vec!["show-environment", "-t", "main"],
        vec!["show-environment", "-h", "-t", "main"],
        vec!["show-messages"],
        vec!["show-buffer", "-b", "named"],
        vec!["show-prompt-history"],
        vec!["server-access", "-l"],
        vec!["capture-pane", "-p", "-M", "-t", "%0"],
        vec!["capture-pane", "-p", "-e", "-M", "-S", "-", "-t", "%0"],
    ]
    .iter()
    .map(|w| w.iter().map(|s| (*s).to_owned()).collect())
    .collect();
    // Every pane's screen and history as its program left it (copy mode's
    // frozen grid aside): escapes, joined wraps, trailing spaces.
    for p in ["%0", "%1", "%2", "%3", "%6"] {
        for flags in [
            &["-e", "-S", "-"][..],
            &["-J", "-N", "-S", "-"],
            &["-a", "-q"],
        ] {
            let mut w = vec!["capture-pane".to_owned(), "-p".to_owned()];
            w.extend(flags.iter().map(|f| (*f).to_owned()));
            w.extend(["-t".to_owned(), p.to_owned()]);
            out.push(w);
        }
    }
    let _ = dir;
    for f in [
        vec!["list-sessions", "-F", &all],
        vec!["list-windows", "-a", "-F", &all],
        vec!["list-panes", "-a", "-F", &all],
        vec!["list-clients", "-F", &clients],
        vec!["list-clients", "-F", &all],
        vec!["list-buffers", "-F", &all],
        vec!["display-message", "-p", "-t", "main:0.0", &all],
        vec![
            "display-message",
            "-p",
            "#{S:#{session_name}/#{W:#{window_index}#{window_flags}:#{P:#{pane_id}#{?pane_active,*,},} }|}",
        ],
        vec![
            "display-message",
            "-p",
            "#{L:#{client_name} #{client_session},}",
        ],
    ] {
        out.push(f.iter().map(|s| (*s).to_owned()).collect());
    }
    out
}

/// The observations of `server`. The message log's times of day are
/// replaced: the observing commands log themselves when they run, and the
/// two servers run them at different moments (the times of the messages
/// logged before the snapshot are compared with the snapshots).
fn observe(server: &mut Server, dir: &Path) -> String {
    observations(dir)
        .iter()
        .map(|w| {
            let words: Vec<&str> = w.iter().map(String::as_str).collect();
            let out = run(server, dir, &words);
            if words == ["show-messages"] {
                out.lines()
                    .map(|l| match l.as_bytes() {
                        [a, b, b':', c, d, b':', b' ', ..]
                            if [a, b, c, d].iter().all(|x| x.is_ascii_digit()) =>
                        {
                            format!("<TIME>{}\n", &l[5..])
                        }
                        _ => format!("{l}\n"),
                    })
                    .collect()
            } else {
                out
            }
        })
        .collect()
}

/// The snapshot without what legitimately differs between two servers:
/// descriptor numbers and the times left on timers (taken at different
/// instants).
fn normalised(mut s: snap::Snapshot) -> snap::Snapshot {
    s.descriptors.clear();
    for x in &mut s.sessions {
        x.lock_in_ms = x.lock_in_ms.map(|_| 0);
    }
    for c in &mut s.clients {
        c.table_ago_ms = 0;
        if let Some(m) = &mut c.status_message {
            m.timer_in_ms = m.timer_in_ms.map(|_| 0);
        }
        c.repeat_in_ms = c.repeat_in_ms.map(|_| 0);
        if let Some(q) = &mut c.queries {
            q.start_in_ms = q.start_in_ms.map(|_| 0);
            q.colours_in_ms = q.colours_in_ms.map(|_| 0);
            q.winsize_in_ms = q.winsize_in_ms.map(|_| 0);
        }
        if let Some(cs) = &mut c.control {
            cs.subs_due_ms = cs.subs_due_ms.map(|_| 0);
            for q in &mut cs.queued {
                q.age_ms = 0;
            }
        }
    }
    for m in &mut s.server.monitors {
        m.due_in_ms = m.due_in_ms.map(|_| 0);
    }
    for w in &mut s.windows {
        w.silence_in_ms = w.silence_in_ms.map(|_| 0);
    }
    for p in &mut s.panes {
        p.output_ago_ms = p.output_ago_ms.map(|_| 0);
        p.resize_in_ms = p.resize_in_ms.map(|_| 0);
        p.rename_ago_ms = p.rename_ago_ms.map(|_| 0);
        p.scrollbar_hide_in_ms = p.scrollbar_hide_in_ms.map(|_| 0);
        for m in &mut p.modes {
            if let snap::PaneMode::Copy(c) = m {
                c.refresh_in_ms = c.refresh_in_ms.map(|_| 0);
            }
        }
    }
    s
}

/// The bytes fed to each pane's terminal by hand (`cat -` prints only
/// what it is sent): screens with styles, links, wide characters, a
/// wrapped line, history, modes, a scroll region and a cursor away from
/// the end. Only the snapshot brings them to the rebuilt server.
const FED: &[(u32, &[u8])] = &[
    (0, b"hello world\r\nsecond \x1b[1;31mred\x1b[m line\r\n\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ \xe6\xbc\xa2\r\n"),
    (1, b"\x1b]8;;http://y\x1b\\L\x1b]8;;\x1b\\ink\r\n"),
    (2, b"pane two\r\n\x1b[?1h\x1b[?2004h\x1b[4l\x1b[2;5r\x1b[3;1H\x1b[38;5;200mstyled\x1b[m"),
    (3, b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9\r\n10\r\n11\r\n12\r\n13\r\n14\r\n15\r\n16\r\n17\r\n18\r\n19\r\n20\r\n21\r\n22\r\n23\r\n24\r\n25\r\n26\r\n27\r\n28\r\n29\r\n30\r\n31\r\n32\r\n33\r\n34\r\n35\r\n36\r\n37\r\n38\r\n39\r\n40\r\n\x1b[?1049h\x1b[5;5Halternate\x1b[6 q"),
    (6, b"a long line that wraps past the edge of a narrow pane\x1b[?25l"),
];

/// Fed to the popup's terminal by hand.
const POPUP_FED: &[u8] = b"in the \x1b[7mpopup\x1b[m\r\n";

pub(crate) fn ok(server: &mut Server, dir: &Path, words: &[&str]) {
    let out = run(server, dir, words);
    assert!(
        out.ends_with("--stderr--\n--exit Some(0)--\n"),
        "setup command failed: {out}"
    );
}

/// Build the rich model: sessions (one grouped, one linked window),
/// windows with splits, a zoom, a named layout and a floating pane,
/// options at every level, hooks, keys, aliases, buffers, environment, a
/// wait-for lock, the marked pane, copy and clock modes, an attached
/// terminal client and a control client with a subscription.
#[expect(clippy::too_many_lines, reason = "one command per line")]
fn build(server: &mut Server, dir: &Path) -> Vec<mio::net::UnixStream> {
    for words in [
        &[
            "new-session",
            "-d",
            "-s",
            "main",
            "-n",
            "w0",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ][..],
        &["set", "-g", "status-right", "x"],
        &["set", "-g", "@user", "user value"],
        &["set", "-g", "command-alias[10]", "ll=list-keys"],
        &["set", "-s", "escape-time", "7"],
        &["set", "-g", "history-limit", "1234"],
        &["set", "-g", "status-bg", "colour21"],
        &["set", "-g", "prefix2", "C-a"],
        &["set", "-g", "default-command", "cat -"],
        &["setw", "-g", "mode-keys", "vi"],
        &["set", "-t", "main", "status-left", "L"],
        &["set", "-t", "main", "status-position", "top"],
        &["set", "-ga", "update-environment", " FOO"],
        &["split-window", "-d", "-h", "-t", "main:0", "cat", "-"],
        &["split-window", "-d", "-v", "-t", "main:0.1", "cat", "-"],
        &["select-layout", "-t", "main:0", "tiled"],
        &["select-pane", "-t", "main:0.1"],
        &["select-pane", "-t", "main:0.2"],
        &["setw", "-t", "main:0", "automatic-rename", "off"],
        &["set", "-p", "-t", "%0", "@pane-opt", "pv"],
        &["set", "-p", "-t", "%1", "pane-border-style", "fg=red"],
        &["new-window", "-d", "-t", "main:3", "-n", "w3", "cat", "-"],
        &["new-window", "-d", "-t", "main:1", "-n", "w1", "cat", "-"],
        &["split-window", "-d", "-t", "main:1", "cat", "-"],
        &["resize-pane", "-Z", "-t", "main:1.0"],
        &[
            "new-pane", "-d", "-t", "main:3", "-x", "20", "-y", "6", "cat", "-",
        ],
        &["new-session", "-d", "-s", "grp", "-t", "main"],
        &["new-session", "-d", "-s", "other", "-n", "o0", "cat", "-"],
        &["link-window", "-s", "other:0", "-t", "main:7"],
        &["rename-window", "-t", "main:3", "renamed"],
        &["select-window", "-t", "main:3"],
        &["select-window", "-t", "main:1"],
        &["select-window", "-t", "main:0"],
        &["select-pane", "-m", "-t", "main:0.2"],
        &["set-hook", "-g", "after-new-window", "display -p hook"],
        &[
            "set-hook",
            "-t",
            "main",
            "after-select-pane",
            "set -g @selected yes",
        ],
        &["bind-key", "-T", "custom", "x", "display", "hi"],
        &["bind-key", "-r", "-N", "a note", "C-y", "select-pane", "-U"],
        &[
            "bind-key",
            "M-q",
            "if",
            "-F",
            "#{pane_active}",
            "{ display yes }",
            "{ display no }",
        ],
        &["unbind-key", "C-z"],
        &["set-buffer", "-b", "named", "named data"],
        &["set-buffer", "auto buffer"],
        &["set-buffer", "second auto"],
        &["set-environment", "-g", "FOO", "bar"],
        &["set-environment", "-gr", "GONE"],
        &["set-environment", "-t", "main", "-h", "HIDDEN", "1"],
        &["set-environment", "-t", "main", "SVAR", "sv"],
        &["wait-for", "-L", "chan"],
        &["wait-for", "-S", "signalled"],
        // Exits when the last end of its socket closes, with both servers.
        &["pipe-pane", "-t", "%2", "exec cat >/dev/null"],
    ] {
        ok(server, dir, words);
    }
    for &(p, bytes) in FED {
        let pane = server
            .model
            .panes
            .get_mut(&vtmux_core::ids::PaneId(p))
            .unwrap();
        pane.term.feed(bytes);
        // As `Server::pane_input` goes on: whoever pushed kitty flags owns
        // them.
        pane.note_kitty_grants();
        let _ = pane.term.take_events();
    }
    // What OSC 133 said of a finished command (a running one's duration
    // moves with the clock).
    let pane = server
        .model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(6))
        .unwrap();
    pane.output_generation = 5;
    pane.last_output_time = Some(1_790_000_099);
    pane.shell_commands = crate::model::ShellCommands {
        last_prompt: Some(1_790_000_100),
        started: Some(1_790_000_101),
        ended: Some(1_790_000_104),
        running: false,
        status: Some(7),
    };
    for words in [
        &["select-pane", "-T", "t0", "-t", "%0"][..],
        &["select-pane", "-T", "t1", "-t", "%1"],
        &["select-pane", "-T", "t2", "-t", "%2"],
        &["copy-mode", "-t", "%0"],
        &["send-keys", "-X", "-t", "%0", "history-top"],
        &["send-keys", "-X", "-t", "%0", "cursor-down"],
        &["send-keys", "-X", "-t", "%0", "begin-selection"],
        &["send-keys", "-X", "-t", "%0", "cursor-right"],
        &["send-keys", "-X", "-t", "%0", "cursor-right"],
        &["send-keys", "-X", "-t", "%0", "search-forward", "red"],
        &["copy-mode", "-t", "%1"],
        &["send-keys", "-X", "-t", "%1", "history-top"],
        &["send-keys", "-X", "-t", "%1", "start-of-line"],
        &["clock-mode", "-t", "%2"],
    ] {
        ok(server, dir, words);
    }
    // An attached terminal client and a control client.
    let tty = TtyInfo {
        name: "/dev/vtmux-test-tty".into(),
        term: "xterm-256color".into(),
        cols: 100,
        rows: 30,
        features: vec!["RGB".into()],
    };
    let (term, term_peer) = connect(
        server,
        hello(
            &["attach-session", "-t", "main"],
            dir,
            Some(tty),
            ControlMode::None,
        ),
    );
    server
        .on_client_input(
            term,
            b"\x1b[?62;22c\x1bP>|xterm(390)\x1b\\\x1b]11;rgb:1010/2020/3030\x1b\\\x1b[?997;2n",
        )
        .unwrap();
    // Read only when a terminal opens (tty-term.c:457, 619): not this
    // client's, before or after the snapshot.
    ok(
        server,
        dir,
        &["set", "-as", "terminal-features", "xterm*:sixel:hyperlinks"],
    );
    ok(
        server,
        dir,
        &[
            "display-message",
            "-c",
            "/dev/vtmux-test-tty",
            "-d",
            "600000",
            "on screen",
        ],
    );
    let (control, peer) = connect(
        server,
        hello(
            &["attach-session", "-t", "grp"],
            dir,
            None,
            ControlMode::Control,
        ),
    );
    server.control_stdin(control, b"refresh-client -B sub::#{session_name}\n");
    server.control_stdin(control, b"refresh-client -f no-output,pause-after=2\n");
    server.control_stdin(control, b"refresh-client -A %1:off\n");
    // Last: the command waits for the popup to close.
    server.control_stdin(
        control,
        b"display-popup -c /dev/vtmux-test-tty -w 30 -h 8 -T pop -b rounded cat -\n",
    );
    let popup = server
        .clients
        .values_mut()
        .find_map(|c| c.popup.as_mut())
        .unwrap();
    popup.term.feed(POPUP_FED);
    server.pending_exits.clear();
    // The clients' ends stay open while the servers live.
    vec![term_peer, peer]
}

fn dup(fd: impl AsFd) -> OwnedFd {
    fd.as_fd().try_clone_to_owned().unwrap()
}

/// The descriptor a live upgrade keeps for `role`, here duplicated from
/// `a`.
pub(crate) fn adopt(a: &Server, role: &snap::Role) -> Option<OwnedFd> {
    match role {
        snap::Role::Client(id) => a
            .clients
            .get(&ClientId(*id as usize))
            .map(|c| dup(&c.stream)),
        snap::Role::PanePty(p) => a
            .model
            .panes
            .get(&vtmux_core::ids::PaneId(*p))
            .and_then(|x| x.io.as_ref())
            .map(|io| dup(io.fd())),
        snap::Role::PipePane(p) => a
            .model
            .panes
            .get(&vtmux_core::ids::PaneId(*p))
            .and_then(|x| x.pipe.as_ref())
            .map(|pipe| dup(pipe.fd())),
        snap::Role::PopupPty(id) => a
            .clients
            .get(&ClientId(*id as usize))
            .and_then(|c| c.popup.as_ref()?.pty())
            .map(|io| dup(io.fd())),
        snap::Role::Listener(()) | snap::Role::Snapshot(()) => None,
    }
}

/// `a` snapshotted, encoded, decoded and rebuilt on a listener named
/// `name`, adopting `a`'s descriptors.
pub(crate) fn rebuild(a: &Server, dir: &Path, name: &str) -> Server {
    let taken = a.to_snapshot(snap::Meta::default()).unwrap();
    let decoded = snap::decode(&snap::encode(&taken)).unwrap();
    decoded.check().unwrap();
    let (l, _) = listener(dir, name);
    Server::from_snapshot(l, ServerConfig::default(), &decoded, &mut |r| adopt(a, r)).unwrap()
}

/// A fresh server on listener `a` in `dir`.
pub(crate) fn server(dir: &Path) -> Server {
    let (l, socket) = listener(dir, "a");
    Server::new(l, socket, ServerConfig::default()).unwrap()
}

/// An attached terminal client of `term` with `features`, on `session`.
pub(crate) fn attach(
    server: &mut Server,
    dir: &Path,
    session: &str,
    features: &[&str],
) -> (ClientId, mio::net::UnixStream) {
    let tty = TtyInfo {
        name: "/dev/vtmux-test-tty".into(),
        term: "xterm-256color".into(),
        cols: 80,
        rows: 24,
        features: features.iter().map(|f| (*f).to_owned()).collect(),
    };
    let out = connect(
        server,
        hello(
            &["attach-session", "-t", session],
            dir,
            Some(tty),
            ControlMode::None,
        ),
    );
    server.pending_exits.clear();
    out
}

#[test]
fn a_rebuilt_model_answers_every_listing_alike() {
    let dir = temp_dir("rich");
    let (l, socket) = listener(&dir, "a");
    let mut a = Server::new(l, socket, ServerConfig::default()).unwrap();
    let _peers = build(&mut a, &dir);

    let meta = snap::Meta {
        purpose: snap::Purpose::Upgrade,
        writer_version: "test".into(),
        ..snap::Meta::default()
    };
    let taken = a.to_snapshot(meta.clone()).unwrap();
    assert!(
        taken
            .descriptors
            .iter()
            .any(|d| matches!(d.role, snap::Role::PanePty(0)))
    );
    let bytes = snap::encode(&taken);
    let decoded = snap::decode(&bytes).unwrap();
    decoded.check().unwrap();
    assert_eq!(decoded, taken);

    assert!(
        taken
            .descriptors
            .iter()
            .any(|d| matches!(d.role, snap::Role::PipePane(2)))
    );
    // The descriptors a live upgrade keeps, here duplicated from `a`.
    let (l, _) = listener(&dir, "b");
    let mut b =
        Server::from_snapshot(l, ServerConfig::default(), &decoded, &mut |r| adopt(&a, r)).unwrap();

    // Everything the snapshot carries comes back.
    assert_eq!(
        normalised(b.to_snapshot(meta.clone()).unwrap()),
        normalised(a.to_snapshot(meta).unwrap())
    );
    assert_eq!(b.model.options, a.model.options);
    assert_eq!(b.key_bindings, a.key_bindings);
    let popup = |s: &Server| {
        s.clients.values().find_map(|c| c.popup.as_ref()).map(|p| {
            let opts = vtmux_vt::CaptureOpts {
                escapes: true,
                ..vtmux_vt::CaptureOpts::default()
            };
            let screen = vtmux_vt::capture(&p.term, opts);
            (p.title.clone(), p.sx, p.sy, p.pty().is_some(), screen)
        })
    };
    let shown = popup(&a).unwrap();
    assert_eq!(shown.0, "pop");
    assert_eq!((shown.1, shown.2, shown.3), (30, 8, true));
    assert!(
        shown.4.starts_with(b"in the \x1b[7mpopup\x1b[0m\n"),
        "{shown:?}"
    );
    assert_eq!(popup(&b), popup(&a));

    let before = observe(&mut a, &dir);
    let after = observe(&mut b, &dir);
    for (x, y) in before.split("$ ").zip(after.split("$ ")) {
        assert_eq!(x, y);
    }
    assert_eq!(before, after);
    // The model is rich: nothing failed, and the modes and clients are
    // there to see.
    for want in [
        "copy-mode",
        "clock-mode",
        "/dev/vtmux-test-tty",
        "client-4242",
        "grp",
        "named data",
        "ll=list-keys",
        "custom x",
        "HIDDEN=1",
        "hello world",
        "\x1b[38;5;200mstyled",
        "alternate_on=1",
        "\n40\n",
        "alternate",
        "a long line that wraps past the edge of a narrow pane",
        "copy_cursor_hyperlink=http://y",
        "client_termtype=",
    ] {
        assert!(before.contains(want), "{want} missing from {before}");
    }
    let a_pid = a.info.pid;
    assert_eq!(b.info.pid, a_pid);

    carry_on_alike(&mut a, &mut b, &dir);
    drop(b);
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The rebuilt terminals carry on as the old ones do: the scroll region,
/// insert mode, the pending wrap and leaving the alternate screen back to
/// its history.
fn carry_on_alike(old: &mut Server, new: &mut Server, dir: &Path) {
    let mut captures = Vec::new();
    for server in [old, new] {
        for (p, more) in [
            (2, &b"\r\nx\r\ny\r\nz\r\n\x1b[4hAB"[..]),
            (3, b"\x1b[?1049lback\r\n"),
            (6, b"!"),
        ] {
            let pane = server
                .model
                .panes
                .get_mut(&vtmux_core::ids::PaneId(p))
                .unwrap();
            pane.term.feed(more);
        }
        captures.push(
            ["%2", "%3", "%6"]
                .iter()
                .map(|p| {
                    run(
                        server,
                        dir,
                        &["capture-pane", "-p", "-e", "-S", "-", "-t", p],
                    )
                })
                .collect::<String>(),
        );
    }
    assert!(captures[0].contains("\n40\nback\n"), "{}", captures[0]);
    assert_eq!(captures[0], captures[1]);
}

/// Every default key binding and every command option survives the trip
/// through its printed form.
#[test]
fn printed_commands_parse_back_alike() {
    let keys = vtmux_core::keys::KeyBindings::with_defaults();
    for (name, t) in keys.tables() {
        for b in t.bindings() {
            let out = super::binding_out(b);
            let back = super::binding_in(&out).unwrap_or_else(|| panic!("{name} {out:?}"));
            assert_eq!(&back, b, "{name}");
        }
    }
    let store = vtmux_core::options::OptionsStore::new(&vtmux_core::options::Defaults::default());
    let parts = store.export();
    for (_, entries) in &parts.trees {
        assert_eq!(&super::options_in(&super::options_out(entries)), entries);
    }
}

/// A raw descriptor number is what the table records.
#[test]
fn descriptors_name_the_open_sockets_and_ptys() {
    let dir = temp_dir("fds");
    let (l, socket) = listener(&dir, "a");
    let mut a = Server::new(l, socket, ServerConfig::default()).unwrap();
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let s = a.to_snapshot(snap::Meta::default()).unwrap();
    let pty = a
        .model
        .panes
        .values()
        .next()
        .unwrap()
        .io
        .as_ref()
        .unwrap()
        .fd()
        .as_raw_fd();
    assert!(
        s.descriptors
            .iter()
            .any(|d| d.fd == pty && d.role == snap::Role::PanePty(0))
    );
    assert!(
        s.descriptors
            .iter()
            .any(|d| d.role == snap::Role::Listener(()))
    );
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The size of pane `p`'s PTY, as its program reads it (`TIOCGWINSZ`).
fn pty_size(server: &Server, p: u32) -> (u16, u16) {
    let pane = &server.model.panes[&vtmux_core::ids::PaneId(p)];
    let ws = rustix::termios::tcgetwinsize(pane.io.as_ref().unwrap().fd()).unwrap();
    (ws.ws_col, ws.ws_row)
}

/// Size changes the program hasn't been told yet are carried
/// (`wp->resize_queue`), so the rebuilt server still sends them
/// (`server_client_check_pane_resize`, server-client.c:1984-2041).
#[test]
fn queued_pane_sizes_reach_the_program_after_a_rebuild() {
    let dir = temp_dir("resize");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    ok(&mut a, &dir, &["split-window", "-h", "-t", "s", "cat", "-"]);
    let queued = |s: &Server| {
        s.model
            .panes
            .values()
            .map(|p| (p.id.0, p.resizes.clone()))
            .collect::<Vec<_>>()
    };
    assert!(
        queued(&a).iter().all(|(_, q)| !q.is_empty()),
        "{:?}",
        queued(&a)
    );
    // The first pane's program still thinks it has the whole window.
    assert_eq!(pty_size(&a, 0), (80, 24));

    let mut b = rebuild(&a, &dir, "b");
    assert_eq!(queued(&b), queued(&a));
    b.send_pane_resizes();
    for p in [0, 1] {
        let rect = b.model.panes[&vtmux_core::ids::PaneId(p)].rect;
        let want = (
            u16::try_from(rect.sx).unwrap(),
            u16::try_from(rect.sy).unwrap(),
        );
        assert_eq!(pty_size(&b, p), want, "%{p}");
    }
    assert_eq!(pty_size(&b, 0), (40, 24));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// What pane `p`'s terminal echoes back (its `cat -` reads in canonical
/// mode with echo on, so a report written to it comes back with ESC as
/// `^[`), until it holds `want` (at most 20 s).
fn echoed(server: &mut Server, p: u32, want: &str) -> String {
    let pane = server
        .model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(p))
        .unwrap();
    let io = pane.io.as_mut().unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let mut got = String::new();
    while !got.contains(want) {
        match io.read() {
            crate::pane_io::ReadResult::Data(d) => got.push_str(&String::from_utf8_lossy(&d)),
            crate::pane_io::ReadResult::WouldBlock => {
                assert!(Instant::now() < end, "no {want:?} in {got:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
            crate::pane_io::ReadResult::Closed => panic!("closed: {got:?}"),
        }
    }
    got
}

/// D31: a program's grant of mode 2048 is carried, and required
/// ([`snap::INBAND_RESIZE_FEATURE`]: a build that dropped it would leave
/// the program drawing at its old size), and a size queued when the
/// snapshot was taken is reported to it once the rebuilt server sends it
/// (spec D31, *Live upgrade*). Once the program lets the mode go, nothing
/// is required.
#[test]
fn a_mode_2048_grant_and_a_queued_report_survive_a_rebuild() {
    let dir = temp_dir("inband");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-inband-resize", "on"]);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?2048h", false);
    echoed(&mut a, 0, "^[[48;24;80;768;1280t");
    ok(&mut a, &dir, &["split-window", "-h", "-t", "s", "cat", "-"]);
    assert_eq!(pty_size(&a, 0), (80, 24), "the new size is still queued");
    let s = a
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            ..snap::Meta::default()
        })
        .unwrap();
    let granted: Vec<bool> = s
        .panes
        .iter()
        .map(|p| p.term.as_ref().unwrap().inband_resize)
        .collect();
    assert_eq!(granted, [true, false]);
    assert_eq!(s.meta.requires, [snap::INBAND_RESIZE_FEATURE]);
    let mut b = rebuild(&a, &dir, "b");
    assert!(
        b.model.panes[&vtmux_core::ids::PaneId(0)]
            .term
            .inband_resize_granted()
    );
    b.send_pane_resizes();
    assert_eq!(pty_size(&b, 0), (40, 24));
    echoed(&mut b, 0, "^[[48;24;40;768;640t");
    b.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?2048l", false);
    let s = b
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            ..snap::Meta::default()
        })
        .unwrap();
    assert!(
        s.panes
            .iter()
            .all(|p| !p.term.as_ref().unwrap().inband_resize)
    );
    assert_eq!(s.meta.requires, Vec::<String>::new());
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: a pane's OSC 7501 records and its grant cross a rebuild, the grant
/// outliving the option; a respawn then ends both.
#[test]
fn program_status_records_and_grant_survive_a_rebuild() {
    let dir = temp_dir("pstatus");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    ok(
        &mut a,
        &dir,
        &[
            "set-hook",
            "-g",
            "vtmux-pane-program-status",
            "set -g @fired yes",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    a.pane_input(
        p,
        b"\x1b]7501;state=blocked:kind=auth:progress=7:id=a:app=x:title=VGl0bGU\x07\
          \x1b]7501;state=done:id=b\x07",
        false,
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "off"]);
    let shown = run(
        &mut a,
        &dir,
        &[
            "display-message",
            "-p",
            "-t",
            "%0",
            "#{pane_program_state}/#{pane_program_app}/#{pane_program_progress}/#{pane_program_title}",
        ],
    );
    assert!(shown.contains("\nblocked/x/7/Title\n"), "{shown}");
    let shown = run(
        &mut a,
        &dir,
        &[
            "display-message",
            "-p",
            "-t",
            "%0",
            "#{window_program_state}/#{session_program_state}/#{pane_program_id}/#{pane_program_root_state}",
        ],
    );
    assert!(shown.contains("\nblocked/blocked/a/\n"), "{shown}");
    let fired = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(
        fired.contains("\nyes\n"),
        "the extension hook fired: {fired}"
    );
    let s = a
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            ..snap::Meta::default()
        })
        .unwrap();
    assert_eq!(s.panes[0].program_status.as_ref().unwrap().records.len(), 2);
    assert_eq!(s.meta.requires, Vec::<String>::new());
    let mut b = rebuild(&a, &dir, "b");
    let pane = &b.model.panes[&p];
    assert!(pane.term.program_status_granted());
    let sum = pane.program_status.summary().unwrap();
    assert_eq!(sum.state, vtmux_vt::ProgramState::Blocked);
    assert_eq!((sum.app.as_str(), sum.progress), ("x", Some(7)));
    assert_eq!(pane.program_status, a.model.panes[&p].program_status);
    assert!(pane.program_status.state_time().is_some());
    assert_eq!(
        pane.program_status.state_time(),
        s.panes[0].program_status.as_ref().unwrap().state_time
    );
    // The grant outlives the option: a report still lands.
    b.pane_input(p, b"\x1b]7501;state=working:id=c\x07", false);
    assert_eq!(b.model.panes[&p].program_status.records().count(), 3);
    ok(
        &mut b,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    let pane = &b.model.panes[&p];
    assert!(pane.program_status.is_empty() && !pane.term.program_status_granted());
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: the pane the server selects when the active one exits is focused
/// at once, so its `error` is seen without another command.
#[test]
fn an_automatically_selected_pane_acknowledges_error() {
    let dir = temp_dir("pstatus-auto");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    ok(
        &mut a,
        &dir,
        &["split-window", "-d", "-t", "s:0", "cat", "-"],
    );
    let (_client, _peer) = attach(&mut a, &dir, "s", &[]);
    let (p0, p1) = (vtmux_core::ids::PaneId(0), vtmux_core::ids::PaneId(1));
    a.pane_input(p1, b"\x1b]7501;state=error:id=a\x07", false);
    assert!(!a.model.panes[&p1].program_status.is_empty());
    a.destroy_pane(p0);
    a.drain_events();
    assert!(a.model.panes[&p1].program_status.is_empty());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: the window selected when the active one's last pane exits has its
/// pane focused at once with `focus-events` off too.
#[test]
fn a_replacement_window_acknowledges_error_with_focus_events_off() {
    let dir = temp_dir("pstatus-win");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    ok(&mut a, &dir, &["set", "-s", "focus-events", "off"]);
    ok(&mut a, &dir, &["new-window", "-d", "-t", "s:1", "cat", "-"]);
    let (_client, _peer) = attach(&mut a, &dir, "s", &[]);
    let (p0, p1) = (vtmux_core::ids::PaneId(0), vtmux_core::ids::PaneId(1));
    a.pane_input(p1, b"\x1b]7501;state=error:id=a\x07", false);
    assert!(!a.model.panes[&p1].program_status.is_empty());
    a.destroy_pane(p0);
    a.drain_events();
    assert!(a.model.panes[&p1].program_status.is_empty());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: a client that went away no longer focuses its pane, so the next
/// one to attach is a focus gain.
#[test]
fn a_dropped_client_loses_program_status_focus() {
    let dir = temp_dir("pstatus-drop");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let p = vtmux_core::ids::PaneId(0);
    assert!(a.model.panes[&p].program_status.focused);
    a.drop_client(client);
    assert!(!a.model.panes[&p].program_status.focused);
    a.pane_input(p, b"\x1b]7501;state=error:id=a\x07", false);
    assert!(!a.model.panes[&p].program_status.is_empty());
    let (_c2, _peer2) = attach(&mut a, &dir, "s", &[]);
    a.update_focus_all();
    assert!(a.model.panes[&p].program_status.is_empty());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: a terminal-less control client focuses nothing, so attaching one
/// does not acknowledge a pending `done`.
#[test]
fn a_control_client_does_not_acknowledge_program_status() {
    let dir = temp_dir("pstatus-ctl");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    let p = vtmux_core::ids::PaneId(0);
    a.pane_input(p, b"\x1b]7501;state=done:id=a\x07", false);
    let (_c, _peer) = connect(
        &mut a,
        hello(&["attach", "-t", "s"], &dir, None, ControlMode::Control),
    );
    a.update_focus_all();
    assert!(!a.model.panes[&p].program_status.focused);
    assert!(!a.model.panes[&p].program_status.is_empty());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: a pane focused before an upgrade is not focused afresh by it: its
/// `error` stays until a real focus gain.
#[test]
fn a_rebuild_invents_no_focus_gain() {
    let dir = temp_dir("pstatus-focus");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    let (_client, _peer) = attach(&mut a, &dir, "s", &[]);
    let p = vtmux_core::ids::PaneId(0);
    a.pane_input(p, b"\x1b]7501;state=error:id=a\x07", false);
    assert!(a.model.panes[&p].program_status.focused);
    let mut b = rebuild(&a, &dir, "b");
    assert!(b.model.panes[&p].program_status.focused);
    b.update_focus_all();
    assert_eq!(b.model.panes[&p].program_status.records().count(), 1);
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D34: a respawn fires the status hook for the change to empty.
#[test]
fn respawn_fires_the_program_status_hook() {
    let dir = temp_dir("pstatus-respawn");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    let p = vtmux_core::ids::PaneId(0);
    ok(
        &mut a,
        &dir,
        &[
            "set-hook",
            "-g",
            "vtmux-pane-program-status",
            "set -g @fired yes",
        ],
    );
    a.pane_input(p, b"\x1b]7501;state=done:id=a\x07", false);
    // The queued hook runs after the next command or two.
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    ok(&mut a, &dir, &["set", "-g", "@fired", "no"]);
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let pre = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(pre.contains("\nno\n"), "{pre}");
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    let fired = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(fired.contains("\nyes\n"), "{fired}");
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The kernel sends SIGWINCH for a size that differs in pixels alone
/// (`tty_do_resize` compares the whole `winsize`), so a program granted
/// mode 2048 is reported such a size too (a client terminal whose cells
/// changed size, say). (Before: only a change in cells was reported.)
#[test]
fn a_size_that_differs_in_pixels_alone_is_reported_to_a_mode_2048_program() {
    fn pane(a: &mut Server) -> &mut crate::model::Pane {
        a.model.panes.get_mut(&vtmux_core::ids::PaneId(0)).unwrap()
    }
    let dir = temp_dir("inband-pixels");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-inband-resize", "on"]);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?2048h", false);
    echoed(&mut a, 0, "^[[48;24;80;768;1280t");
    // The window is the same size in cells; its cells are half as big.
    pane(&mut a).resizes.push(((80, 24), (80, 24)));
    assert!(
        pane(&mut a).flush_resizes((8, 16)),
        "no report for a pixel change"
    );
    echoed(&mut a, 0, "^[[48;24;80;384;640t");
    // The same again is no change at all.
    pane(&mut a).resizes.push(((80, 24), (80, 24)));
    assert!(!pane(&mut a).flush_resizes((8, 16)));
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// `terminal-features` and `terminal-overrides` are read when a client's
/// terminal opens (`tty_term_create`, tty-term.c:457, 619), never applied
/// to a client already attached: the rebuilt client keeps the features it
/// opened with.
#[test]
fn a_client_keeps_the_terminal_features_it_opened_with() {
    let dir = temp_dir("features");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let _peer = attach(&mut a, &dir, "s", &[]);
    ok(
        &mut a,
        &dir,
        &["set", "-as", "terminal-features", "xterm*:sixel:hyperlinks"],
    );
    ok(
        &mut a,
        &dir,
        &["set", "-as", "terminal-overrides", "xterm*:Ss=\\E[%p1%d q"],
    );
    let list = ["list-clients", "-F", "#{client_termfeatures}"];
    let before = run(&mut a, &dir, &list);
    assert!(!before.contains("sixel"), "{before}");
    let mut b = rebuild(&a, &dir, "b");
    assert_eq!(run(&mut b, &dir, &list), before);
    let caps = |s: &Server| {
        let c = s.clients.values().find(|c| c.term.is_some()).unwrap();
        c.term.as_ref().unwrap().has_name("Ss")
    };
    assert_eq!(caps(&b), caps(&a));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// Where an attached client terminal's queries stand comes back as it was:
/// the start timer still due when it was (`tty_start_timer_callback`), so a
/// terminal that never answers DA still gets its redraw; answered queries
/// stay answered.
#[test]
fn a_clients_start_timer_runs_on() {
    let dir = temp_dir("queries");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let q = a.clients[&client].decoder.queries();
    assert!(q.until.is_some(), "{q:?}");
    let mut q2 = q;
    q2.da2 = true;
    a.clients.get_mut(&client).unwrap().decoder.set_queries(q2);
    let b = rebuild(&a, &dir, "b");
    let back = b.clients[&client].decoder.queries();
    assert!(back.da2 && !back.da, "{back:?}");
    let (was, now) = (q.until.unwrap(), back.until.unwrap());
    assert!(now + Duration::from_secs(1) > was && now <= was + Duration::from_secs(1));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A pending `TTY_WINSIZEQUERY` keeps its remaining timeout across a live
/// upgrade (`winsize_in_ms`), and an older snapshot with only `winsize: true`
/// falls back to a fresh `QUERY_TIMEOUT`.
#[test]
fn a_clients_winsize_query_keeps_its_remaining_timeout() {
    let dir = temp_dir("winsize-query");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let mut queries = a.clients[&client].decoder.queries();
    let expected = Instant::now() + Duration::from_secs(2);
    queries.winsize_until = Some(expected);
    a.clients
        .get_mut(&client)
        .unwrap()
        .decoder
        .set_queries(queries);

    let snap = a.to_snapshot(snap::Meta::default()).unwrap();
    let sq = snap.clients[0].queries.as_ref().expect("queries carried");
    assert!(sq.winsize);
    let rem = sq.winsize_in_ms.expect("winsize_in_ms carried");
    assert!(rem > 1000 && rem <= 2000, "unexpected remaining ms: {rem}");

    let rebuilt = rebuild(&a, &dir, "b");
    let back = rebuilt.clients[&client]
        .decoder
        .queries()
        .winsize_until
        .expect("winsize_until restored");
    assert!(
        back + Duration::from_secs(1) > expected && back <= expected + Duration::from_secs(1),
        "restored deadline drifted: expected ~{expected:?}, got {back:?}"
    );

    // Older snapshot with `winsize: true` and `winsize_in_ms: None` falls back
    // to a fresh `QUERY_TIMEOUT` (5 s).
    let mut legacy = snap;
    legacy.clients[0].queries.as_mut().unwrap().winsize_in_ms = None;
    let decoded = snap::decode(&snap::encode(&legacy)).unwrap();
    decoded.check().unwrap();
    let (sock_c, _) = listener(&dir, "c");
    let before = Instant::now();
    let legacy_srv = Server::from_snapshot(sock_c, ServerConfig::default(), &decoded, &mut |r| {
        adopt(&a, r)
    })
    .unwrap();
    let fallback = legacy_srv.clients[&client]
        .decoder
        .queries()
        .winsize_until
        .expect("legacy winsize restored");
    assert!(
        fallback >= before + Duration::from_secs(4) && fallback <= before + Duration::from_secs(6),
        "unexpected legacy fallback deadline: {fallback:?} vs {before:?}"
    );

    drop((a, rebuilt, legacy_srv));
    let _ = std::fs::remove_dir_all(dir);
}

/// A control client stays connected across an upgrade, so one of another
/// protocol version still reads the frozen frames only in the new image,
/// and is still of its version in the next one's snapshot; one of this
/// version reads every frame.
#[test]
fn a_control_client_keeps_its_protocol_version() {
    use vtmux_core::protocol::{FROZEN_SINCE, Speaks};
    assert_ne!(FROZEN_SINCE, PROTOCOL_VERSION);
    let dir = temp_dir("ctlversion");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let words = ["attach", "-t", "s"];
    let mut older = hello(&words, &dir, None, ControlMode::Control);
    older.version = FROZEN_SINCE;
    let (old_id, _old_peer) = connect(&mut a, older);
    let (new_id, _new_peer) = connect(&mut a, hello(&words, &dir, None, ControlMode::Control));
    assert_eq!(a.clients[&old_id].speaks, Speaks::Frozen);
    let b = rebuild(&a, &dir, "b");
    let c = rebuild(&b, &dir, "c");
    for s in [&b, &c] {
        assert_eq!(s.clients[&old_id].speaks, Speaks::Frozen);
        assert_eq!(s.clients[&new_id].speaks, Speaks::Full);
    }
    drop((a, b, c));
    let _ = std::fs::remove_dir_all(dir);
}

/// A frame the server had read only part of when the snapshot was taken
/// is completed by the bytes after it: the part read goes with the
/// client. Without it the rest decodes as a frame of its own (`frame too
/// large`) and the client is dropped.
#[test]
fn a_frame_read_in_part_is_finished_after_a_rebuild() {
    use std::io::Write as _;
    use vtmux_core::protocol::{ClientMsg, encode};
    let dir = temp_dir("inbuf");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (id, mut peer) = connect(
        &mut a,
        hello(&["attach", "-t", "s"], &dir, None, ControlMode::Control),
    );
    let _ = messages(&mut a, id, &mut peer);
    let frame = encode(&ClientMsg::Stdin(b"display-message -p carried\n".to_vec())).unwrap();
    peer.write_all(&frame[..7]).unwrap();
    a.client_readable(id);
    assert_eq!(a.clients[&id].inbuf, frame[..7]);
    let mut b = rebuild(&a, &dir, "b");
    peer.write_all(&frame[7..]).unwrap();
    b.client_readable(id);
    b.cmdq_process();
    let out: Vec<u8> = messages(&mut b, id, &mut peer)
        .into_iter()
        .filter_map(|m| match m {
            ServerMsg::Stdout(bytes) => Some(bytes),
            ServerMsg::Exit { .. } => panic!("the client was dropped: {m:?}"),
            _ => None,
        })
        .flatten()
        .collect();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("\ncarried\n%end "), "{out}");
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// Whether a client leaves its terminal raw across a live upgrade's
/// re-exec (its hello's `keeps_raw`) comes back with its record, as
/// whether it follows upgrades does: until it re-attaches and says so
/// again, the record agrees with the client. (Before: a rebuilt record
/// said it restores its terminal.)
#[test]
fn a_client_that_keeps_its_terminal_raw_is_kept_so() {
    let dir = temp_dir("keepsraw");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (raw, _raw_peer) = attach(&mut a, &dir, "s", &[]);
    let (cooked, _cooked_peer) = attach(&mut a, &dir, "s", &[]);
    let ext = |s: &Server, id| s.clients[&id].hello.as_ref().unwrap().ext.clone();
    a.clients
        .get_mut(&raw)
        .unwrap()
        .hello
        .as_mut()
        .unwrap()
        .ext
        .keeps_raw = true;
    assert!(!ext(&a, cooked).keeps_raw);
    let b = rebuild(&a, &dir, "b");
    let c = rebuild(&b, &dir, "c");
    for s in [&b, &c] {
        assert!(ext(s, raw).keeps_raw);
        assert!(!ext(s, cooked).keeps_raw);
    }
    drop((a, b, c));
    let _ = std::fs::remove_dir_all(dir);
}

/// The title an attached client's terminal shows from its output comes
/// back with the client.
#[test]
fn a_clients_terminal_title_is_kept() {
    let dir = temp_dir("ttitle");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let plain = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(plain.clients.iter().all(|c| c.terminal_title.is_none()));
    a.clients.get_mut(&client).unwrap().terminal_title = Some("INNER".into());
    let b = rebuild(&a, &dir, "b");
    assert_eq!(b.clients[&client].terminal_title.as_deref(), Some("INNER"));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A client's view panned by `refresh-client` (`c->pan_window`) comes
/// back with the client.
#[test]
fn a_clients_pan_is_kept() {
    let dir = temp_dir("pan");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let plain = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(plain.clients.iter().all(|c| c.pan.is_none()));
    let pan = crate::view::Pan {
        window: vtmux_core::ids::WindowId(0),
        ox: 3,
        oy: 4,
    };
    a.clients.get_mut(&client).unwrap().pan = Some(pan);
    let b = rebuild(&a, &dir, "b");
    assert_eq!(b.clients[&client].pan, Some(pan));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D-014: a window's cell size in pixels, and the one waiting with a
/// pending size, come back as they were; the panes' replies use it.
#[test]
fn a_windows_cell_pixels_are_kept() {
    let dir = temp_dir("cellpx");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let w = vtmux_core::ids::WindowId(0);
    let window = a.model.windows.get_mut(&w).unwrap();
    window.cell_pixels = (10, 20);
    window.pending_size = Some((70, 20));
    window.pending_pixels = (8, 16);
    let b = rebuild(&a, &dir, "b");
    let window = &b.model.windows[&w];
    assert_eq!(
        (window.cell_pixels, window.pending_pixels),
        ((10, 20), (8, 16))
    );
    assert_eq!(b.model.panes[&PaneId(0)].term.cell_pixels(), (10, 20));
    // A snapshot from a build before has none: tmux's default.
    let c = rebuild_with(&a, &dir, |s| s.windows[0].cell_pixels = (0, 0));
    assert_eq!(c.model.windows[&w].cell_pixels, (16, 32));
    drop((a, b, c));
    let _ = std::fs::remove_dir_all(dir);
}

/// A client's view comes back as it was, not worked out again: tmux works
/// it out only on some events, so it may lag what it follows.
#[test]
fn a_clients_view_is_kept() {
    let dir = temp_dir("view");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let view = crate::view::View {
        ox: 1,
        oy: 2,
        sx: 3,
        sy: 4,
        bigger: true,
    };
    a.clients.get_mut(&client).unwrap().view = view;
    let b = rebuild(&a, &dir, "b");
    assert_eq!(b.clients[&client].view, view);
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D33: a kitty graphics grant survives a live upgrade, required while its
/// program runs, with its owner; the images do not (the snapshot is
/// image-free): the program's next command is answered, its placements are
/// gone. A grant whose process group is gone ends on import.
#[test]
fn a_graphics_grant_survives_a_rebuild_and_its_images_do_not() {
    use crate::pane_kitty::fake;
    let dir = temp_dir("graphics");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["split-window", "-t", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-graphics", "on"]);
    let (p0, p1) = (vtmux_core::ids::PaneId(0), vtmux_core::ids::PaneId(1));
    let (alive, dead) = (fake::FAKE_BASE + 21, fake::FAKE_BASE + 22);
    fake::set_foreground(p0, alive);
    fake::set_foreground(p1, dead);
    let image = b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\";
    a.pane_input(p0, image, false);
    a.pane_input(p1, image, false);
    let s = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(s.meta.requires, [snap::GRAPHICS_GRANT_FEATURE]);
    assert_eq!(s.panes[0].graphics_owner_primary, Some(alive));
    assert!(s.panes[0].term.as_ref().unwrap().graphics_primary);
    fake::kill(dead);
    let mut b = rebuild(&a, &dir, "b");
    let pane = &b.model.panes[&p0];
    assert_eq!(pane.term.graphics_grants(), [true, false]);
    assert_eq!(pane.graphics.owner, [Some(alive), None]);
    assert_eq!(pane.term.graphics_storage(false).0, 0, "no images");
    assert_eq!(pane.term.graphics_placements(), []);
    assert_eq!(
        b.model.panes[&p1].term.graphics_grants(),
        [false; 2],
        "its group is gone"
    );
    assert!(b.model.graphics_used);
    // Still granted with the option off: the next image loads.
    ok(&mut b, &dir, &["set", "-s", "vtmux-graphics", "off"]);
    b.pane_input(p0, image, false);
    assert_eq!(b.model.panes[&p0].term.graphics_storage(false).0, 3);
    fake::clear();
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A downgrade to the build before works with an ordinary attached client
/// (decision 6 refuses a newer format, not a feature a fix adds): nothing
/// such a client produces, its terminal's answered queries and a title set
/// on it, is in `Meta::requires`, which an older binary refuses when it
/// names something it lacks. The build before this rule (54ad112) knew no
/// feature names at all. Only state an ordinary session doesn't produce
/// may be required: a shown auto-hide scrollbar, or history in Ghostty's
/// form onto a binary of the same patch stack.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one session with every ordinary piece of state set"
)]
fn an_ordinary_attached_client_requires_no_feature() {
    let dir = temp_dir("ordinary");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-g", "set-titles", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    a.on_client_input(
        client,
        b"\x1b[?62;22c\x1b[>84;0;0c\x1bP>|xterm(390)\x1b\\\x1b]11;rgb:1010/2020/3030\x1b\\",
    )
    .unwrap();
    // A program's progress bar, shown and then hidden with its progress
    // left over, is state an ordinary session holds.
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b]9;4;3;\x1b\\", false);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b]9;4;1;50\x1b\\", false);
    let shown = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(
        shown.panes[0].term.as_ref().unwrap().progress_bar.progress,
        50
    );
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b]9;4;0\x1b\\", false);
    // A program that asks for in-band resize (D31) is ordinary too, and
    // so is the option turned on: a set while it was off is no grant
    // (a grant is required,
    // `a_mode_2048_grant_and_a_queued_report_survive_a_rebuild`).
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?2048h", false);
    ok(&mut a, &dir, &["set", "-s", "vtmux-inband-resize", "on"]);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?2048$p", false);
    // A link the client was drawn (OSC 8, `drawn_links`) is too.
    a.pane_input(
        vtmux_core::ids::PaneId(0),
        b"\x1b]8;;http://x\x1b\\L\x1b]8;;\x1b\\",
        false,
    );
    // Its program's output (`#{pane_last_output_time}`) is ordinary too.
    a.model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(0))
        .unwrap()
        .last_output_time = Some(1_790_000_099);
    // Kitty graphics (D33): a command while `vtmux-graphics` is off is a
    // title, and the option turned on grants nothing before the next one
    // (a grant is required,
    // `a_graphics_grant_survives_a_rebuild_and_its_images_do_not`).
    a.pane_input(
        vtmux_core::ids::PaneId(0),
        b"\x1b_Ga=q,i=1,s=1,v=1,f=24;AAAA\x1b\\",
        false,
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-graphics", "on"]);
    // A kitty keyboard grant (D29) with the process group that pushed it.
    ok(&mut a, &dir, &["set", "-s", "vtmux-kitty-keys", "on"]);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[>1u", false);
    assert!(
        a.to_snapshot(snap::Meta::default()).unwrap().panes[0]
            .kitty_owner_primary
            .is_some()
    );
    a.render_clients();
    let drawn = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(drawn.panes[0].term.as_ref().unwrap().drawn_links.len(), 1);
    // And the counter that numbers them (`Server::link_number`).
    let kept = drawn.panes[0].term.as_ref().unwrap().drawn_links[0].number;
    assert!(drawn.server.link_number > kept);
    // As a redraw does (server_client_set_title).
    let session = a.clients[&client].attached.unwrap();
    assert!(a.client_title(client, session).is_some());
    // A window whose pane started in a directory not named in UTF-8
    // (`cwd_bytes`).
    if let Some(bad) = non_utf8_dir(&dir) {
        ok(&mut a, &bad, &["new-window", "-d", "-t", "s", "cat", "-"]);
    }
    // A session made by an attaching client keeps its terminal's control
    // characters for its panes (`s->tio`).
    a.model
        .sessions
        .get_mut(&vtmux_core::ids::SessionId(0))
        .unwrap()
        .control_chars = Some(vec![3, 28, 127, 21]);
    // A window sized by a client whose terminal gave its cell size in
    // pixels (D-014).
    a.clients.get_mut(&client).unwrap().cell_pixels = (10, 20);
    // A client in the middle of a bracketed paste, with keys a waiting
    // upgrade gave back and an ESC held (`pasting`, `given_back_*`).
    {
        let c = a.clients.get_mut(&client).unwrap();
        c.pasting = true;
        c.given_back = crate::server::GivenBack {
            whole: 1,
            held: 1,
            since: Some(Instant::now()),
        };
    }
    ok(&mut a, &dir, &["set", "-g", "status", "off"]);
    a.check_window_resizes();
    assert_eq!(
        a.model.windows[&vtmux_core::ids::WindowId(0)].cell_pixels,
        (10, 20)
    );
    // A line erased with a background, then the window narrowed: the row
    // keeps its cells past the width (Ghostty patch 0046, `Row::past`).
    a.pane_input(
        vtmux_core::ids::PaneId(0),
        b"ab\x1b[41m\x1b[K\x1b[0m\r\n",
        false,
    );
    ok(&mut a, &dir, &["resize-window", "-t", "s:0", "-x", "60"]);
    let narrowed = a.to_snapshot(snap::Meta::default()).unwrap();
    let primary = &narrowed.panes[0].term.as_ref().unwrap().primary;
    assert!(
        primary.rows.iter().any(|r| r.past.len() == 20),
        "{:?}",
        primary
            .rows
            .iter()
            .map(|r| r.past.len())
            .collect::<Vec<_>>()
    );
    // An editor up over history: the primary history it hides is read in
    // place (Ghostty patch 0038), and only the visible rows are kept. The
    // rows form also carries the copy the build before shows there.
    a.pane_input(vtmux_core::ids::PaneId(0), &b"line\r\n".repeat(200), false);
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b[?1049hvim", false);
    // Keys its program has not read yet (`input_queued`).
    a.model
        .panes
        .get_mut(&PaneId(0))
        .unwrap()
        .io
        .as_mut()
        .unwrap()
        .queue(b"typed ahead");
    // A frame from the client read in part (`inbuf`).
    a.clients.get_mut(&client).unwrap().inbuf = vec![0x03, 0x00];
    // A client stopped by `suspend-client` (`stopped`).
    a.suspend_client(client);
    // A client that leaves its terminal raw across a re-exec
    // (`keeps_raw`), as every attached vtmux client does.
    a.clients
        .get_mut(&client)
        .unwrap()
        .hello
        .as_mut()
        .unwrap()
        .ext
        .keeps_raw = true;
    // A program's OSC 7501 status (D34) and its grant are ordinary too:
    // the field is ignorable.
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-status", "on"]);
    a.pane_input(
        vtmux_core::ids::PaneId(0),
        b"\x1b]7501;state=working:id=a\x07",
        false,
    );
    let s = a
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            ..snap::Meta::default()
        })
        .unwrap();
    assert_eq!(s.panes[0].input_queued, b"typed ahead");
    assert!(
        s.panes[0]
            .program_status
            .as_ref()
            .is_some_and(|p| p.granted && p.records.len() == 1)
    );
    // So is a program's OSC 7577 grant (D35): a pane spawned with the
    // option on has its token and records in the same ignorable way.
    assert!(s.panes[0].program_resume.is_none());
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(
        &mut a,
        &dir,
        &["split-window", "-d", "-t", "s:0", "cat", "-"],
    );
    let granted = a.model.panes.keys().copied().max().unwrap();
    let token = a.model.panes[&granted]
        .program_resume
        .as_ref()
        .unwrap()
        .token()
        .to_owned();
    let s = a
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            ..snap::Meta::default()
        })
        .unwrap();
    assert_eq!(s.meta.requires, Vec::<String>::new());
    let state = s
        .panes
        .iter()
        .find(|p| p.id == granted.0)
        .and_then(|p| p.program_resume.as_ref())
        .expect("the granted pane carries its token");
    assert_eq!(state.token, token);
    assert_eq!(s.panes[0].input_queued, b"typed ahead");
    assert_eq!(s.clients[0].inbuf, [0x03, 0x00]);
    assert!(s.clients[0].stopped);
    assert!(s.clients[0].keeps_raw);
    let [c] = &s.clients[..] else {
        panic!("{:?}", s.clients)
    };
    let q = c.queries.as_ref().expect("its queries are carried");
    assert!(q.da && q.da2 && q.xtversion, "{q:?}");
    assert!(c.terminal_title.is_some(), "set-titles set one");
    assert!(!s.panes[0].term.as_ref().unwrap().inband_resize);
    // The narrowed line, in history now, still keeps its cells.
    let history = &s.panes[0].term.as_ref().unwrap().primary.history;
    assert!(history.iter().any(|p| !p.past.is_empty()));
    let alt = s.panes[0].term.as_ref().unwrap().alt_entry.as_ref();
    assert!(alt.is_some_and(|alt| alt.has_saved && alt.history.is_empty()));
    assert_eq!(s.sessions[0].control_chars, Some(vec![3, 28, 127, 21]));
    assert_eq!(s.meta.requires, Vec::<String>::new());
    // A 3.8-beta3 image's restored pane (`restored_from`) and a respawned
    // one under its guard (`restart_from`), which its upgrade stream
    // carried: read, ignored, and never written again.
    let mut legacy = s.clone();
    let last = legacy.panes.len() - 1;
    legacy.panes[last].restored_from = Some(1_790_000_000);
    legacy.panes[0].restart_from = Some(1_790_000_000);
    legacy.server.persist_hold = snap::PERSIST_HOLD_ALWAYS;
    let back = snap::decode(&snap::encode(&legacy)).unwrap();
    assert_eq!(back.meta.requires, Vec::<String>::new());
    let (listening, _) = listener(&dir, "legacy");
    let read = Server::from_snapshot(listening, ServerConfig::default(), &back, &mut |r| {
        adopt(&a, r)
    })
    .unwrap()
    .to_snapshot(snap::Meta::default())
    .unwrap();
    assert!(
        read.panes
            .iter()
            .all(|p| p.restored_from.is_none() && p.restart_from.is_none())
    );
    assert_eq!(read.server.persist_hold, 0);
    let rows = a
        .to_snapshot_with(
            snap::Meta {
                purpose: snap::Purpose::Upgrade,
                ..snap::Meta::default()
            },
            crate::snapshot_term::Form::Rows,
        )
        .unwrap();
    let term = rows.panes[0].term.as_ref().unwrap();
    let alt = term.alt_entry.as_ref().expect("the editor's entry");
    let copied: u64 = alt.history.iter().map(|p| u64::from(p.rows)).sum();
    assert!(
        alt.has_history && copied == term.history.hsize && copied > 150,
        "{copied}"
    );
    assert_eq!(rows.meta.requires, Vec::<String>::new());
    // A scroll in an RGB background with no history, in a second pane (the
    // first keeps its history for the editor above): the new row is
    // EXTENDED, as tmux's grid_empty_line makes it, so no row lacks a line
    // flag its cells say (`snap::Row::lacks`, which libghostty-vt 1.0.1
    // builds wrote for it).
    ok(&mut a, &dir, &["set", "-g", "history-limit", "0"]);
    ok(&mut a, &dir, &["split-window", "-d", "-t", "s", "cat", "-"]);
    let second = *a.model.panes.keys().max().unwrap();
    a.pane_input(second, b"\x1b[48;2;9;8;7m\x1b[S\x1b[m", false);
    let scrolled = a.to_snapshot(snap::Meta::default()).unwrap();
    let rows = &scrolled
        .panes
        .last()
        .unwrap()
        .term
        .as_ref()
        .unwrap()
        .primary
        .rows;
    assert!(rows.iter().all(|r| !r.lacks.any()));
    assert_eq!(scrolled.meta.requires, Vec::<String>::new());
    let rebuilt = rebuild(&a, &dir, "b");
    assert_eq!(
        rebuilt.model.sessions[&vtmux_core::ids::SessionId(0)].control_chars,
        Some(vec![3, 28, 127, 21])
    );
    drop((a, rebuilt));
    let _ = std::fs::remove_dir_all(dir);
}

/// A 3.8-beta3 image's upgrade stream (live-upgrade spec, *Removal*):
/// a nonzero `persist_hold`, a pane its cold restore brought back and
/// still waiting (`restored_from`: dead, status unknown, no pty), and the
/// persistence options set beside user options. This build rebuilds the
/// pane as an ordinary dead pane, drops the options it no longer has from
/// every tree, keeps the `@` ones, and writes none of it again.
#[test]
fn a_beta3_streams_persistence_state_is_read_and_dropped() {
    let dir = temp_dir("beta3");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["split-window", "-d", "-t", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-g", "@keep", "1"]);
    ok(&mut a, &dir, &["set", "-t", "s", "@mine", "2"]);
    let mut s = a.to_snapshot(snap::Meta::default()).unwrap();
    s.server.persist_hold = snap::PERSIST_HOLD_WHILE_THERE;
    let entry = |name: &str, value: snap::OptionValue| snap::OptionEntry {
        name: name.into(),
        value,
    };
    let choice = |v: &str| snap::OptionValue::Single(snap::Value::Choice(v.into()));
    let globs = snap::OptionValue::Array(vec![snap::ArrayItem {
        key: snap::ArrayKey::Index(0),
        value: snap::Value::String("@murmur_*".into()),
    }]);
    s.server
        .server_options
        .push(entry("vtmux-persist", choice("full")));
    s.server
        .server_options
        .push(entry("vtmux-persist-respawn", choice("auto")));
    s.server
        .session_options
        .push(entry("vtmux-persist-drop", globs.clone()));
    s.sessions[0]
        .options
        .push(entry("vtmux-persist-drop", globs));
    let restored = s.panes.last_mut().unwrap();
    let id = restored.id;
    restored.restored_from = Some(1_790_000_000);
    restored.exited = true;
    restored.status = Some(snap::ExitStatus::default());
    restored.dead_time = Some(1_790_000_000);
    restored.pid = 0;
    restored.tty.clear();
    s.descriptors.retain(|d| d.role != snap::Role::PanePty(id));
    let decoded = snap::decode(&snap::encode(&s)).unwrap();
    decoded.check().unwrap();
    let (l, _) = listener(&dir, "b");
    let mut b = Server::from_snapshot(l, ServerConfig::default(), &decoded, &mut |r| {
        (*r != snap::Role::PanePty(id))
            .then(|| adopt(&a, r))
            .flatten()
    })
    .unwrap();

    let target = format!("%{id}");
    let dead = "#{pane_dead} [#{pane_dead_status}#{pane_dead_signal}]";
    assert!(
        run(&mut b, &dir, &["display", "-p", "-t", &target, dead]).contains("\n1 []\n"),
        "an ordinary dead pane, status unknown"
    );
    let mut shown = String::new();
    for words in [
        &["show", "-s"][..],
        &["show", "-g"],
        &["show", "-t", "s"],
        &["show", "-gv", "@keep"],
        &["show", "-t", "s", "-v", "@mine"],
    ] {
        shown.push_str(&run(&mut b, &dir, words));
    }
    assert!(!shown.contains("vtmux-persist"), "{shown}");
    assert!(
        shown.contains("\n1\n--stderr") && shown.contains("\n2\n--stderr"),
        "{shown}"
    );
    let again = b.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(again.server.persist_hold, 0);
    assert!(
        again
            .panes
            .iter()
            .all(|p| p.restored_from.is_none() && p.restart_from.is_none())
    );
    let names = again
        .server
        .server_options
        .iter()
        .chain(&again.server.session_options)
        .chain(again.sessions.iter().flat_map(|x| &x.options));
    assert!(
        names
            .into_iter()
            .all(|e| !e.name.starts_with("vtmux-persist"))
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A server with session `s` (pane %0, `cat -`) whose option
/// `vtmux-kitty-keys` is on, and the pane's foreground process group as
/// `foreground` says (a fake one, alive until killed).
fn kitty_server(dir: &Path, foreground: i32) -> Server {
    let mut a = server(dir);
    ok(&mut a, dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, dir, &["set", "-s", "vtmux-kitty-keys", "on"]);
    crate::pane_kitty::fake::set_foreground(PaneId(0), foreground);
    a
}

/// What a key sent to %0 is encoded with, and its stack as exported.
fn kitty_of(server: &mut Server) -> (u8, [u8; 8]) {
    let kitty = server.model.key_modes_now(PaneId(0)).unwrap().kitty;
    let state = server.model.panes[&PaneId(0)].term.export_state().unwrap();
    (kitty, state.primary.kitty_flags)
}

/// `a` rebuilt from its snapshot as `edit` leaves it.
fn rebuild_with(a: &Server, dir: &Path, edit: impl FnOnce(&mut snap::Snapshot)) -> Server {
    let mut taken = a.to_snapshot(snap::Meta::default()).unwrap();
    edit(&mut taken);
    let decoded = snap::decode(&snap::encode(&taken)).unwrap();
    decoded.check().unwrap();
    let (l, _) = listener(dir, "b");
    Server::from_snapshot(l, ServerConfig::default(), &decoded, &mut |r| adopt(a, r)).unwrap()
}

/// D29: the grant ends with the process group that pushed it. A program
/// killed without popping its flags leaves the shell encoded as kitty
/// (C-c as `CSI 99;5u`) until a `reset`; the group in the PTY's foreground
/// when the flags went non-zero is remembered, and the stack is emptied
/// once it has no process, before the next key is encoded and the next
/// output parsed. A running program keeps its grant, whatever the option
/// says (D28 rule 5), and so does one a pop emptied then granted again.
#[test]
fn a_grant_ends_with_the_process_group_that_pushed_it() {
    use crate::pane_kitty::fake;
    let dir = temp_dir("kittyowner");
    let (a_group, b_group) = (fake::FAKE_BASE + 1, fake::FAKE_BASE + 2);
    let mut a = kitty_server(&dir, a_group);
    let p = PaneId(0);
    a.pane_input(p, b"\x1b[>1u", false);
    assert_eq!(a.model.panes[&p].kitty_owner, [Some(a_group), None]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-kitty-keys", "off"]);
    assert_eq!(kitty_of(&mut a).0, 1, "alive");
    // Popped: no owner, and the next program's push is its own.
    a.pane_input(p, b"\x1b[<u", false);
    assert_eq!(a.model.panes[&p].kitty_owner, [None; 2]);
    ok(&mut a, &dir, &["set", "-s", "vtmux-kitty-keys", "on"]);
    fake::set_foreground(p, b_group);
    a.pane_input(p, b"\x1b[>1u", false);
    assert_eq!(a.model.panes[&p].kitty_owner, [Some(b_group), None]);
    // Killed: the stack is gone before the key is encoded.
    fake::kill(b_group);
    assert_eq!(kitty_of(&mut a).0, 0);
    assert_eq!(a.model.panes[&p].kitty_owner, [None; 2]);
    assert_eq!(kitty_of(&mut a).1, [0; 8]);
    // Output after a kill sees no stack: a push while the option is off
    // is dropped, which a stale grant would let through.
    ok(&mut a, &dir, &["set", "-s", "vtmux-kitty-keys", "on"]);
    fake::set_foreground(p, fake::FAKE_BASE + 3);
    a.pane_input(p, b"\x1b[>1u", false);
    fake::kill(fake::FAKE_BASE + 3);
    ok(&mut a, &dir, &["set", "-s", "vtmux-kitty-keys", "off"]);
    a.pane_input(p, b"\x1b[>8u", false);
    assert_eq!(a.model.panes[&p].term.kitty_keys(), 0, "no stale push");
    fake::clear();
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The owner of each screen is its own: a program on the alternate screen
/// that is killed ends only that screen's grant, whichever screen is in
/// use, and the shell's keeps going.
#[test]
fn the_alternate_screens_grant_ends_alone() {
    use crate::pane_kitty::fake;
    let dir = temp_dir("kittyalt");
    let (shell, editor) = (fake::FAKE_BASE + 1, fake::FAKE_BASE + 2);
    let mut a = kitty_server(&dir, shell);
    let p = PaneId(0);
    a.pane_input(p, b"\x1b[>1u", false);
    fake::set_foreground(p, editor);
    a.pane_input(p, b"\x1b[?1049h\x1b[>4u", false);
    assert_eq!(a.model.panes[&p].kitty_owner, [Some(shell), Some(editor)]);
    fake::kill(editor);
    // Still in the alternate screen: its stack goes, the shell's stays.
    assert_eq!(kitty_of(&mut a).0, 0);
    assert_eq!(a.model.panes[&p].kitty_owner, [Some(shell), None]);
    a.pane_input(p, b"\x1b[?1049l", false);
    assert_eq!(kitty_of(&mut a).0, 1, "the shell's own");
    // The same with the screen not in use when the program ends.
    fake::set_foreground(p, fake::FAKE_BASE + 3);
    a.pane_input(p, b"\x1b[?1049h\x1b[>4u\x1b[?1049l", false);
    assert_eq!(a.model.panes[&p].kitty_owner[1], Some(fake::FAKE_BASE + 3));
    fake::kill(fake::FAKE_BASE + 3);
    assert_eq!(kitty_of(&mut a).0, 1);
    a.pane_input(p, b"\x1b[?1049h", false);
    assert_eq!(a.model.panes[&p].term.kitty_keys(), 0, "no stale stack");
    fake::clear();
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D29 across a live upgrade: the owner is in the snapshot, so a running
/// program keeps its grant (rule 5) and one gone meanwhile loses it on
/// import.
#[test]
fn a_grant_and_its_owner_cross_a_rebuild() {
    use crate::pane_kitty::fake;
    let dir = temp_dir("kittyresume");
    let group = fake::FAKE_BASE + 1;
    let mut a = kitty_server(&dir, group);
    a.pane_input(PaneId(0), b"\x1b[>1u", false);
    let mut b = rebuild_with(&a, &dir, |_| {});
    assert_eq!(b.model.panes[&PaneId(0)].kitty_owner, [Some(group), None]);
    assert_eq!(kitty_of(&mut b).0, 1);
    drop(b);
    fake::kill(group);
    let mut b = rebuild_with(&a, &dir, |_| {});
    assert_eq!(kitty_of(&mut b), (0, [0; 8]), "gone by the import");
    assert_eq!(b.model.panes[&PaneId(0)].kitty_owner, [None; 2]);
    fake::clear();
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A snapshot that names no owner (a build before it, or a downgrade and
/// back, where the program may have ended unseen) is settled on import:
/// the foreground group is taken as the pusher, whether a job's or the
/// pane's own process (an exec'd program; rule 5, never drop a running
/// program's grant); the primary screen not in use is the shell's, the
/// alternate one's is gone.
#[test]
fn a_grant_with_no_recorded_owner_is_settled_on_import() {
    use crate::pane_kitty::fake;
    let dir = temp_dir("kittysettle");
    let program = fake::FAKE_BASE + 1;
    let mut a = kitty_server(&dir, program);
    let p = PaneId(0);
    let shell = a.model.panes[&p].pid;
    a.pane_input(p, b"\x1b[>1u", false);
    let unnamed = |s: &mut snap::Snapshot| {
        s.panes[0].kitty_owner_primary = None;
        s.panes[0].kitty_owner_alternate = None;
    };
    // A program in the foreground: its grant stays, and is its own now.
    let mut b = rebuild_with(&a, &dir, unnamed);
    assert_eq!(kitty_of(&mut b).0, 1);
    assert_eq!(b.model.panes[&p].kitty_owner, [Some(program), None]);
    fake::kill(program);
    assert_eq!(kitty_of(&mut b).0, 0, "and ends with it");
    drop(b);
    // The pane's own process group in the foreground: a program that
    // was exec'd as the pane, which lives as long as the pane (rule 5);
    // see `a_grant_in_the_panes_own_process_group_survives_an_import`.
    fake::clear();
    fake::set_foreground(p, shell);
    let mut b = rebuild_with(&a, &dir, unnamed);
    assert_eq!(kitty_of(&mut b).0, 1);
    assert_eq!(b.model.panes[&p].kitty_owner, [Some(shell), None]);
    drop(b);
    // The alternate screen's program in front, the shell's grant behind.
    fake::set_foreground(p, program);
    a.pane_input(p, b"\x1b[?1049h\x1b[>4u", false);
    let mut b = rebuild_with(&a, &dir, unnamed);
    assert_eq!(kitty_of(&mut b).0, 4);
    assert_eq!(b.model.panes[&p].kitty_owner, [None, Some(program)]);
    b.pane_input(p, b"\x1b[?1049l", false);
    assert_eq!(kitty_of(&mut b).0, 1, "the shell's");
    drop(b);
    // The alternate screen left with its stack: gone. The shell's stays.
    a.pane_input(p, b"\x1b[?1049l", false);
    let mut b = rebuild_with(&a, &dir, unnamed);
    assert_eq!(kitty_of(&mut b).0, 1);
    b.pane_input(p, b"\x1b[?1049h", false);
    assert_eq!(b.model.panes[&p].term.kitty_keys(), 0, "its stack is gone");
    fake::clear();
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A program that is the pane's own process (`new-session cat -`, or mu's
/// `exec /bin/sh -c ... exec "$SHELL" -c "$c"`) has the PTY's foreground
/// group for its whole life: it is the pane's process group. An import of
/// a snapshot that names no owner (from a build before the owners, in
/// either direction: main -> this, this -> main -> this) took it for "the
/// shell, the pusher gone" and dropped a running program's grant (D28
/// rule 5). Real processes and the real foreground group, no fakes.
#[test]
fn a_grant_in_the_panes_own_process_group_survives_an_import() {
    let unnamed = |s: &mut snap::Snapshot| {
        s.panes[0].kitty_owner_primary = None;
        s.panes[0].kitty_owner_alternate = None;
    };
    let wrapper = r#"c='exec cat -'; exec "${SHELL:-/bin/sh}" -c "$c""#;
    let launches: [(&str, &[&str]); 2] = [
        ("direct", &["cat", "-"]),
        ("mu wrapper", &["/bin/sh", "-c", wrapper]),
    ];
    for (shape, command) in launches {
        let dir = temp_dir("kittyown");
        let mut first = server(&dir);
        let mut new = vec!["new-session", "-d", "-s", "s"];
        new.extend(command);
        ok(&mut first, &dir, &new);
        ok(&mut first, &dir, &["set", "-s", "vtmux-kitty-keys", "on"]);
        let p = PaneId(0);
        let pid = first.model.panes[&p].pid;
        // The pane's tty has its session by the time the child runs.
        let end = Instant::now() + Duration::from_secs(10);
        while first.model.panes[&p].foreground_pgid() != Some(pid) {
            assert!(Instant::now() < end, "{shape}: foreground never the pane's");
            std::thread::sleep(Duration::from_millis(10));
        }
        first.pane_input(p, b"\x1b[>1u", false);
        assert_eq!(
            first.model.panes[&p].kitty_owner,
            [Some(pid), None],
            "{shape}"
        );
        // this -> this: the owner is in the snapshot.
        let mut same = rebuild_with(&first, &dir, |_| {});
        assert_eq!(kitty_of(&mut same).0, 1, "{shape}: this -> this");
        drop(same);
        // main -> this: no owner recorded.
        let mut main_this = rebuild_with(&first, &dir, unnamed);
        assert_eq!(kitty_of(&mut main_this).0, 1, "{shape}: main -> this");
        assert_eq!(
            main_this.model.panes[&p].kitty_owner,
            [Some(pid), None],
            "{shape}"
        );
        // this -> main -> this: and once more through another build.
        let mut twice = rebuild_with(&main_this, &dir, unnamed);
        assert_eq!(kitty_of(&mut twice).0, 1, "{shape}: this -> main -> this");
        // The alternate screen's grant is the same pane process's.
        twice.pane_input(p, b"\x1b[?1049h\x1b[>4u", false);
        let mut alt = rebuild_with(&twice, &dir, unnamed);
        assert_eq!(kitty_of(&mut alt).0, 4, "{shape}: alternate");
        assert_eq!(
            alt.model.panes[&p].kitty_owner,
            [None, Some(pid)],
            "{shape}"
        );
        drop((first, main_this, twice, alt));
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A told client's 10 s to re-attach count from the rebuild, not from when
/// the snapshot was taken as carried timers do: the notice goes out after
/// the dry run, and the wait is the client's from the notice (spec,
/// *Clients*), so a slow dry run takes nothing off it.
#[test]
fn the_reattach_wait_counts_from_the_rebuild() {
    let dir = temp_dir("rwait");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let taken = std::time::SystemTime::now() - Duration::from_secs(9);
    let since_epoch = taken.duration_since(std::time::UNIX_EPOCH).unwrap();
    let mut s = a
        .to_snapshot(snap::Meta {
            purpose: snap::Purpose::Upgrade,
            written_us: i64::try_from(since_epoch.as_micros()).unwrap(),
            ..snap::Meta::default()
        })
        .unwrap();
    for c in &mut s.clients {
        c.token = 0x0123_4567_89ab_cdef;
    }
    let (l, _) = listener(&dir, "b");
    let b = Server::from_snapshot(l, ServerConfig::default(), &s, &mut |r| adopt(&a, r)).unwrap();
    let deadline = b.clients[&client].reattach.unwrap().deadline.unwrap();
    assert!(
        deadline > Instant::now() + Duration::from_secs(5),
        "{:?} left",
        deadline.saturating_duration_since(Instant::now())
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// The OSC 8 id counter goes through a snapshot (tmux's one
/// `hyperlinks_next_external_id`): the snapshot holds a number past every
/// link made so far, status line and popup links included (a pane's own
/// are also kept with its terminal), and the server rebuilt from one
/// numbers on from it, its panes too, so a link drawn after a live upgrade
/// never takes a number still on screen. A snapshot reads the counter and
/// moves it not (two are the same, and persist sees no change), and the
/// counter is the server's: another server's links move it not.
#[test]
fn the_link_counter_crosses_a_snapshot() {
    let dir = temp_dir("linkno");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let made = a.link_numbers.fresh("http://made-before").number();
    let mut s = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(s.server.link_number > made, "{}", s.server.link_number);
    let other = vtmux_vt::LinkNumbers::default();
    for _ in 0..3 {
        let _ = other.fresh("http://another-server");
    }
    assert_eq!(
        a.to_snapshot(snap::Meta::default())
            .unwrap()
            .server
            .link_number,
        s.server.link_number
    );
    let far = s.server.link_number + 10_000;
    s.server.link_number = far;
    let b = from_snapshot(&dir, &s).unwrap();
    assert_eq!(b.link_numbers.next(), far);
    let pane = &b.model.panes[&vtmux_core::ids::PaneId(0)].term;
    assert!(pane.link_numbers().same(&b.link_numbers));
    assert!(!b.link_numbers.same(&a.link_numbers));
    assert_eq!(b.link_numbers.fresh("http://after").number(), far);
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// Pane output a `pipe-pane` command has not taken yet stays queued for it
/// (decision 10, keep `pipe-pane` running), and `-I`/`-O` come back as
/// they were.
#[test]
fn pipe_pane_output_not_yet_written_survives() {
    let dir = temp_dir("pipe");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["split-window", "-t", "s", "cat", "-"]);
    // Takes nothing until killed, so the socket fills.
    ok(&mut a, &dir, &["pipe-pane", "-t", "%0", "exec sleep 30"]);
    ok(
        &mut a,
        &dir,
        &["pipe-pane", "-I", "-t", "%1", "exec sleep 30"],
    );
    let flood: Vec<u8> = (0..1_000_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    a.pipe_write(vtmux_core::ids::PaneId(0), &flood);
    let pipe = |s: &Server, p: u32| {
        let x = s.model.panes[&vtmux_core::ids::PaneId(p)]
            .pipe
            .as_ref()
            .unwrap();
        (x.pid, x.input(), x.output(), x.pending().to_vec())
    };
    let pending = pipe(&a, 0).3;
    assert!(!pending.is_empty() && flood.ends_with(&pending));
    let taken = a.to_snapshot(snap::Meta::default()).unwrap();
    let outputs: Vec<bool> = taken
        .panes
        .iter()
        .map(|p| p.pipe.as_ref().unwrap().output)
        .collect();
    assert_eq!(outputs, [true, false]);

    let b = rebuild(&a, &dir, "b");
    for p in [0, 1] {
        assert_eq!(pipe(&b, p), pipe(&a, p), "%{p}");
    }
    for p in [0, 1] {
        let pid = rustix::process::Pid::from_raw(pipe(&a, p).0).unwrap();
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// Snapshotting a `pipe-pane` after a partial drain (`head > 0`) carries
/// only the unwritten tail and resets `head = 0` on adopt, so bytes
/// already written to the socket are not re-sent after rebuild.
#[test]
fn pipe_pane_snapshot_after_partial_drain_does_not_resend() {
    let dir = temp_dir("pipe-partial");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let pipe = a
        .pipe_adopt(PaneId(0), OwnedFd::from(ours), 0, (false, true), Vec::new())
        .unwrap();
    a.model.panes.get_mut(&PaneId(0)).unwrap().pipe = Some(pipe);

    // 2 MiB guarantees the initial flush + a partial read advance `head`
    // without compacting (`0 < head < len - head`).
    let flood: Vec<u8> = (0..(2 * 1024 * 1024u32))
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    a.pipe_write(PaneId(0), &flood);

    let mut got = Vec::with_capacity(flood.len());
    let mut chunk = vec![0u8; 64 * 1024];
    let n = peer.read(&mut chunk).unwrap();
    assert!(n > 0);
    got.extend_from_slice(&chunk[..n]);
    a.pipe_event(PaneId(0));

    let pending_before = {
        let p = a.model.panes[&PaneId(0)].pipe.as_ref().unwrap();
        assert!(p.queue_head() > 0, "expected partial drain with head > 0");
        assert!(!p.drained());
        let pending = p.pending().to_vec();
        assert!(!pending.is_empty() && pending.len() < flood.len());
        assert_eq!(pending, &flood[flood.len() - pending.len()..]);
        pending
    };

    let mut b = rebuild(&a, &dir, "b");
    drop(a);

    {
        let p = b.model.panes[&PaneId(0)].pipe.as_ref().unwrap();
        assert_eq!(p.queue_head(), 0, "pipe_adopt must restore with head = 0");
        assert_eq!(p.pending(), pending_before.as_slice());
    }

    while !b.model.panes[&PaneId(0)].pipe.as_ref().unwrap().drained() {
        let n = peer.read(&mut chunk).unwrap();
        assert!(n > 0);
        got.extend_from_slice(&chunk[..n]);
        b.pipe_event(PaneId(0));
    }
    b.pipe_close(PaneId(0));
    peer.read_to_end(&mut got).unwrap();

    assert_eq!(got.len(), flood.len());
    assert_eq!(got, flood);

    drop(b);
    let _ = std::fs::remove_dir_all(dir);
}

/// A directory in `dir` whose name is not UTF-8 (a byte 0xff), or `None`
/// where the file system refuses one (APFS: `EILSEQ`).
fn non_utf8_dir(dir: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let bad = dir.join(std::ffi::OsStr::from_bytes(b"x\xff"));
    match std::fs::create_dir(&bad) {
        Ok(()) => Some(bad),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error()) => None,
        Err(e) => panic!("{}: {e}", bad.display()),
    }
}

/// A working directory whose name is not UTF-8 (a byte 0xff) is the same
/// directory after a rebuild: the session's, the pane's (where
/// `respawn-pane` starts it again) and the client's. Ignorable: a reader
/// before takes the lossy text, as every build did.
#[test]
fn a_working_directory_not_utf8_survives_a_rebuild() {
    let dir = temp_dir("cwd");
    let Some(bad) = non_utf8_dir(&dir) else {
        eprintln!("SKIP: this file system refuses a directory name that is not UTF-8");
        let _ = std::fs::remove_dir_all(dir);
        return;
    };
    let mut a = server(&dir);
    ok(&mut a, &bad, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = connect(
        &mut a,
        hello(
            &["attach-session", "-t", "s"],
            &bad,
            None,
            ControlMode::Control,
        ),
    );
    a.pending_exits.clear();
    let cwds = |s: &Server| {
        (
            s.model.sessions.values().next().unwrap().cwd.clone(),
            s.model.panes[&PaneId(0)].cwd.clone(),
            s.clients[&client].hello.as_ref().unwrap().cwd.clone(),
        )
    };
    assert_eq!(cwds(&a), (bad.clone(), bad.clone(), bad.clone()));
    let taken = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(taken.meta.requires, Vec::<String>::new());
    let b = rebuild(&a, &dir, "b");
    assert_eq!(cwds(&b), cwds(&a));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

fn from_snapshot(dir: &Path, s: &snap::Snapshot) -> std::io::Result<Server> {
    let (l, _) = listener(dir, "bad");
    Server::from_snapshot(l, ServerConfig::default(), s, &mut |_| None)
}

/// A way to spoil a good snapshot.
type Break = fn(&mut snap::Snapshot);

/// A snapshot that doesn't describe a consistent server is refused with
/// an error, never a panic or a model that hands out ids twice.
#[test]
fn from_snapshot_refuses_inconsistent_input() {
    let dir = temp_dir("bad");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["new-window", "-d", "-t", "s", "cat", "-"]);
    let good = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(from_snapshot(&dir, &good).is_ok());

    let cases: &[(&str, Break)] = &[
        ("dangling link", |s| s.sessions[0].windows[0].window = 42),
        ("window counter", |s| s.server.next_window = 0),
        ("pane counter", |s| s.server.next_pane = 1),
        ("session counter", |s| s.server.next_session = 0),
        ("session counter at MAX", |s| {
            s.server.next_session = u32::MAX;
        }),
        ("window counter at MAX", |s| s.server.next_window = u32::MAX),
        ("pane counter at MAX", |s| s.server.next_pane = u32::MAX),
        ("pane pid 0 with a PTY", |s| s.panes[0].pid = 0),
        ("negative pane pid", |s| s.panes[0].pid = -5),
        ("no active pane", |s| s.windows[0].active = None),
        ("huge pane", |s| {
            s.panes[0].geometry.sx = 1_000_000;
            s.panes[0].geometry.sy = 1_000_000;
        }),
        ("bad link tree", |s| {
            s.sessions[0].link_tree = vec![snap::RbNode { key: 0, red: true }];
        }),
        ("link tree keys", |s| {
            s.sessions[0].link_tree = vec![snap::RbNode { key: 9, red: false }];
        }),
        ("deep link tree", |s| {
            s.sessions[0].link_tree = (0..1_000_000)
                .rev()
                .map(|key| snap::RbNode { key, red: false })
                .collect();
        }),
        ("duplicate name", |s| {
            let mut x = s.sessions[0].clone();
            x.id = 7;
            s.server.next_session = 8;
            s.sessions.push(x);
        }),
    ];
    for (what, f) in cases {
        let mut s = good.clone();
        f(&mut s);
        let got = from_snapshot(&dir, &s);
        assert!(got.is_err(), "{what}: accepted");
    }
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// A popup whose pid is zero next to its PTY, or negative, is refused too.
#[test]
fn from_snapshot_refuses_a_bad_popup_pid() {
    let dir = temp_dir("badpop");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    let mut good = a.to_snapshot(snap::Meta::default()).unwrap();
    let c = good
        .clients
        .iter()
        .position(|c| c.id as usize == client.0)
        .unwrap();
    good.clients[c].popup = Some(snap::Popup::default());
    good.descriptors.push(snap::Descriptor {
        fd: 0,
        role: snap::Role::PopupPty(good.clients[c].id),
    });
    for pid in [0, -7] {
        let mut s = good.clone();
        s.clients[c].popup.as_mut().unwrap().pid = pid;
        assert!(
            from_snapshot(&dir, &s).is_err(),
            "popup pid {pid}: accepted"
        );
    }
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// Runtime state behind formats and timers is carried: a status-line
/// message and its timer, `lock-after-time`'s time left, when
/// `automatic-rename` last renamed, config errors waiting for a client.
#[test]
fn timers_and_messages_survive_a_rebuild() {
    let dir = temp_dir("timers");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(&mut a, &dir, &["set", "-g", "lock-after-time", "600"]);
    let (client, _peer) = attach(&mut a, &dir, "s", &[]);
    ok(
        &mut a,
        &dir,
        &[
            "display-message",
            "-c",
            "/dev/vtmux-test-tty",
            "-d",
            "600000",
            "on screen",
        ],
    );
    let s = vtmux_core::ids::SessionId(0);
    let soon = Instant::now() + Duration::from_secs(5);
    a.lock_timers.insert(s, soon);
    let renamed = Instant::now().checked_sub(Duration::from_millis(100));
    a.model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(0))
        .unwrap()
        .last_rename = renamed;
    a.causes = vec!["/x.conf:1: unknown command: nope".into()];

    let b = rebuild(&a, &dir, "b");
    assert_eq!(b.clients[&client].status.message(), Some("on screen"));
    assert!(b.clients[&client].status.is_frozen());
    let left = b.clients[&client].status.deadline().unwrap();
    assert!(
        left <= Instant::now() + Duration::from_secs(600),
        "{left:?}"
    );
    // At most the 5 s it had left, not lock-after-time's 600 s again.
    let lock = b.lock_timers[&s];
    assert!(lock <= Instant::now() + Duration::from_secs(5), "{lock:?}");
    let last = b.model.panes[&vtmux_core::ids::PaneId(0)].last_rename;
    assert!(last.is_some() && last <= Some(Instant::now()));
    assert_eq!(b.causes, a.causes);
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A pane resized under vim is an ordinary session (a window resize, a
/// split, a zoom, a client attaching at another size): its primary screen,
/// which the alternate one left at its size (Ghostty patch 0028), requires
/// no feature, so the build before reads the snapshot (live upgrade spec,
/// *Required and ignorable fields*). It comes back to end the alternate screen
/// as tmux does.
#[test]
fn a_primary_screen_left_at_its_size_requires_nothing() {
    let dir = temp_dir("psize");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    let term = &mut a.model.panes.get_mut(&p).unwrap().term;
    term.feed(b"one\r\ntwo\x1b[?1049h\x1b[Hvim");
    ok(&mut a, &dir, &["resize-window", "-t", "s", "-y", "10"]);
    assert_eq!(a.model.panes[&p].term.rows(), 10);
    for form in [
        crate::snapshot_term::Form::SamePin,
        crate::snapshot_term::Form::Rows,
    ] {
        let sized = a.to_snapshot_with(snap::Meta::default(), form).unwrap();
        assert_eq!(sized.meta.requires, Vec::<String>::new(), "{form:?}");
    }

    let mut b = rebuild(&a, &dir, "b");
    let term = &mut b.model.panes.get_mut(&p).unwrap().term;
    term.feed(b"\x1b[?1049l");
    assert_eq!((term.cols(), term.rows()), (80, 10));
    assert_eq!(term.cursor(), (3, 1));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// Rows that keep tmux's line flags beyond their cells (Ghostty patch
/// 0034) are an ordinary session: `echo café` and two backspaces in bash
/// (which erases each with `\b\e[K`), a wide character overwritten. Their
/// snapshot requires nothing, so the build before reads it (live upgrade
/// spec, *Required and ignorable fields*), and the rebuilt pane keeps the
/// flags.
#[test]
fn kept_line_flags_require_nothing() {
    for (scene, bytes) in [
        ("bash", "$ echo caf\u{e9}\x08\x1b[K\x08\x1b[K"),
        ("wide", "\u{3042}\rX"),
    ] {
        let dir = temp_dir("lflags");
        let mut a = server(&dir);
        ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
        let p = vtmux_core::ids::PaneId(0);
        let flags = |s: &Server| {
            let t = &s.model.panes[&p].term;
            let o = vtmux_vt::CaptureOpts {
                flags: true,
                ..vtmux_vt::CaptureOpts::default()
            };
            let out = String::from_utf8(vtmux_vt::capture(t, o)).unwrap();
            out.lines().next().unwrap().to_string()
        };
        a.model
            .panes
            .get_mut(&p)
            .unwrap()
            .term
            .feed(bytes.as_bytes());
        assert!(flags(&a).starts_with("X "), "{scene}: {}", flags(&a));
        for form in [
            crate::snapshot_term::Form::SamePin,
            crate::snapshot_term::Form::Rows,
        ] {
            let taken = a.to_snapshot_with(snap::Meta::default(), form).unwrap();
            assert_eq!(
                taken.meta.requires,
                Vec::<String>::new(),
                "{scene} {form:?}"
            );
        }
        let b = rebuild(&a, &dir, "b");
        assert_eq!(flags(&b), flags(&a), "{scene}");
        drop((a, b));
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A pane's auto-hide scrollbar keeps what it shows and when it hides
/// (`sb_auto_visible`, `sb_auto_hover`, `sb_auto_timer`), under its
/// feature name; one left at the default requires nothing.
#[test]
fn an_auto_hide_scrollbar_stays_as_shown() {
    let dir = temp_dir("sbar");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let plain = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(plain.meta.requires.is_empty(), "{:?}", plain.meta.requires);
    let p = vtmux_core::ids::PaneId(0);
    let hide_at = Instant::now() + Duration::from_secs(5);
    a.model.panes.get_mut(&p).unwrap().sb = crate::scrollbar::AutoHide {
        visible: true,
        hover: true,
        hide_at: Some(hide_at),
    };
    let shown = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(
        shown.meta.requires,
        vec![snap::SCROLLBAR_FEATURE.to_string()]
    );

    let b = rebuild(&a, &dir, "b");
    let sb = b.model.panes[&p].sb;
    assert!(sb.visible && sb.hover, "{sb:?}");
    // The time it had left (counted again from the rebuild), not none or
    // the option's whole timeout.
    let left = sb.hide_at.unwrap();
    assert!(left <= Instant::now() + Duration::from_secs(5), "{left:?}");
    assert!(left + Duration::from_secs(1) > hide_at, "{left:?}");
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// An upgrade's timers count on from when its snapshot was written, not
/// from the rebuild: the dry run and the exec in between are time that
/// passed for them.
#[test]
fn timers_count_from_when_the_snapshot_was_taken() {
    let dir = temp_dir("taken");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let p = vtmux_core::ids::PaneId(0);
    // Long enough that a host which stalls the test for seconds between
    // here and the checks (a loaded one, the whole suite at once) does not
    // turn the timer's slack into a failure.
    let hide0 = Instant::now() + Duration::from_secs(30);
    a.model.panes.get_mut(&p).unwrap().sb = crate::scrollbar::AutoHide {
        visible: true,
        hover: false,
        hide_at: Some(hide0),
    };
    let ago = |secs| {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs);
        let d = t.duration_since(std::time::UNIX_EPOCH).unwrap();
        i64::try_from(d.as_micros()).unwrap()
    };
    let taken = |written_us, purpose| {
        a.to_snapshot(snap::Meta {
            purpose,
            written_us,
            ..snap::Meta::default()
        })
        .unwrap()
    };
    let hide_at = |s: &snap::Snapshot| {
        let b = from_snapshot(&dir, s).unwrap();
        b.model.panes[&p].sb.hide_at.unwrap()
    };
    // Written 2 s ago: 28 s left.
    let left = hide_at(&taken(ago(2), snap::Purpose::Upgrade));
    assert!(left <= Instant::now() + Duration::from_secs(28), "{left:?}");
    assert!(left + Duration::from_secs(10) > hide0, "{left:?}");
    // No time, a checkpoint, or a clock far off: counted from the rebuild.
    for s in [
        taken(0, snap::Purpose::Upgrade),
        taken(ago(2), snap::Purpose::CheckpointFull),
    ] {
        let left = hide_at(&s);
        assert!(left > Instant::now() + Duration::from_secs(20), "{left:?}");
    }
    let far = hide_at(&taken(ago(3600), snap::Purpose::Upgrade));
    assert!(far + Duration::from_secs(20) > hide0, "{far:?}");
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The finding `low_upgrade_timer_shift_caps` (`review_downgrade_fix`): the
/// shift was capped at 10 s, said to be more than an upgrade takes, but
/// the time between the snapshot and the rebuild grows with the history
/// the new image imports as rows (the dry run may take 3 s and a second
/// per 100k rows, and the new image's import is the same work). A
/// snapshot of a million rows written 12 s ago is shifted by the 12 s; a
/// clock far off still moves nothing far.
#[test]
fn the_shift_cap_grows_with_the_rows_the_snapshot_imports() {
    let ago = |secs| {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs);
        let d = t.duration_since(std::time::UNIX_EPOCH).unwrap();
        i64::try_from(d.as_micros()).unwrap()
    };
    let taken = |written_us, rows| snap::Snapshot {
        meta: snap::Meta {
            purpose: snap::Purpose::Upgrade,
            written_us,
            ..snap::Meta::default()
        },
        panes: vec![snap::Pane {
            term: Some(snap::TermState {
                primary: snap::term::Screen {
                    history: vec![snap::HistoryPage {
                        rows,
                        ..snap::HistoryPage::default()
                    }],
                    ..snap::term::Screen::default()
                },
                ..snap::TermState::default()
            }),
            ..snap::Pane::default()
        }],
        ..snap::Snapshot::default()
    };
    let near =
        |d: Duration, secs: u64| d.abs_diff(Duration::from_secs(secs)) < Duration::from_secs(1);
    let shift = super::since_taken(&taken(ago(12), 1_000_000));
    assert!(near(shift, 12), "{shift:?}");
    let small = super::since_taken(&taken(ago(3600), 0));
    assert!(small < Duration::from_secs(10), "{small:?}");
    let big = super::since_taken(&taken(ago(3600), 1_000_000));
    assert!(big < Duration::from_secs(60), "{big:?}");
}

/// One monitor hook that can't be parsed doesn't shift the last values and
/// timers of the ones after it onto the wrong monitor.
#[test]
fn an_unreadable_monitor_leaves_the_others_alone() {
    let dir = temp_dir("monitors");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(
        &mut a,
        &dir,
        &["set-hook", "-g", "-B", "@m1:%*:#{pane_id}", "display x"],
    );
    ok(
        &mut a,
        &dir,
        &["set-hook", "-g", "-B", "@m2::#{session_name}", "display y"],
    );
    a.hook_monitors_sync();
    let mut taken = a.to_snapshot(snap::Meta::default()).unwrap();
    assert_eq!(
        taken.server.monitors.len(),
        2,
        "{:?}",
        taken.server.monitors
    );
    let mut bogus = taken.server.monitors[0].clone();
    bogus.what = "no such target".into();
    bogus.serial = 999;
    bogus.due_in_ms = Some(1);
    taken.server.monitors.insert(0, bogus);
    let (l, _) = listener(&dir, "b");
    let b = Server::from_snapshot(l, ServerConfig::default(), &taken, &mut |_| None).unwrap();
    let serials = |s: &Server| -> Vec<(u64, String)> {
        s.hook_monitors
            .parts()
            .into_iter()
            .map(|(serial, p, _)| (serial, p.format))
            .collect()
    };
    assert_eq!(serials(&a).len(), 2);
    assert_eq!(serials(&b), serials(&a));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A pane with history `lines` long, compressed where Ghostty can
/// (whether it did), and its capture, taken before: reading history
/// restores the pages it reads.
fn compressed_pane(server: &mut Server, dir: &Path, lines: usize) -> (bool, String) {
    ok(server, dir, &["set", "-g", "history-limit", "10000"]);
    ok(
        server,
        dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    let pane = server
        .model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(0))
        .unwrap();
    crate::compress::fill(&mut pane.term, lines);
    let want = pane_capture(server, dir);
    let pane = server
        .model
        .panes
        .get_mut(&vtmux_core::ids::PaneId(0))
        .unwrap();
    let now = Instant::now();
    pane.compress.observe(&pane.term, now);
    let later = now + Duration::from_secs(60);
    for _ in 0..10_000 {
        match pane.compress.step(&mut pane.term, later) {
            Some(vtmux_vt::Compression::Pending) => {}
            _ => break,
        }
    }
    (pane.term.compressed_pages() > 0, want)
}

fn pane_capture(server: &mut Server, dir: &Path) -> String {
    run(
        server,
        dir,
        &["capture-pane", "-p", "-e", "-S", "-", "-t", "%0"],
    )
}

/// A server rebuilt from `snapshot` on listener `name`, adopting nothing.
fn restore(dir: &Path, name: &str, snapshot: &snap::Snapshot) -> std::io::Result<Server> {
    let (listening, _) = listener(dir, name);
    Server::from_snapshot(listening, ServerConfig::default(), snapshot, &mut |_| None)
}

fn pane0(server: &Server) -> &crate::model::Pane {
    &server.model.panes[&vtmux_core::ids::PaneId(0)]
}

/// Terminal state goes in the form asked (D27 decision 23): onto this
/// binary's patch stack compressed pages stay in Ghostty's form and a
/// reader needs that stack for them; onto another stack every page goes
/// as rows any reader takes. A pane read without terminal state (the
/// last-resort rebuild, or a `vtmux-persist layout` checkpoint of
/// 3.8-beta3 and before) comes back with a fresh terminal.
#[test]
fn terminal_state_goes_in_the_form_asked() {
    let dir = temp_dir("purpose");
    let mut old = server(&dir);
    let (compressed, want) = compressed_pane(&mut old, &dir, 5000);
    assert!(want.contains("line 4999 some log text"), "{want}");
    let need = crate::snapshot_term::ghostty_pages_requirement();
    let meta = |purpose| snap::Meta {
        purpose,
        ghostty_patches: "stale".into(),
        ..snap::Meta::default()
    };
    let pages = |taken: &snap::Snapshot| -> (usize, usize) {
        let history = &taken.panes[0].term.as_ref().unwrap().primary.history;
        let ghostty = history.iter().filter(|p| p.is_ghostty()).count();
        (ghostty, history.len())
    };

    // Upgrade.
    let up = old.to_snapshot(meta(snap::Purpose::Upgrade)).unwrap();
    assert_eq!(up.meta.ghostty_patches, vtmux_vt::PATCH_STACK);
    let (ghostty, all) = pages(&up);
    assert!(all > 0);
    if compressed {
        assert!(ghostty > 0);
        assert_eq!(up.meta.requires, vec![need.clone()]);
        assert_eq!(
            snap::decode(&snap::encode(&up)),
            Err(snap::Error::Unsupported(need.clone()))
        );
    }
    let features = crate::snapshot_term::reader_features();
    let back = snap::decode_for(&snap::encode(&up), &features).unwrap();
    let mut upgraded = restore(&dir, "b", &back).unwrap();
    assert_eq!(
        pane0(&upgraded).term.compressed_pages(),
        pane0(&old).term.compressed_pages()
    );
    assert_eq!(pane_capture(&mut upgraded, &dir), want);
    // Only this binary's stack reads Ghostty's pages; another's is refused
    // with an error, not a panic.
    if compressed {
        let mut foreign = back.clone();
        foreign.meta.ghostty_patches = "another build".into();
        let err = restore(&dir, "c", &foreign).err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("another Ghostty build"), "{err}");
    }

    // Rows (an upgrade onto another patch stack): readable by any reader;
    // the history is resident again and due for the compressor at once.
    let full = old
        .to_snapshot_with(
            meta(snap::Purpose::Upgrade),
            crate::snapshot_term::Form::Rows,
        )
        .unwrap();
    assert_eq!(pages(&full).0, 0);
    assert_eq!(full.meta.requires, Vec::<String>::new());
    let before = Instant::now();
    let mut rows = restore(&dir, "d", &snap::decode(&snap::encode(&full)).unwrap()).unwrap();
    let pane = pane0(&rows);
    assert_eq!(pane.term.compressed_pages(), 0);
    assert!(
        pane.compress
            .due()
            .is_some_and(|t| t >= before && t <= Instant::now())
    );
    assert_eq!(pane_capture(&mut rows, &dir), want);

    // No terminal: a fresh one, empty, of the pane's size.
    let mut bare = up.clone();
    let terms: Vec<snap::Part> = up
        .panes
        .iter()
        .map(|p| snap::Part::PaneTerm(p.id))
        .collect();
    bare.without(&terms);
    assert!(bare.panes.iter().all(|p| p.term.is_none()));
    let mut fresh = restore(&dir, "e", &bare).unwrap();
    assert!(!pane_capture(&mut fresh, &dir).contains("log text"));
    let term = &pane0(&fresh).term;
    assert_eq!((term.cols(), term.rows(), term.history_size()), (80, 24, 0));
    drop((old, upgraded, rows, fresh));
    let _ = std::fs::remove_dir_all(dir);
}

/// A pane terminal that isn't the pane's size, or doesn't decode, is
/// refused as invalid data.
#[test]
fn a_pane_terminal_that_does_not_fit_is_refused() {
    let dir = temp_dir("badterm");
    let mut old = server(&dir);
    ok(
        &mut old,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    let good = old.to_snapshot(snap::Meta::default()).unwrap();
    let other = vtmux_vt::PaneTerm::new(40, 10, 100);
    let mut wrong = good.clone();
    wrong.panes[0].term = Some(
        crate::snapshot_term::term_to_snapshot(&other, crate::snapshot_term::Form::Rows).unwrap(),
    );
    let mut short = good.clone();
    short.panes[0].term.as_mut().unwrap().primary.rows.pop();
    for (what, bad) in [("size", wrong), ("rows", short)] {
        let err = restore(&dir, "b", &bad)
            .err()
            .unwrap_or_else(|| panic!("{what}: accepted"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{what}");
        assert!(err.to_string().starts_with("%0: "), "{what}: {err}");
    }
    assert!(restore(&dir, "b", &good).is_ok());
    drop(old);
    let _ = std::fs::remove_dir_all(dir);
}

/// Copy mode over a history longer than a snapshot page holds
/// (`snap::row::MAX_PAGE_ROWS`, as `history-limit` lets a pane keep) goes in
/// pages a reader accepts, so the upgrade's dry run does not refuse the
/// snapshot as malformed and the frozen grid comes back whole.
#[test]
fn copy_mode_over_a_long_history_goes_in_pages() {
    let dir = temp_dir("longcopy");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-g", "history-limit", "100000"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let p = vtmux_core::ids::PaneId(0);
    let lines = snap::row::MAX_PAGE_ROWS as usize + 1000;
    let mut bytes = Vec::new();
    for i in 0..lines {
        bytes.extend_from_slice(format!("line {i}\r\n").as_bytes());
    }
    a.model.panes.get_mut(&p).unwrap().term.feed(&bytes);
    ok(&mut a, &dir, &["copy-mode", "-t", "%0"]);
    let history = |s: &Server| -> Vec<u32> {
        let now = Instant::now();
        match s.model.panes[&p].modes.first() {
            Some(crate::mode::Mode::Copy(c)) => {
                c.export(now).history.iter().map(|pg| pg.rows).collect()
            }
            _ => panic!("not in copy mode"),
        }
    };
    let pages = history(&a);
    assert!(pages.len() > 1, "{pages:?}");
    assert!(
        pages.iter().all(|&n| n <= snap::row::MAX_PAGE_ROWS),
        "{pages:?}"
    );
    let b = rebuild(&a, &dir, "b");
    let rows = |pages: Vec<u32>| pages.iter().map(|&n| u64::from(n)).sum::<u64>();
    assert_eq!(rows(history(&b)), rows(pages));
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// A title goes into the snapshot as `#{pane_title}` reads it, escaped
/// already (`clean_name`); restored without its terminal (a `vtmux-persist
/// layout` checkpoint, or the last resort) it is not escaped again.
#[test]
fn a_title_restored_without_its_terminal_is_not_escaped_again() {
    let dir = temp_dir("title");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    // No TAB: tmux's `select-pane -T` refuses a title with a control
    // character (pane_title_sources), and shows the rest as it was given.
    ok(&mut a, &dir, &["select-pane", "-t", "s", "-T", "a\\b#c"]);
    let title = ["display", "-p", "-t", "s", "#{pane_title}"];
    let before = run(&mut a, &dir, &title);
    assert!(before.contains("\na\\\\b#c\n"), "{before:?}");
    let mut taken = a.to_snapshot(snap::Meta::default()).unwrap();
    for p in &mut taken.panes {
        p.term = None;
    }
    let decoded = snap::decode(&snap::encode(&taken)).unwrap();
    let (l, _) = listener(&dir, "b");
    let mut b =
        Server::from_snapshot(l, ServerConfig::default(), &decoded, &mut |r| adopt(&a, r)).unwrap();
    assert_eq!(run(&mut b, &dir, &title), before);
    drop(b);
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The OSC 9;4 progress bar is terminal state a live upgrade carries
/// (`#{pane_pb_state}`, `#{pane_pb_progress}`), never required by name: a
/// program sets one in an ordinary session, so requiring it would refuse
/// every downgrade and strand persistence (spec, *Required and ignorable
/// fields*).
#[test]
fn the_progress_bar_survives_a_rebuild() {
    let dir = temp_dir("progress");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let required = |s: &Server| s.to_snapshot(snap::Meta::default()).unwrap().meta.requires;
    assert_eq!(required(&a), Vec::<String>::new());
    a.pane_input(vtmux_core::ids::PaneId(0), b"\x1b]9;4;2;64\x1b\\", false);
    let bar = [
        "display",
        "-p",
        "-t",
        "s",
        "#{pane_pb_state}|#{pane_pb_progress}",
    ];
    let before = run(&mut a, &dir, &bar);
    assert!(before.contains("\nerror|64\n"), "{before:?}");
    assert_eq!(required(&a), Vec::<String>::new());
    let mut b = rebuild(&a, &dir, "b");
    assert_eq!(run(&mut b, &dir, &bar), before);
    // Hidden with its progress left over (`9;4;1;50` then `9;4;0`) is
    // carried too, and requires nothing.
    b.pane_input(vtmux_core::ids::PaneId(0), b"\x1b]9;4;0\x1b\\", false);
    let hidden = run(&mut b, &dir, &bar);
    assert!(hidden.contains("\nhidden|64\n"), "{hidden:?}");
    assert_eq!(required(&b), Vec::<String>::new());
    let mut c = rebuild(&b, &dir, "c");
    assert_eq!(run(&mut c, &dir, &bar), hidden);
    drop(c);
    drop(b);
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// A pane whose primary screen is past the sizes a state may carry (10001
/// columns, as `new-session -x 10001` made before it was held to
/// `WINDOW_MAXIMUM`), on the alternate screen at another size: the row
/// form of the snapshot (an upgrade onto another patch stack) is refused,
/// naming the pane, and the server keeps the pane as it was. Before, the
/// copy of the primary screen for older readers
/// (`PaneTerm::with_primary_resized`) panicked in the old server.
#[test]
fn a_primary_screen_too_wide_for_a_state_refuses_the_row_form() {
    let dir = temp_dir("toowide");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let mut wide = vtmux_vt::PaneTerm::new(10_001, 4, 100);
    wide.feed(b"left\x1b[?1049h");
    wide.resize(80, 4);
    a.model.panes.get_mut(&PaneId(0)).unwrap().term = wide;
    let upgrade = snap::Meta {
        purpose: snap::Purpose::Upgrade,
        ..snap::Meta::default()
    };
    let e = a
        .to_snapshot_with(upgrade, crate::snapshot_term::Form::Rows)
        .unwrap_err();
    assert!(
        e.starts_with("pane %0: ") && e.contains("primary screen size"),
        "{e}"
    );
    let term = &a.model.panes[&PaneId(0)].term;
    assert_eq!(
        (term.cols(), term.rows(), term.alternate_on()),
        (80, 4, true)
    );
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// A pane whose terminal (or shown view mode's backing) libghostty can't
/// resize (out of memory) keeps its old size: its rect, the size queued
/// for the program and its terminal agree, so a snapshot of it restores.
/// (Before: the rect and the queued size took the new size and the
/// terminal kept the old one, and the snapshot was refused.)
#[test]
fn a_pane_resize_libghostty_fails_keeps_the_old_size_everywhere() {
    let dir = temp_dir("failresize");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "cat",
            "-",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    let pane = a.model.panes.get_mut(&p).unwrap();
    pane.term.feed(b"some text\r\n");
    pane.resizes.clear();
    let size = |a: &Server| {
        let pane = &a.model.panes[&p];
        (
            (pane.rect.sx, pane.rect.sy),
            (pane.term.cols(), pane.term.rows()),
            pane.resizes.clone(),
        )
    };
    // The terminal refuses (height, then the way back is libghostty's).
    a.model
        .panes
        .get_mut(&p)
        .unwrap()
        .term
        .fail_resizes(&[false]);
    ok(
        &mut a,
        &dir,
        &["resize-window", "-t", "s", "-x", "40", "-y", "10"],
    );
    assert_eq!(size(&a), ((80, 24), (80, 24), vec![]));
    let snapshot = a.to_snapshot(snap::Meta::default()).unwrap();
    assert!(restore(&dir, "b", &snapshot).is_ok());
    // The terminal takes the size, the view mode's backing refuses it: the
    // pane goes back, the view's copy and backing with it.
    let view = crate::mode::ViewMode::new((80, 24), false, None).unwrap();
    let pane = a.model.panes.get_mut(&p).unwrap();
    pane.modes
        .insert(0, crate::mode::Mode::View(Box::new(view)));
    let Some(crate::mode::Mode::View(v)) = pane.modes.first_mut() else {
        unreachable!()
    };
    v.fail_resizes(&[false]);
    ok(
        &mut a,
        &dir,
        &["resize-window", "-t", "s", "-x", "30", "-y", "12"],
    );
    assert_eq!(size(&a), ((80, 24), (80, 24), vec![]));
    let Some(crate::mode::Mode::View(v)) = a.model.panes[&p].modes.first() else {
        unreachable!()
    };
    assert_eq!(v.backing_size(), (80, 24));
    assert_eq!(v.copy.size(), (80, 24));
    // And the next resize goes through.
    ok(
        &mut a,
        &dir,
        &["resize-window", "-t", "s", "-x", "30", "-y", "12"],
    );
    assert_eq!(size(&a), ((30, 12), (30, 12), vec![((80, 24), (30, 12))]));
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// The alternate screen ends and libghostty fails to give the primary
/// screen the pane's size back: the pane tries again, and its rect, its
/// program's size and its terminal agree, so a snapshot restores.
#[test]
fn a_failed_resize_as_the_alternate_screen_ends_is_tried_again() {
    // Once, then the retry takes; twice, then the pane takes the
    // terminal's size and its program is told.
    for (script, want, queued) in [
        (&[false][..], (40, 24), None),
        (&[false, false], (80, 24), Some(((40, 24), (80, 24)))),
    ] {
        let dir = temp_dir("alt-oom");
        let mut a = server(&dir);
        ok(
            &mut a,
            &dir,
            &[
                "new-session",
                "-d",
                "-s",
                "s",
                "-x",
                "80",
                "-y",
                "24",
                "/bin/sleep",
                "60",
            ],
        );
        let p = PaneId(0);
        a.pane_input(p, b"primary\x1b[?1049h", false);
        assert!(a.model.panes[&p].term.alternate_on());
        ok(
            &mut a,
            &dir,
            &["resize-window", "-t", "s", "-x", "40", "-y", "24"],
        );
        a.send_pane_resizes();
        assert_eq!(pty_size(&a, 0), (40, 24));
        assert_eq!(a.model.panes[&p].term.cols(), 40);
        a.model.panes.get_mut(&p).unwrap().term.fail_resizes(script);
        a.pane_input(p, b"\x1b[?1049l", false);
        let pane = &a.model.panes[&p];
        assert!(!pane.term.alternate_on());
        let size = (pane.term.cols(), pane.term.rows());
        let rect = (pane.rect.sx, pane.rect.sy);
        let last = pane.resizes.last().copied();
        let taken = a.to_snapshot(snap::Meta::default()).unwrap();
        let err = restore(&dir, "b", &taken).err().map(|e| e.to_string());
        drop(a);
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(
            (size, rect, last, err),
            (want, (want.0.into(), want.1.into()), queued, None)
        );
    }
}

/// The view mode's backing fails the new size, then the terminal fails
/// the old one back: the terminal takes the view's size, and the view's
/// backing, its copy and the pane agree.
#[test]
fn a_failed_view_resize_and_rollback_end_at_one_size() {
    let dir = temp_dir("view-oom");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-x",
            "80",
            "-y",
            "24",
            "/bin/sleep",
            "60",
        ],
    );
    let pane = a.model.panes.get_mut(&PaneId(0)).unwrap();
    let mut v = crate::mode::ViewMode::new((80, 24), false, None).unwrap();
    v.fail_resizes(&[false, false]);
    pane.modes.insert(0, crate::mode::Mode::View(Box::new(v)));
    pane.term.fail_resizes(&[true, false]);
    ok(
        &mut a,
        &dir,
        &["resize-window", "-t", "s", "-x", "40", "-y", "24"],
    );
    let pane = &a.model.panes[&PaneId(0)];
    let Some(crate::mode::Mode::View(v)) = pane.modes.first() else {
        unreachable!()
    };
    let term = (pane.term.cols(), pane.term.rows());
    let rect = (pane.rect.sx, pane.rect.sy);
    let view = v.backing_size();
    let copy = v.copy.size();
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(term, (80, 24));
    assert_eq!((view, copy, rect), (term, (80, 24), (80, 24)));
}

/// View mode's backing libghostty fails to resize part way (the height
/// went, the width did not): the backing goes back to its old size and
/// the copy stays at it.
#[test]
fn a_view_mode_resize_libghostty_fails_keeps_copy_and_backing_together() {
    let mut v = crate::mode::ViewMode::new((20, 10), false, None).unwrap();
    v.add(b"hello");
    v.fail_resizes(&[true, false]);
    assert!(!v.resize(10, 6));
    assert_eq!(v.backing_size(), (20, 10));
    assert_eq!(v.copy.size(), (20, 10));
    assert!(v.resize(10, 6));
    assert_eq!(v.backing_size(), (10, 6));
    assert_eq!(v.copy.size(), (10, 6));
}

/// An OSC 7577 report for this very process (alive, ours), signed with
/// `token` and ended with BEL, unpadded base64 as rev 0.5 allows.
fn resume_report(token: &str, argv: &[&str]) -> Vec<u8> {
    resume_report_from(std::process::id(), token, argv)
}

/// [`resume_report`] as process `pid` signs it.
fn resume_report_from(pid: u32, token: &str, argv: &[&str]) -> Vec<u8> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b64 = |s: &str| {
        let mut out = String::new();
        for c in s.as_bytes().chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
                if i <= c.len() {
                    out.push(char::from(A[((n >> shift) & 63) as usize]));
                }
            }
        }
        out
    };
    let argv: Vec<String> = argv.iter().map(|a| b64(a)).collect();
    let prefix = format!(
        "pid={}:time={}:argv={}",
        pid,
        crate::model::now_epoch(),
        argv.join(",")
    );
    let mac = crate::program_resume::hex(&crate::program_resume::sha256(&[
        prefix.as_bytes(),
        b":",
        token.as_bytes(),
    ]));
    format!("\x1b]7577;{prefix}:mac={mac}\x07").into_bytes()
}

fn resume_records(s: &Server, p: vtmux_core::ids::PaneId) -> usize {
    s.model.panes[&p]
        .program_resume
        .as_ref()
        .unwrap()
        .records()
        .len()
}

fn resume_token(s: &Server, p: vtmux_core::ids::PaneId) -> Option<String> {
    Some(
        s.model.panes[&p]
            .program_resume
            .as_ref()?
            .token()
            .to_owned(),
    )
}

/// The environment a pane's shell saw, once it wrote it.
fn pane_token_seen(dir: &Path, name: &str) -> String {
    let file = dir.join(name);
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(&file) {
            return s;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("the pane wrote nothing");
}

fn token_script(dir: &Path, name: &str) -> String {
    let f = dir.join(name);
    format!(
        "printf '%s' \"$OSC7577_TOKEN\" > {f}.tmp; mv {f}.tmp {f}; cat -",
        f = f.display()
    )
}

/// D35: an inherited `OSC7577_TOKEN` never reaches a pane, from the global
/// environment, the session's or `-e`, with the option off; with it on the
/// pane gets its own 32-character token and the store holds the same.
#[test]
fn a_pane_never_inherits_a_resume_token() {
    let dir = temp_dir("rtoken");
    let mut a = server(&dir);
    ok(
        &mut a,
        &dir,
        &["set-environment", "-g", "OSC7577_TOKEN", "global"],
    );
    let off = token_script(&dir, "off");
    ok(
        &mut a,
        &dir,
        &[
            "new-session",
            "-d",
            "-s",
            "s",
            "-e",
            "OSC7577_TOKEN=viae",
            &off,
        ],
    );
    ok(
        &mut a,
        &dir,
        &["set-environment", "-t", "s", "OSC7577_TOKEN", "sess"],
    );
    assert_eq!(pane_token_seen(&dir, "off"), "");
    let p0 = vtmux_core::ids::PaneId(0);
    assert!(a.model.panes[&p0].program_resume.is_none());
    assert!(!a.model.panes[&p0].term.program_resume_enabled());
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    let on = token_script(&dir, "on");
    ok(&mut a, &dir, &["split-window", "-d", "-t", "s:0", &on]);
    let p1 = vtmux_core::ids::PaneId(1);
    let minted = resume_token(&a, p1).expect("granted");
    assert_eq!(minted.len(), 32);
    assert_eq!(pane_token_seen(&dir, "on"), minted);
    // Rule 5: turning the option on grants no running pane.
    assert!(resume_token(&a, p0).is_none());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a client inside a granted pane does not copy its token into the
/// session environment through `update-environment`.
#[test]
fn update_environment_never_imports_the_resume_token() {
    let dir = temp_dir("rtoken-env");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(
        &mut a,
        &dir,
        &["set", "-g", "update-environment", "OSC7577_TOKEN"],
    );
    let src = crate::environ::Environ::from_pairs([("OSC7577_TOKEN".into(), "minted".into())]);
    let patterns = a.array_option(
        vtmux_core::options::TreeId::GlobalSession,
        "update-environment",
    );
    let mut dst = crate::environ::Environ::default();
    crate::environ::update(&patterns, &src, &mut dst);
    assert_eq!(dst.get("OSC7577_TOKEN"), None);
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: rule 5 and respawn. The grant outlives the option; a respawn mints
/// a fresh token while the option is on and none when it is off.
#[test]
fn a_resume_grant_outlives_the_option_and_a_respawn_renews_it() {
    let dir = temp_dir("rgrant");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let p = vtmux_core::ids::PaneId(0);
    let first = resume_token(&a, p).expect("granted");
    assert!(a.model.panes[&p].term.program_resume_enabled());
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "off"]);
    assert_eq!(resume_token(&a, p).as_deref(), Some(first.as_str()));
    assert!(a.model.panes[&p].term.program_resume_enabled());
    a.pane_input(p, &resume_report(&first, &["nvim"]), false);
    assert_eq!(
        a.model.panes[&p]
            .program_resume
            .as_ref()
            .unwrap()
            .records()
            .len(),
        1
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    let second = resume_token(&a, p).expect("granted again");
    assert_ne!(first, second);
    assert_eq!(resume_records(&a, p), 0);
    // The old token no longer verifies.
    a.pane_input(p, &resume_report(&first, &["nvim"]), false);
    assert_eq!(resume_records(&a, p), 0);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "off"]);
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    assert!(resume_token(&a, p).is_none());
    assert!(!a.model.panes[&p].term.program_resume_enabled());
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a signed report shows in the formats and fires the hook; a
/// respawn clears them and fires it again.
#[test]
fn a_resume_report_reaches_the_formats_and_hook_and_respawn_clears_it() {
    let dir = temp_dir("rreport");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(
        &mut a,
        &dir,
        &[
            "set-hook",
            "-g",
            "vtmux-pane-program-resume",
            "set -g @fired yes",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    let fmt = "#{pane_resume_command}|#{pane_resume_pid}";
    let none = run(&mut a, &dir, &["display-message", "-p", "-t", "%0", fmt]);
    assert!(none.contains("\n|\n"), "{none}");
    // A report with a wrong token is ignored: no change, no hook.
    a.pane_input(p, &resume_report("wrong", &["nvim"]), false);
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let quiet = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(!quiet.contains("yes"), "{quiet}");
    let token = resume_token(&a, p).unwrap();
    a.pane_input(p, &resume_report(&token, &["nvim", "a b"]), false);
    let shown = run(&mut a, &dir, &["display-message", "-p", "-t", "%0", fmt]);
    let want = format!("nvim 'a b'|{}", std::process::id());
    assert!(shown.contains(&format!("\n{want}\n")), "{shown}");
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let fired = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(fired.contains("\nyes\n"), "{fired}");
    ok(&mut a, &dir, &["set", "-g", "@fired", "no"]);
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let pre = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(pre.contains("\nno\n"), "{pre}");
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let after = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(after.contains("\nyes\n"), "{after}");
    let gone = run(&mut a, &dir, &["display-message", "-p", "-t", "%0", fmt]);
    assert!(gone.contains("\n|\n"), "{gone}");
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: the token, records and replay times cross a rebuild, and a report
/// cut by the export (between its ESC and `\`) is completed after it.
#[test]
fn resume_records_and_a_split_report_survive_a_rebuild() {
    let dir = temp_dir("rsnap");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let p = vtmux_core::ids::PaneId(0);
    let token = resume_token(&a, p).unwrap();
    a.pane_input(p, &resume_report(&token, &["nvim"]), false);
    let mut second = resume_report(&token, &["emacs"]);
    // End with ESC \ and cut between the two.
    second.pop();
    second.extend_from_slice(b"\x1b");
    a.pane_input(p, &second, false);
    assert_eq!(
        a.model.panes[&p]
            .program_resume
            .as_ref()
            .unwrap()
            .records()
            .len(),
        1
    );
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "off"]);
    let mut b = rebuild(&a, &dir, "b");
    let before = a.model.panes[&p].program_resume.clone().unwrap();
    let got = b.model.panes[&p].program_resume.clone().unwrap();
    assert_eq!(got, before);
    assert!(b.model.panes[&p].term.program_resume_enabled());
    b.pane_input(p, b"\\", false);
    let store = b.model.panes[&p].program_resume.as_ref().unwrap();
    assert_eq!(store.token(), token);
    // Both reports are from this pid: the later replaces the earlier.
    assert_eq!(store.records().len(), 1);
    assert_eq!(store.records()[0].argv, ["emacs"]);
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: an outer terminal's token in the starting environment never shows
/// in the global environment.
#[test]
fn the_global_environment_drops_an_inherited_resume_token() {
    let dir = temp_dir("rglobal");
    let (l, socket) = listener(&dir, "a");
    let config = ServerConfig {
        environ: vec![
            ("OSC7577_TOKEN".into(), "outer".into()),
            ("KEEP".into(), "k".into()),
        ],
        ..ServerConfig::default()
    };
    let a = Server::new(l, socket, config).unwrap();
    assert_eq!(a.global_env.get("OSC7577_TOKEN"), None);
    assert_eq!(a.global_env.get("KEEP"), Some("k"));
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a client's `OSC7577_TOKEN` is not retained on it, so no format
/// reads it.
#[test]
fn a_client_does_not_retain_a_resume_token() {
    let dir = temp_dir("rclient");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let mut h = hello(
        &["attach-session", "-t", "s"],
        &dir,
        None,
        ControlMode::None,
    );
    h.env.push(("OSC7577_TOKEN".into(), "secret".into()));
    h.env.push(("KEEP".into(), "k".into()));
    let (id, _peer) = connect(&mut a, h);
    let env = &a.clients[&id].environ;
    assert!(env.iter().all(|(k, _)| k != "OSC7577_TOKEN"));
    assert!(env.iter().any(|(k, v)| k == "KEEP" && v == "k"));
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a respawn after the reporting process exited (or its pid was
/// reused) fires no resume hook: nothing visible changes.
#[test]
fn respawn_after_the_reporter_exited_fires_no_resume_hook() {
    let dir = temp_dir("rdead");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(
        &mut a,
        &dir,
        &[
            "set-hook",
            "-g",
            "vtmux-pane-program-resume",
            "set -g @fired yes",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    let token = resume_token(&a, p).unwrap();
    // Accept a report for a pid the real lookup sees with another start
    // time: a reused pid.
    let body = resume_report(&token, &["nvim"]);
    let body = &body[b"\x1b]7577;".len()..body.len() - 1];
    let me = std::process::id();
    let fake = |pid: u32| {
        (pid == me).then(|| crate::sys::pty::ProcessInfo {
            uid: crate::sys::pty::euid(),
            ppid: 1,
            start_time: 1,
            cwd: None,
        })
    };
    let now = u64::try_from(crate::model::now_epoch()).unwrap();
    a.model
        .panes
        .get_mut(&p)
        .unwrap()
        .program_resume
        .as_mut()
        .unwrap()
        .report(body, now, crate::sys::pty::euid(), &fake);
    assert_eq!(resume_records(&a, p), 1);
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let out = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(!out.contains("yes"), "{out}");
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: an image from an older server that kept `OSC7577_TOKEN` in the
/// global environment or on a client loses it on import.
#[test]
fn an_imported_image_drops_a_retained_resume_token() {
    let dir = temp_dir("rimport");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let h = hello(
        &["attach-session", "-t", "s"],
        &dir,
        None,
        ControlMode::None,
    );
    let (id, _peer) = connect(&mut a, h);
    let var = |n: &str, v: &str| snap::EnvVar {
        name: n.into(),
        value: Some(v.into()),
        hidden: false,
    };
    let b = rebuild_with(&a, &dir, |s| {
        s.server.environment.push(var("OSC7577_TOKEN", "old"));
        s.server.environment.push(var("KEEP", "k"));
        for c in &mut s.clients {
            c.environment.push(("OSC7577_TOKEN".into(), "old".into()));
            c.environment.push(("KEEP".into(), "k".into()));
        }
    });
    assert_eq!(b.global_env.get("OSC7577_TOKEN"), None);
    assert_eq!(b.global_env.get("KEEP"), Some("k"));
    let env = &b.clients[&id].environ;
    assert!(env.iter().all(|(k, _)| k != "OSC7577_TOKEN"));
    assert!(env.iter().any(|(k, v)| k == "KEEP" && v == "k"));
    let hello_env = &b.clients[&id].hello.as_ref().unwrap().env;
    assert!(hello_env.iter().all(|(k, _)| k != "OSC7577_TOKEN"));
    assert!(hello_env.iter().any(|(k, v)| k == "KEEP" && v == "k"));
    let again = b.to_snapshot(snap::Meta::default()).unwrap();
    assert!(
        again
            .clients
            .iter()
            .all(|c| c.environment.iter().all(|(k, _)| k != "OSC7577_TOKEN"))
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a respawn whose reporter is the pane's own process still fires the
/// resume hook: the records are read before the old process is hung up.
#[test]
fn respawn_of_a_pane_whose_own_process_reported_fires_the_resume_hook() {
    let dir = temp_dir("rown");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["set", "-s", "vtmux-program-resume", "on"]);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    ok(
        &mut a,
        &dir,
        &[
            "set-hook",
            "-g",
            "vtmux-pane-program-resume",
            "set -g @fired yes",
        ],
    );
    let p = vtmux_core::ids::PaneId(0);
    let token = resume_token(&a, p).unwrap();
    let pid = u32::try_from(a.model.panes[&p].pid).unwrap();
    a.pane_input(p, &resume_report_from(pid, &token, &["nvim"]), false);
    assert_eq!(resume_records(&a, p), 1);
    ok(
        &mut a,
        &dir,
        &["respawn-pane", "-k", "-t", "s:0.0", "cat", "-"],
    );
    run(&mut a, &dir, &["show", "-gv", "@fired"]);
    let out = run(&mut a, &dir, &["show", "-gv", "@fired"]);
    assert!(out.contains("\nyes\n"), "{out}");
    drop(a);
    let _ = std::fs::remove_dir_all(dir);
}

/// D35: a session `OSC7577_TOKEN` in an image does not survive an import
/// or the next export.
#[test]
fn an_imported_image_drops_a_session_resume_token() {
    let dir = temp_dir("rimport-sess");
    let mut a = server(&dir);
    ok(&mut a, &dir, &["new-session", "-d", "-s", "s", "cat", "-"]);
    let var = |n: &str, v: &str| snap::EnvVar {
        name: n.into(),
        value: Some(v.into()),
        hidden: false,
    };
    let b = rebuild_with(&a, &dir, |s| {
        for x in &mut s.sessions {
            x.environment.push(var("OSC7577_TOKEN", "old"));
            x.environment.push(var("KEEP", "k"));
        }
    });
    let sid = *b.model.sessions.keys().next().unwrap();
    let env = &b.model.sessions[&sid].env;
    assert_eq!(env.get("OSC7577_TOKEN"), None);
    assert_eq!(env.get("KEEP"), Some("k"));
    // Export strips too, whatever a session holds.
    let mut b = b;
    b.model
        .sessions
        .get_mut(&sid)
        .unwrap()
        .env
        .set("OSC7577_TOKEN", "x", false);
    let again = b.to_snapshot(snap::Meta::default()).unwrap();
    assert!(
        again
            .sessions
            .iter()
            .all(|x| x.environment.iter().all(|v| v.name != "OSC7577_TOKEN"))
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(dir);
}
