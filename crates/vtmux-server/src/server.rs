//! The server: one `mio` loop on one thread (D9) over the listening
//! socket, client connections, pane PTYs and signals.
//!
//! A client connects, sends `Hello` (argv, cwd, environment, tty), the
//! server parses and runs the argv as one batch, relays the batch's output
//! as `Stdout`/`Stderr` frames and ends with `Exit`. A client attached by
//! its command stays connected and is handed to the attach hooks
//! ([`Server::attach_client`], [`Server::on_client_input`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::os::unix::net::UnixListener as StdListener;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use mio::net::{UnixListener, UnixStream};
use mio::{Events, Interest, Poll, Token};
use signal_hook::consts::{SIGCHLD, SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
use signal_hook_mio::v1_0::Signals;
use vtmux_core::cmd::{self, CmdError, ConfigEnv};
use vtmux_core::error::EdgeError;
use vtmux_core::ids::{PaneId, SessionId, WindowId};
use vtmux_core::layout::{Geometry, Layout as CoreLayout, WindowPanes};
use vtmux_core::options::{Defaults, OptionValue, OptionsStore, TreeId, Value};
use vtmux_core::protocol::{self, ClientMsg, Hello, ProtocolError, ServerMsg, Speaks};
use vtmux_vt::{PaneTerm, TermEvent};

use crate::alerts;
use crate::commands::{self, After, Item};
use crate::environ::Environ;
use crate::format_ctx::{ClientView, Ctx, ServerInfo};
use crate::model::{Model, Pane, Session, Window};
use crate::names::parse_window_name;
use crate::pane_io::{PaneIo, ReadResult};
use crate::sys;
use crate::target::Origin;
use crate::wait::WaitChannels;

const LISTENER: Token = Token(0);
const SIGNALS: Token = Token(1);
/// Client tokens start here; pane tokens are `PANE_BASE + pane id`.
const CLIENT_BASE: usize = 1 << 32;
/// Client IDs wrap here (skipping the live ones): a popup's token is
/// `POPUP_BASE + client id`, which must stay below `CLIENT_BASE`.
const CLIENT_ID_SPAN: usize = CLIENT_BASE - crate::popup::POPUP_BASE;
const PANE_BASE: usize = 16;
/// Tokens of the PTYs a live upgrade's last resort holds
/// (`resume::Server::hold`): `HELD_BASE + index in held`, above any
/// client's.
const HELD_BASE: usize = 1 << 48;

/// A pane read shorter than this with nothing more waiting ends the
/// pane's burst ([`Server::pane_readable`]): a quarter of a pty's 4 KB
/// line discipline buffer, which a flooding program fills.
const SHORT_READ: usize = 1024;

/// `NAME_INTERVAL` (tmux.h:119): automatic-rename runs at most this often.
const NAME_INTERVAL: Duration = Duration::from_millis(500);
/// How long a client told to go may take to read the rest of its output
/// (`server_client_start_exit_timer`, server-client.c:2365).
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a pane no client shows keeps its screen view after its last
/// output ([`Server::release_hidden_screens`]).
const HIDDEN_VIEW_IDLE: Duration = Duration::from_secs(1);
/// How long after input was written to a pane its output is treated as an
/// interactive echo and bypasses [`crate::render::FRAME_INTERVAL`] pacing.
const INPUT_ECHO_WINDOW: Duration = Duration::from_millis(50);

pub mod resume;
pub mod snapshot;
pub mod upgrade;

pub use resume::{check_snapshot, resume};

/// A connected client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub usize);

/// How the server was started.
#[derive(Clone, Debug, Default)]
pub struct ServerConfig {
    /// `-f` files, or tmux's default search list when none was given.
    pub config_files: Vec<PathBuf>,
    /// The files came from the default list: a missing one is not an error
    /// (`cfg_quiet`, tmux.c).
    pub config_quiet: bool,
    /// The client's environment, which becomes the global environment
    /// (tmux.c:417-421).
    pub environ: Vec<(String, String)>,
    /// The starting client's working directory (`PWD` in the global
    /// environment).
    pub cwd: Option<PathBuf>,
    /// The socket is the default `-L` one, not `-S` (`CLIENT_DEFAULTSOCKET`):
    /// it decides the permissions SIGUSR1 recreates it with.
    pub default_socket: bool,
    /// A live upgrade's dry run (`server/resume.rs`): the server is built
    /// to prove the snapshot rebuilds, never run, and leaves nothing
    /// behind (no shim).
    pub dry_run: bool,
    /// The path the server was started as ([`upgrade::start_binary`]):
    /// what `vtmux-upgrade` without `-b` resolves (live-upgrade spec,
    /// decision 22).
    pub binary: Option<PathBuf>,
    /// Where to write the debug log (GitHub issue #9). `None` leaves
    /// debug logging off with no file created and SIGUSR2 ignored; `Some`
    /// starts enabled and SIGUSR2 toggles it.
    pub debug_log: Option<PathBuf>,
}

/// How much of a client's socket is read in one loop turn. A client typing
/// a flood (a paste, `cat /dev/zero` as its terminal) has the rest read on
/// the next turns, after the other events, so commands and pane output are
/// not starved: tmux reads a client's terminal once per libevent callback
/// (tty.c `tty_read_callback`: `evbuffer_read`, at most `EVBUFFER_MAX_READ`,
/// 4 KB in libevent 2.1) and runs the other handlers between reads. About
/// one `Input` frame (the client reads its terminal 4 KB at a time).
const CLIENT_READ_BUDGET: usize = 4 * 1024 + 64;

/// Whether every event of a poll is a client socket that became readable,
/// nothing else (not writable, not closed): the only events an
/// acknowledgement-only turn has ([`Server::ack_turn_is_quiet`]).
fn events_are_client_reads(events: &Events) -> bool {
    !events.is_empty()
        && events.iter().all(|e| {
            matches!(e.token(), Token(t) if (CLIENT_BASE..HELD_BASE).contains(&t))
                && e.is_readable()
                && !e.is_writable()
                && !e.is_read_closed()
        })
}

/// The options a pane's output is parsed under ([`Server::pane_input`]).
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent pane input parse options, each read from its own option"
)]
#[derive(Clone, Copy)]
struct PaneInputOptions {
    /// DECRQSS / DECRQM 12 fall back to the pane's `cursor-style`
    /// (input.c:1666-1680, 2590-2600).
    cursor_style: u8,
    input_buffer: i64,
    extended_keys: vtmux_vt::ExtendedKeys,
    kitty_keys: bool,
    scroll_on_clear: bool,
    allow_set_title: bool,
    inband_resize: bool,
    program_status: bool,
}

/// [`PaneInputOptions`] per pane, read again once any option changed
/// ([`vtmux_core::options::OptionsStore::generation`]): eight lookups for
/// every read of a pane were a tenth of an agent pane's server time.
#[derive(Default)]
struct PaneInputCache {
    generation: u64,
    panes: BTreeMap<PaneId, PaneInputOptions>,
}

impl PaneInputCache {
    fn get(&mut self, model: &crate::model::Model, p: PaneId) -> PaneInputOptions {
        let generation = model.options.generation();
        if self.generation != generation {
            self.generation = generation;
            self.panes.clear();
        }
        *self.panes.entry(p).or_insert_with(|| {
            let pane = TreeId::Pane(p);
            PaneInputOptions {
                cursor_style: u8::try_from(model.number_option(pane, "cursor-style")).unwrap_or(0),
                input_buffer: model.number_option(TreeId::Server, "input-buffer-size"),
                extended_keys: model.extended_keys(),
                kitty_keys: model.kitty_keys(),
                scroll_on_clear: model.number_option(pane, "scroll-on-clear") != 0,
                allow_set_title: model.number_option(pane, "allow-set-title") != 0,
                inband_resize: model.number_option(TreeId::Server, "vtmux-inband-resize") != 0,
                program_status: model.number_option(TreeId::Server, "vtmux-program-status") != 0,
            }
        })
    }
}

/// Keys a waiting live upgrade gave back to a client's input (live-upgrade
/// spec, *Sequence*, step 1), each as it was decoded: the first `whole`
/// `Input` frames of `inbuf` are one key each, and the `held` after them the
/// bytes the decoder held, waiting since `since`. So they decode again as
/// the keys they were, however late they are read: an ESC whose wait ran
/// out is Escape again, not the Meta of the next key.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GivenBack {
    pub(crate) whole: usize,
    pub(crate) held: usize,
    pub(crate) since: Option<Instant>,
}

impl GivenBack {
    /// How the next `Input` frame read is to be taken.
    fn next(&mut self) -> Fed {
        if self.whole > 0 {
            self.whole -= 1;
            return Fed::Whole;
        }
        match self.since {
            Some(since) if self.held > 0 => {
                self.held -= 1;
                Fed::Held(since)
            }
            _ => Fed::Read,
        }
    }
}

/// How the bytes of an `Input` frame came ([`GivenBack`]).
#[derive(Clone, Copy, Debug)]
enum Fed {
    /// Read from the client now.
    Read,
    /// One key given back.
    Whole,
    /// Bytes the decoder held, waiting since then.
    Held(Instant),
}

impl Fed {
    /// The events in `bytes`, come as `self` says, and in what `decoder`
    /// holds.
    fn decode(
        self,
        decoder: &mut crate::input::Decoder,
        bytes: &[u8],
        now: Instant,
    ) -> Vec<(crate::input::Event, Vec<u8>)> {
        match self {
            Self::Read => decoder.take_in(bytes, now),
            Self::Whole => decoder.take_whole(bytes, now),
            Self::Held(since) => {
                decoder.feed_held(bytes, since);
                decoder.drain_with_bytes(now)
            }
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-client states"
)]
pub(crate) struct Client {
    stream: UnixStream,
    inbuf: Vec<u8>,
    /// Messages not yet written to the socket, oldest first.
    out: Outbox,
    /// The socket is in the poll set for WRITABLE too (output is left).
    writable_armed: bool,
    /// A frame was held back (unacknowledged frames, pacing, a blocked
    /// terminal): its acknowledgement must bring a render.
    frame_owed: bool,
    /// Frames sent but not yet written to the client's terminal.
    unacked: Unacked,
    /// Exit has been queued; close once the output is flushed.
    pub(crate) closing: bool,
    /// `c->exit_timer` (server-client.c:2361-2387): when a closing client
    /// whose output has not drained is looked at again.
    exit_deadline: Option<Instant>,
    /// A write to the socket failed (the peer is gone): lost at the next
    /// turn's [`Server::exit_timers`], not inside the command that wrote,
    /// as tmux finds a peer's error only in its event loop (proc.c
    /// `proc_event_cb`), after the command ran to its end.
    write_failed: bool,
    /// When the socket last took a byte, for the exit timer.
    last_write: Instant,
    /// `CLIENT_DEAD` (server-client.c:491): being dropped. Nothing more is
    /// sent to it, and a second drop (from a write that fails while its
    /// own lost-client hooks run) does nothing.
    pub(crate) dead: bool,
    /// `CLIENT_SUSPENDED` (`suspend-client`): the terminal is the shell's
    /// until the client sends `Wakeup`. Nothing is drawn, the client sizes
    /// no window and is not listed, but it keeps its session.
    pub(crate) suspended: bool,
    /// Suspended by `suspend-client` (the client stopped itself), not
    /// locked: a detach reaches it before its `Wakeup`.
    pub(crate) stopped: bool,
    /// The connecting process's uid and gid (`getpeereid`, proc.c:331),
    /// checked against the server's access list.
    peer: Option<(u32, u32)>,
    pub(crate) hello: Option<Hello>,
    /// Which frames the client reads: a control client of another
    /// protocol version is sent the frozen ones only (protocol module
    /// docs).
    speaks: Speaks,
    pub(crate) attached: Option<SessionId>,
    /// Control mode (`-C`) state; `None` for terminal and command clients.
    pub(crate) control: Option<crate::control::ControlState>,
    /// `c->activity_time` as a model activity stamp: set when the client
    /// connects (server-client.c:289), bumped by its keys (1467).
    pub(crate) activity: u64,
    /// `c->activity_time` and `c->creation_time` in epoch seconds, for
    /// `#{client_activity}` / `#{client_created}`.
    pub(crate) activity_secs: i64,
    pub(crate) created_secs: i64,
    /// `CLIENT_FOCUSED`: set at creation, cleared by a focus-out report.
    pub(crate) focused: bool,
    /// Key table state (`c->keytable`, `CLIENT_REPEAT`, `c->last_key`,
    /// `c->repeat_timer`).
    pub(crate) keys: crate::key_dispatch::ClientKeys,
    /// `c->last_session`.
    pub(crate) last_session: Option<SessionId>,
    /// `CLIENT_ATTACHED`: client-detached fires when it goes.
    pub(crate) was_attached: bool,
    /// The session it was last in, for the client-detached payload
    /// (`cmd_find_from_client` on a client whose session went NULL finds
    /// the best session; tmux keeps `c->session` until the client is
    /// lost, server-client.c:2733).
    pub(crate) left_session: Option<SessionId>,
    /// The status lines as drawn, the message shown over them, and their
    /// redraw flag and timers (`c->status`, `c->message_string`).
    pub(crate) status: crate::render::status::StatusLine,
    /// Frame bytes sent to the client (`c->written`).
    pub(crate) written: usize,
    pub(crate) pasting: bool,
    /// What the first `Input` frames of `inbuf` are, when a waiting live
    /// upgrade gave keys back to them ([`GivenBack`]).
    pub(crate) given_back: GivenBack,
    /// Mouse drag, click and outer-mode state (`c->tty.mouse_*`).
    pub(crate) mouse: crate::mouse::ClientMouse,
    /// The terminal's cursor style and colour as last written.
    pub(crate) cursor: crate::outer_cursor::OuterCursor,
    pub(crate) decoder: crate::input::Decoder,
    pub(crate) caps: Option<crate::render::Caps>,
    /// The client's terminal once attached (`tty_open`): its features and
    /// capabilities after `terminal-features` and `terminal-overrides`.
    pub(crate) term: Option<std::rc::Rc<vtmux_core::term_features::Term>>,
    /// `terminal-features` and `terminal-overrides` as `term` was opened
    /// with: a snapshot opens it again from these, not from the options
    /// now (D27).
    pub(crate) term_options: (Vec<String>, Vec<String>),
    /// The hello's environment (`c->environ`), shared with every
    /// [`ClientView`] of the client instead of copied into each.
    pub(crate) environ: std::rc::Rc<[(String, String)]>,
    pub(crate) compositor: crate::render::Compositor,
    /// The scene and composed rows of the client's last frame, reused
    /// where nothing under them changed.
    pub(crate) window_cache: crate::render::WindowCache,
    /// `DCS tmux;` payloads for the terminal, written after this tick's
    /// frame (`tty_cmd_rawstring`).
    pub(crate) passthrough: Vec<u8>,
    /// How its desktop notifications are limited (spec D30).
    pub(crate) notified: crate::notify::Limit,
    /// Notifications waiting for this turn's passthrough write, each with
    /// where in `passthrough` it goes (they keep their order among its
    /// payloads). The write asks `notified` for each: one dropped with the
    /// passthrough, as a blocked client's is, never used a slot.
    pub(crate) notifications: Vec<(usize, vtmux_vt::Notification)>,
    /// D33: what its terminal holds of vtmux's images.
    pub(crate) graphics: crate::render::graphics::ClientGraphics,
    /// The command a status-line prompt answers to (`c->prompt`'s
    /// callbacks); the prompt itself is in `status`.
    pub(crate) prompt_owner: Option<crate::open_prompt::Owner>,
    /// The popup over the client's screen (`c->overlay_data` with
    /// `popup_draw_cb`).
    pub(crate) popup: Option<crate::popup::Popup>,
    /// `c->flags` the commands can change (`switch-client -r`,
    /// `refresh-client -f`).
    pub(crate) flags: crate::client_flags::ClientFlags,
    /// `TTY_OSC52QUERY`: a clipboard query (`refresh-client -l`) is out
    /// until this instant, and its reply becomes a paste buffer.
    pub(crate) clipboard_query: Option<Instant>,
    /// What its terminal reported: colours and theme.
    pub(crate) reported: crate::term_queries::Reported,
    /// `tty->xpixel`, `tty->ypixel`: a cell's width and height in pixels,
    /// 0 while unknown (`#{client_cell_width}`, `#{client_cell_height}`).
    pub(crate) cell_pixels: (u32, u32),
    /// `c->title`: the last title written to the terminal, so an
    /// unchanged one is not written again.
    title: Option<String>,
    /// `c->path`: the last working directory written to the terminal
    /// (`set-titles`, OSC 7), likewise.
    path: Option<String>,
    /// The title the terminal shows from this client's output: the last
    /// written by `set-titles` or by a pane's passthrough (an OSC 0 or 2
    /// in a `DCS tmux;` payload). A re-attach after a live upgrade gives
    /// it again, as the re-executing client's teardown popped it (CSI 23
    /// t) where tmux, with no upgrade, would have left it.
    pub(crate) terminal_title: Option<String>,
    /// `c->progress_bar`: the progress bar last passed to the terminal,
    /// so an unchanged one is not passed again.
    progress_bar: vtmux_vt::ProgressBar,
    /// The terminal's replies that changed its features, in order: a
    /// snapshot replays them onto the terminal opened again (D27).
    pub(crate) term_replies: Vec<snapshot::TermReply>,
    /// Between connections across a live upgrade (`upgrade.rs`,
    /// decision 21): drawn nothing until it re-attaches.
    pub(crate) reattach: Option<upgrade::Reattach>,
    /// The part of its current window the client shows (`tty->oox` ...,
    /// [`crate::view`]).
    pub(crate) view: crate::view::View,
    /// `c->pan_window`, `pan_ox`, `pan_oy`: a view panned by
    /// `refresh-client`.
    pub(crate) pan: Option<crate::view::Pan>,
}

impl Client {
    /// `server_client_update_theme_colours` (server-client.c:1274): the
    /// theme colours follow the terminal's theme
    /// ([`crate::render::Caps::light_theme`]).
    pub(crate) fn update_theme(&mut self) {
        let light = self.reported.light();
        if let Some(caps) = self.caps.as_mut() {
            caps.light_theme = light;
        }
    }

    /// Bytes queued for the socket and not yet written: a control
    /// client's `EVBUFFER_LENGTH(cs->write_event->output)`.
    pub(crate) fn unwritten(&self) -> usize {
        self.out.bytes
    }

    /// A client just accepted on `stream`, at model activity `activity`.
    fn new(stream: UnixStream, activity: u64) -> Self {
        let peer = {
            use std::os::fd::AsFd;
            sys::user::peer_ids(stream.as_fd())
        };
        Self {
            peer,
            stream,
            inbuf: Vec::new(),
            out: Outbox::default(),
            writable_armed: false,
            frame_owed: false,
            unacked: Unacked::default(),
            closing: false,
            exit_deadline: None,
            write_failed: false,
            last_write: Instant::now(),
            dead: false,
            suspended: false,
            stopped: false,
            hello: None,
            speaks: Speaks::Full,
            attached: None,
            control: None,
            activity,
            activity_secs: now_epoch(),
            created_secs: now_epoch(),
            focused: true,
            keys: crate::key_dispatch::ClientKeys::default(),
            last_session: None,
            was_attached: false,
            left_session: None,
            status: crate::render::status::StatusLine::default(),
            prompt_owner: None,
            popup: None,
            flags: crate::client_flags::ClientFlags::default(),
            clipboard_query: None,
            reported: crate::term_queries::Reported::default(),
            cell_pixels: (0, 0),
            title: None,
            path: None,
            terminal_title: None,
            progress_bar: vtmux_vt::ProgressBar::default(),
            term_replies: Vec::new(),
            written: 0,
            pasting: false,
            given_back: GivenBack::default(),
            mouse: crate::mouse::ClientMouse::default(),
            cursor: crate::outer_cursor::OuterCursor::default(),
            decoder: crate::input::Decoder::default(),
            caps: None,
            term: None,
            term_options: (Vec::new(), Vec::new()),
            environ: std::rc::Rc::from([]),
            compositor: crate::render::Compositor::default(),
            window_cache: crate::render::WindowCache::default(),
            passthrough: Vec::new(),
            notified: crate::notify::Limit::default(),
            notifications: Vec::new(),
            graphics: crate::render::graphics::ClientGraphics::default(),
            reattach: None,
            view: crate::view::View::default(),
            pan: None,
        }
    }
}

/// What a queued message is, for what may be dropped when the client is
/// told to exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutKind {
    /// A control client's `%output` line: tmux keeps pane output in
    /// blocks it has not written yet and drops them at exit
    /// (control.c `control_discard`).
    PaneOutput,
    /// The `Exit` or `Exec` that tells the client to go: never dropped.
    Last,
    /// Anything else.
    Other,
}

/// One encoded message and how much of it the socket has taken.
#[derive(Debug)]
struct Queued {
    bytes: Vec<u8>,
    written: usize,
    kind: OutKind,
}

/// A client's unwritten messages. Kept as messages, not one byte stream,
/// so whole messages can be dropped without cutting one in half.
#[derive(Debug, Default)]
struct Outbox {
    queue: std::collections::VecDeque<Queued>,
    /// Bytes not yet written, over the whole queue.
    bytes: usize,
}

impl Outbox {
    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn push(&mut self, bytes: Vec<u8>, kind: OutKind) {
        self.bytes += bytes.len();
        self.queue.push_back(Queued {
            bytes,
            written: 0,
            kind,
        });
    }

    /// `data` onto the last message when that is an unwritten
    /// [`ServerMsg::Stdout`] of the same kind with room: whether it went.
    fn extend_stdout(&mut self, data: &[u8], kind: OutKind) -> bool {
        let Some(last) = self
            .queue
            .back_mut()
            .filter(|q| q.written == 0 && q.kind == kind)
        else {
            return false;
        };
        if !protocol::extend_stdout(&mut last.bytes, data, protocol::MAX_FRAME / 2) {
            return false;
        }
        self.bytes += data.len();
        true
    }

    /// Drop every message not yet started that `drop` picks; a message
    /// part-written stays, or the stream would be corrupt.
    fn discard(&mut self, drop: impl Fn(OutKind) -> bool) {
        self.queue.retain(|q| q.written != 0 || !drop(q.kind));
        self.bytes = self.queue.iter().map(|q| q.bytes.len() - q.written).sum();
    }

    /// Write what the socket takes: `Ok(true)` if it took anything.
    fn write_to(&mut self, stream: &mut UnixStream) -> io::Result<bool> {
        let mut progress = false;
        while !self.queue.is_empty() {
            let slices: Vec<io::IoSlice<'_>> = self
                .queue
                .iter()
                .take(64)
                .map(|q| io::IoSlice::new(&q.bytes[q.written..]))
                .collect();
            let mut n = match stream.write_vectored(&slices) {
                Ok(0) => return Ok(progress),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(progress),
                Err(e) => return Err(e),
            };
            progress = true;
            self.bytes -= n;
            while n > 0 {
                let front = self.queue.front_mut().expect("written past the queue");
                let left = front.bytes.len() - front.written;
                if n >= left {
                    n -= left;
                    self.queue.pop_front();
                } else {
                    front.written += n;
                    n = 0;
                }
            }
        }
        Ok(progress)
    }
}

/// Frame bytes the client has not yet written to its terminal: in
/// `out`, the socket, or the client's own buffer. This is the queue
/// `tty_block_maybe` measures (tty.c:219-245, `tty->out`); `out` alone
/// would miss the buffers in front of a slow terminal.
#[derive(Default)]
struct Unacked {
    /// Encoded size of each unacknowledged frame, oldest first.
    frames: std::collections::VecDeque<usize>,
    /// Frames sent before the oldest in `frames`.
    acked: u64,
    bytes: usize,
}

impl Unacked {
    fn sent(&mut self, len: usize) {
        self.frames.push_back(len);
        self.bytes += len;
    }

    /// The client has written the first `seq` frames.
    fn ack(&mut self, seq: u64) {
        while self.acked < seq {
            let Some(len) = self.frames.pop_front() else {
                break;
            };
            self.bytes -= len;
            self.acked += 1;
        }
    }
}

/// What a new pane needs ([`Server::spawn_pane`]).
#[derive(Debug)]
pub struct PaneSpawn<'a> {
    pub pane: PaneId,
    pub window: WindowId,
    /// The session whose environment, options and ID the pane gets.
    pub session: SessionId,
    pub session_env: &'a Environ,
    /// The session's control characters ([`Session::control_chars`]).
    pub control_chars: Option<&'a [u8]>,
    /// `-e NAME=value` for this pane only (split-window).
    pub extra_env: &'a [String],
    /// The command client's `PATH` (spawn.c:418-424).
    pub client_path: Option<&'a str>,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// The pane's rectangle; its size is the PTY's.
    pub rect: Geometry,
    /// Its window's cell size in pixels (`w->xpixel`, `w->ypixel`), which
    /// times the size is the PTY's in pixels (spawn.c:451-452).
    pub cell_pixels: (u32, u32),
    /// respawn-pane keeps the pane's shell (spawn.c:422-428); otherwise
    /// it comes from `default-shell`.
    pub shell: Option<PathBuf>,
    /// `SPAWN_EMPTY`: no process; the pane only shows what is written to
    /// it (`display-message -I`, `split-window -I`).
    pub empty: bool,
}

/// An empty pane's screen modes (spawn.c:460-462): no cursor, and a line
/// feed also returns the carriage (`MODE_CRLF`).
pub(crate) fn empty_pane_modes(term: &mut vtmux_vt::PaneTerm) {
    term.feed(b"\x1b[?25l");
    term.set_crlf(true);
}

/// The cause a [`Server::spawn_pane`] failure gives: `fork failed:` and
/// C's `strerror` text (spawn.c:480), without Rust's ` (os error N)`.
#[must_use]
pub fn spawn_failed(e: &io::Error) -> String {
    format!("fork failed: {}", vtmux_core::error::strerror(e))
}

/// Hang up a pane's live process: close its master, then SIGHUP its
/// process group, in that order (window.c `window_pane_destroy` and
/// spawn.c:324 close the master and leave the signal to the kernel).
///
/// Signalled first, the process can start exiting before the master
/// closes, so the close is the PTY's last and frees its minor while the
/// old session leader is still tearing its controlling terminal down (XNU
/// `kern_exit.c` `proc_exit` closes the descriptors, then revokes the
/// terminal). A PTY made right then gets that minor (the lowest free one,
/// `tty_ptmx.c` `ptmx_clone`): on macOS a `respawn-pane -k` got its old tty
/// back in 1 of 5 cycles (tmux: 1 in 200), and a macOS 15 CI runner failed
/// one with `fork failed: Device not configured` (ENXIO). Closed first, the
/// slave stays open in the old process until it exits, so the minor stays
/// taken; [`Server::respawn_pane`] goes further and makes the new PTY
/// before the old master closes.
fn hang_up(io: PaneIo, pid: i32) {
    drop(io);
    // A pid <= 0 would name no process or a group: signal nothing.
    if let Some(pid) = Some(pid)
        .filter(|&p| p > 0)
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::HUP);
    }
}

/// The client's `PATH`, if it sent one.
#[must_use]
pub fn client_path(env: &[(String, String)]) -> Option<&str> {
    env.iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
}

/// What a new session needs ([`Server::create_session`]).
#[derive(Debug)]
pub struct NewSession {
    pub name: Option<String>,
    pub window_name: Option<String>,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub client_env: Vec<(String, String)>,
    /// `-e NAME=value`.
    pub extra_env: Vec<String>,
    /// Copy `update-environment` variables from the client.
    pub update_env: bool,
    /// `-x`/`-y` given: the session's `default-size`.
    pub default_size: Option<(u32, u32)>,
    /// The window's cell size in pixels, 0 for tmux's default.
    pub cell_pixels: (u32, u32),
    /// `-t`: the session group to join.
    pub group: Option<NewGroup>,
    /// The attaching client's terminal control characters
    /// ([`Session::control_chars`]).
    pub control_chars: Option<Vec<u8>>,
}

/// The group a new session joins (cmd-new-session.c:143-160, 313-327).
#[derive(Debug)]
pub struct NewGroup {
    /// The group's name, which is also the prefix of a generated session
    /// name.
    pub name: String,
    /// The session the target named, grouped with it first if it is in
    /// no group yet.
    pub with: Option<SessionId>,
}

/// What a new window needs ([`Server::new_window`]).
#[derive(Debug)]
pub struct NewWindow<'a> {
    pub session: SessionId,
    /// The index asked for; `None` is the first free one from base-index.
    pub index: Option<u32>,
    /// `-k`: replace the window at `index`.
    pub kill: bool,
    /// `-d`: do not make it current.
    pub detached: bool,
    pub name: Option<String>,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub extra_env: &'a [String],
    pub client_path: Option<&'a str>,
    /// The target client (`sc->tc`): it sizes the window and becomes its
    /// latest client (spawn.c:192-202).
    pub client: Option<ClientId>,
    /// `SPAWN_EMPTY`: its pane runs nothing.
    pub empty: bool,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent server state flags"
)]
pub struct Server {
    pub model: Model,
    pub info: ServerInfo,
    pub global_env: Environ,
    /// The theme colours last worked out ([`crate::render::window::Source::theme`]).
    pub(crate) themes: crate::render::window::ThemeCache,
    /// The options [`Self::pane_input`] reads, per pane.
    pane_input_options: PaneInputCache,
    /// Counts what can change a frame: client messages other than
    /// `FrameAck`, clients dropped, pane output, commands run
    /// ([`Self::ack_turn_is_quiet`]).
    pub(crate) turn_work: u64,
    /// [`Self::turn_work`] when the clients were last rendered.
    rendered_work: u64,
    /// Counts work other than pane output (`pane_input` / `sync_timers`):
    /// commands, non-`FrameAck` client messages, client drops, signals, and
    /// pane exits. When equal to [`Self::rendered_non_pane_work`] and
    /// [`Self::dirty_pane_windows`] is non-empty, idle bystander clients
    /// viewing other windows can skip [`Self::render_client`].
    pub(crate) non_pane_work: u64,
    /// [`Self::non_pane_work`] when the clients were last rendered.
    rendered_non_pane_work: u64,
    /// Windows whose panes received output (`pane_input` or `sync_timers`)
    /// since the last [`Self::render_clients`].
    dirty_pane_windows: BTreeSet<WindowId>,
    pub(crate) styles: crate::render::window::StyleCache,
    /// The counter of OSC 8 links' external ids (tmux's
    /// `hyperlinks_next_external_id`), shared with every pane and popup
    /// terminal and every theme.
    pub(crate) link_numbers: vtmux_vt::LinkNumbers,
    /// `kill-server` ran: exit once replies are out.
    pub shutdown: bool,
    /// Nesting of `source-file`: with no client (cmd-source-file.c
    /// `cmd_source_file_depth`) and per client (`c->source_file_depth`).
    pub source_depths: BTreeMap<Option<ClientId>, usize>,
    /// Errors from config files, shown to the first client
    /// (cfg.c `cfg_add_cause`).
    pub causes: Vec<String>,
    pub(crate) socket: PathBuf,
    pub(crate) poll: Poll,
    /// `None` once the server is exiting: a client that connects then is
    /// refused, not reset (`no server running`, client.c:291-295).
    listener: Option<UnixListener>,
    signals: Signals,
    pub(crate) clients: BTreeMap<ClientId, Client>,
    /// D33: the numbering of panes' images for the clients, and this
    /// turn's pane graphics (`None` while no pane has any).
    graphics_ids: crate::render::graphics::Ids,
    graphics_tick: Option<Rc<crate::render::graphics::Tick>>,
    /// Common phase for per-client `status-interval` timers so clients with
    /// the same interval wake on the same turn and share status drawings.
    status_epoch: Instant,
    /// Tests: every client draws alone ([`crate::render::share`] off).
    #[cfg(test)]
    pub(crate) sharing: crate::render::share::Sharing,
    /// Tests: how many times [`Server::program_status_focus_scan`] ran.
    #[cfg(test)]
    pub(crate) focus_scans: usize,
    next_client: usize,
    /// The last command number handed out (cmd-queue.c `cmdq_next`'s
    /// static `number`): every fired command takes one.
    pub(crate) cmd_number: u32,
    config: ServerConfig,
    config_loaded: bool,
    /// `cfg_finished`: the startup config has run.
    pub(crate) cfg_finished: bool,
    /// `cfg_client` (the client that started the server, whose directory
    /// jobs use while the config loads) and `cfg_item` (its waiting step).
    pub(crate) cfg_client: Option<ClientId>,
    pub(crate) cfg_wait: Option<crate::cmdq::StepId>,
    /// Every command queue (cmd-queue.c).
    pub(crate) cmdq: crate::cmdq::Cmdq,
    /// Keys a command handed to a client go in after this step
    /// (`server_client_handle_key_after`).
    pub(crate) key_after: Option<crate::cmdq::StepId>,
    /// Running jobs and pending timers (job.c `all_jobs`).
    pub(crate) jobs: crate::jobs::Jobs,
    /// Panes that still had output when their read budget ran out. mio is
    /// edge-triggered, so they are read again on the next turn instead of
    /// waiting for an event that will not come.
    backlog: std::collections::BTreeSet<PaneId>,
    /// Windows where a cursor moved since the last frames, whose views are
    /// worked out again before the next ([`Self::update_moved_offsets`]).
    pub(crate) offset_due: std::collections::BTreeSet<WindowId>,
    /// Pane output some control client has not been sent yet.
    pub(crate) control_streams: crate::control_queue::Streams,
    /// Whether the last full [`Self::pane_reads`] sweep left any pane held
    /// for a control client. Keeps `pane_reads` running after the last
    /// control client drops so held panes resume reading immediately.
    any_pane_held: bool,
    /// Panes whose output this turn arrived shortly after input was written
    /// to them ([`INPUT_ECHO_WINDOW`]): a key's echo, not streaming output.
    /// A frame that shows one is not paced ([`crate::render::FRAME_INTERVAL`]).
    burst_started: std::collections::BTreeSet<PaneId>,
    /// Panes that produced non-interactive PTY output this turn (not in the
    /// backlog and outside [`INPUT_ECHO_WINDOW`]): paced by
    /// [`crate::render::FRAME_INTERVAL`] so high-rate small writes coalesce.
    output_burst: std::collections::BTreeSet<PaneId>,
    /// Panes that fired `pane-activity` this turn (`PANE_ACTIVITY`, cleared
    /// in `server_client_loop`, server-client.c:1940).
    activity_fired: std::collections::BTreeSet<PaneId>,
    /// Panes whose copy or view mode drew to the terminal this turn without
    /// a pane redraw ([`Self::with_mode`]): like a burst, the frame that
    /// shows it is not paced, and the program's synchronized output stays.
    pub(crate) mode_drawn: std::collections::BTreeSet<PaneId>,
    /// Command clients whose commands are done, with their exit codes:
    /// told after this turn's frames, as `server_client_loop` runs
    /// `server_client_check_exit` for a client after the redraws of the
    /// clients before it (server-client.c:1920-1927), and a command
    /// client is newer than the attached clients it changes.
    pending_exits: Vec<(ClientId, i32)>,
    /// Windows a lost client was looking at. tmux never looks at their
    /// focus again until something changes them (`server_client_lost` runs
    /// no `window_update_focus`), so [`Server::update_focus_all`] skips them.
    focus_stale: std::collections::BTreeSet<WindowId>,
    /// How many requests each client's terminal has yet to answer, over
    /// every pane's queue ([`crate::term_queries`]); a client with none has
    /// no entry.
    pub(crate) client_requests: BTreeMap<ClientId, usize>,
    /// `wait-for` channels.
    pub waits: WaitChannels,
    /// The file operation a parked batch waits for (file.c `client_file`).
    pub(crate) files: BTreeMap<ClientId, commands::file_io::FileOp>,
    /// Every key table (`key_tables`), the 3.8 defaults loaded at start.
    pub key_bindings: vtmux_core::keys::KeyBindings,
    /// Keys `send-keys -K` handed to a client, handled after the command
    /// (`server_client_handle_key_after`).
    pub(crate) injected_keys: Vec<(ClientId, crate::key_dispatch::KeyKind)>,
    /// The running command's formats (`command`, and a hook's
    /// `state->formats`: `hook`, `hook_*`), merged into its format trees
    /// (`cmdq_merge_formats`).
    pub(crate) cmd_formats: Vec<(String, String)>,
    /// Event sinks that come and go (`wait-for -E`).
    pub(crate) event_waits: Vec<crate::events::EventWait>,
    /// Every prompt type's history (prompt-history.c).
    pub(crate) prompt_history: crate::prompt_history::History,
    /// Closed popups' processes not yet reaped.
    pub(crate) orphans: Vec<i32>,
    /// The `#()` jobs formats have asked for (format.c `format_jobs` and
    /// each client's `c->jobs`); see [`crate::format_jobs`].
    pub(crate) format_jobs: std::rc::Rc<std::cell::RefCell<crate::format_jobs::FormatJobs>>,
    /// `cmdq_get_client(item)` of the command running now: the client whose
    /// jobs its formats use.
    pub(crate) cmd_client: Option<ClientId>,
    /// The control client whose lines read are running
    /// ([`Self::control_read`]): its output is written once they are done,
    /// in as few `Stdout` frames as fit, as tmux's evbuffer is written
    /// when the loop gets to it. Its exit is written at once.
    pub(crate) batching: Option<ClientId>,
    /// The running command's mouse event (`state->event.m`).
    pub(crate) cmd_mouse: Option<crate::mouse::MouseEvent>,
    /// Where idle compression got to ([`crate::compress`]).
    pub(crate) compress: crate::compress::Rotation,
    /// The `tmux` shim first on every child's `PATH` (D5); `None` if it
    /// could not be made. Dropped (and removed) when the server goes.
    pub(crate) shim: Option<crate::shim::Shim>,
    /// Each session's `lock-after-time` timer (`s->lock_timer`), armed by
    /// its activity while it has a client ([`Server::arm_lock_timer`]).
    lock_timers: BTreeMap<SessionId, Instant>,
    /// The monitor hooks' last values and timers (`set-hook -B`).
    pub(crate) hook_monitors: crate::control_subs::HookMonitors,
    /// Who may connect (server-acl.c, `server-access`).
    pub(crate) acl: crate::acl::Acl,
    /// This image's executable, open since it started: a live upgrade
    /// passes it on, so a failed resume switches back to this very file
    /// (`sys::upgrade::own_exe`). `None` in a dry run and on macOS.
    pub(crate) exe: Option<std::os::fd::OwnedFd>,
    /// Descriptors a live upgrade's last resort could not attach to any
    /// pane or client (`resume.rs`, `serve_held`): held open so that no
    /// pane's process loses its terminal. While any are held the server
    /// does not exit for want of sessions; `kill-server` and SIGTERM
    /// still end it.
    pub(crate) held: Vec<std::os::fd::OwnedFd>,
    /// Held PTYs with output still to discard when their read budget ran
    /// out: the backlog for [`Self::held`].
    held_backlog: std::collections::BTreeSet<usize>,
    /// Clients whose socket still had bytes when their read budget
    /// ([`CLIENT_READ_BUDGET`]) ran out: read again next turn, as
    /// [`Self::backlog`] is for panes.
    client_backlog: std::collections::BTreeSet<ClientId>,
    /// Panes with keys queued but not yet written ([`Self::write_pane`]):
    /// written together, one `write` for a burst of keys rather than one
    /// each, as tmux's `bufferevent_write` to the pane is written when the
    /// loop gets to it (window.c `window_pane_key`, input-keys.c:418).
    pane_writes: std::collections::BTreeSet<PaneId>,
    /// A live upgrade in its preflight ([`upgrade`]).
    pub(crate) upgrade: upgrade::Upgrade,
    /// The path the server was started as, carried across upgrades
    /// ([`ServerConfig::binary`]).
    pub(crate) start_binary: Option<PathBuf>,
    /// Server-side debug log (GitHub issue #9). `None` when not
    /// configured: SIGUSR2 is ignored and no file is ever opened.
    pub debug_log: Option<crate::debug_log::DebugLog>,
}

/// tmux.c `checkshell`: absolute, not tmux itself, executable.
#[must_use]
pub fn check_shell(shell: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = shell.as_os_str().as_bytes();
    if bytes.first() != Some(&b'/') {
        return false;
    }
    let base = shell
        .file_name()
        .map(std::os::unix::ffi::OsStrExt::as_bytes)
        .unwrap_or_default();
    if base == b"tmux" || base == b"vtmux" {
        return false;
    }
    rustix::fs::access(shell, rustix::fs::Access::EXEC_OK).is_ok()
}

/// tmux.c `getshell` (80-93): `$SHELL`, else the passwd shell, else
/// /bin/sh.
fn default_shell(env: &[(String, String)]) -> PathBuf {
    if let Some((_, s)) = env.iter().find(|(k, _)| k == "SHELL")
        && check_shell(Path::new(s))
    {
        return PathBuf::from(s);
    }
    if let Some(pw) = sys::user::current_user()
        && check_shell(&pw.shell)
    {
        return pw.shell;
    }
    PathBuf::from("/bin/sh")
}

use crate::model::now_epoch;

/// `find_home` (tmux.c:366-384).
pub(crate) fn find_home(env: &Environ) -> Option<PathBuf> {
    env.get("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| sys::user::current_user().map(|p| p.home))
}

/// The server's [`ConfigEnv`]: `$VAR` from the global environment, `~`
/// and `~user` through the passwd database (cmd-parse.y
/// `yylex_token_variable`, `yylex_token_tilde`), assignments into the
/// global environment, and `%if` conditions expanded over the model.
pub struct GlobalEnv<'a> {
    pub env: &'a mut Environ,
    model: &'a Model,
    info: &'a ServerInfo,
    /// `pi->c` and the state `cmd_find_from_client` finds for it
    /// (cmd-parse.y:206-212). `None` is a parse with no client
    /// (`cmd_parse_from_string(s, NULL)`): the best session.
    client: Option<(Origin, Option<ClientView>, std::rc::Rc<[ClientView]>)>,
}

impl<'a> GlobalEnv<'a> {
    /// A parse with no client (`cmd_parse_from_string(s, NULL)`).
    pub fn new(env: &'a mut Environ, model: &'a Model, info: &'a ServerInfo) -> Self {
        Self {
            env,
            model,
            info,
            client: None,
        }
    }

    /// A parse for `client` running from `origin` (`pi->c`), whose
    /// view and the attached clients come from [`Server::format_ctx`].
    #[must_use]
    pub fn for_client(
        mut self,
        origin: Origin,
        client: Option<ClientView>,
        clients: std::rc::Rc<[ClientView]>,
    ) -> Self {
        self.client = Some((origin, client, clients));
        self
    }
}

impl ConfigEnv for GlobalEnv<'_> {
    fn var(&self, name: &str) -> Option<String> {
        self.env.get(name).map(str::to_owned)
    }

    fn home(&self, user: Option<&str>) -> Option<String> {
        let path = match user {
            None => find_home(self.env)?,
            Some(u) => sys::user::user_named(u)?.home,
        };
        Some(path.to_string_lossy().into_owned())
    }

    fn set(&mut self, name: &str, value: &str, hidden: bool) {
        self.env.set(name, value, hidden);
    }

    /// `expanded` (cmd-parse.y:197-219): `cmd_find_from_client` for the
    /// parsing client, then `format_defaults` over that state.
    /// Expanded with `FORMAT_NOJOBS`: `#()` is empty.
    fn expand(&self, template: &str) -> String {
        let origin = self.client.as_ref().map(|c| c.0).unwrap_or_default();
        let found = crate::target::current(self.model, origin).unwrap_or_default();
        let mut ctx = Ctx::new(self.model, self.info, self.env, found);
        if let Some((_, client, clients)) = &self.client {
            ctx.client.clone_from(client);
            ctx.clients = std::rc::Rc::clone(clients);
        }
        vtmux_core::format::expand_str_nojobs(template, &ctx)
    }
}

/// The global environment a server started by `config`'s client begins
/// with: the client's, and its working directory as `PWD` (tmux.c:417-421).
/// Not the test hooks (`VTMUX_TEST_*`), which are for the server process
/// alone: a scenario that shows the environment can't see them.
fn global_environ(config: &ServerConfig) -> Environ {
    let mut env = Environ::from_pairs(
        config
            .environ
            .iter()
            .filter(|(k, _)| {
                !k.starts_with("VTMUX_TEST_") && k != crate::environ::TOKEN_VAR && k != "VTMUX_LOG"
            })
            .cloned(),
    );
    if let Some(cwd) = &config.cwd {
        env.set("PWD", &cwd.to_string_lossy(), false);
    }
    env
}

impl Server {
    /// Take over a bound listening socket.
    #[expect(clippy::too_many_lines, reason = "every field's start, one a line")]
    pub fn new(listener: StdListener, socket: PathBuf, config: ServerConfig) -> io::Result<Self> {
        let poll = Poll::new()?;
        let mut listener = UnixListener::from_std(listener);
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;
        // proc_set_signals (proc.c:244-276): PIPE, TSTP, TTIN, TTOU and QUIT
        // are ignored; the rest are handled in `on_signals`.
        sys::signal::ignore_job_control();
        let mut signals = Signals::new(sys::signal::HANDLED)?;
        poll.registry()
            .register(&mut signals, SIGNALS, Interest::READABLE)?;
        let global_env = global_environ(&config);
        let defaults = Defaults::from_env(
            default_shell(&config.environ)
                .to_string_lossy()
                .into_owned(),
            global_env.get("VISUAL").map(str::to_owned),
            global_env.get("EDITOR").map(str::to_owned),
        );
        let mut model = Model::default();
        model.options = OptionsStore::new(&defaults);
        let mut info = ServerInfo::new(socket.to_string_lossy().into_owned());
        info.config_files = config
            .config_files
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(",");
        model.format_base = Some(std::rc::Rc::new((info.clone(), global_env.clone())));
        let mut server = Self {
            model,
            info,
            global_env,
            themes: crate::render::window::ThemeCache::default(),
            pane_input_options: PaneInputCache::default(),
            turn_work: 0,
            rendered_work: 0,
            non_pane_work: 0,
            rendered_non_pane_work: 0,
            dirty_pane_windows: BTreeSet::new(),
            styles: crate::render::window::StyleCache::default(),
            link_numbers: vtmux_vt::LinkNumbers::default(),
            shutdown: false,
            source_depths: BTreeMap::new(),
            focus_stale: std::collections::BTreeSet::new(),
            client_requests: BTreeMap::new(),
            causes: Vec::new(),
            socket,
            poll,
            listener: Some(listener),
            signals,
            clients: BTreeMap::new(),
            graphics_ids: crate::render::graphics::Ids::default(),
            graphics_tick: None,
            status_epoch: Instant::now(),
            #[cfg(test)]
            sharing: crate::render::share::Sharing::On,
            #[cfg(test)]
            focus_scans: 0,
            next_client: 0,
            cmd_number: 0,
            debug_log: config
                .debug_log
                .clone()
                .map(crate::debug_log::DebugLog::new),
            config,
            config_loaded: false,
            cfg_finished: false,
            cfg_client: None,
            cfg_wait: None,
            cmdq: crate::cmdq::Cmdq::default(),
            key_after: None,
            jobs: crate::jobs::Jobs::default(),
            backlog: std::collections::BTreeSet::new(),
            offset_due: std::collections::BTreeSet::new(),
            control_streams: crate::control_queue::Streams::default(),
            any_pane_held: false,
            burst_started: std::collections::BTreeSet::new(),
            output_burst: std::collections::BTreeSet::new(),
            activity_fired: std::collections::BTreeSet::new(),
            mode_drawn: std::collections::BTreeSet::new(),
            pending_exits: Vec::new(),
            waits: WaitChannels::default(),
            files: BTreeMap::new(),
            key_bindings: vtmux_core::keys::KeyBindings::with_defaults(),
            injected_keys: Vec::new(),
            cmd_formats: Vec::new(),
            event_waits: Vec::new(),
            prompt_history: crate::prompt_history::History::default(),
            orphans: Vec::new(),
            format_jobs: std::rc::Rc::default(),
            cmd_client: None,
            batching: None,
            cmd_mouse: None,
            compress: crate::compress::Rotation::default(),
            shim: None,
            lock_timers: BTreeMap::new(),
            hook_monitors: crate::control_subs::HookMonitors::default(),
            acl: crate::acl::Acl::new(rustix::process::getuid().as_raw()),
            exe: None,
            held: Vec::new(),
            held_backlog: std::collections::BTreeSet::new(),
            client_backlog: std::collections::BTreeSet::new(),
            pane_writes: std::collections::BTreeSet::new(),
            upgrade: upgrade::Upgrade::default(),
            start_binary: None,
        };
        server.start_binary.clone_from(&server.config.binary);
        // A dry run rebuilds the server only to see that it can: it must
        // not touch the shim the running server's panes use.
        if !server.config.dry_run {
            server.shim = crate::shim::own_exe()
                .and_then(|exe| crate::shim::Shim::create(&server.socket, &exe).ok());
            server.exe = sys::upgrade::own_exe();
        }
        // server_start: the hourly tidy (server.c:157-172, `evtimer_add`).
        server.format_jobs_start_tidy();
        server.update_width_cache();
        // The parser's aliases are this server's (the default option).
        vtmux_core::cmd::set_command_aliases(server.array_option(TreeId::Server, "command-alias"));
        Ok(server)
    }

    /// Run until the server exits.
    pub fn run(&mut self) -> io::Result<()> {
        let mut events = Events::with_capacity(256);
        let mut full_turn = Instant::now();
        loop {
            self.flush_pane_writes();
            let timeout = self.next_timeout();
            match self.poll.poll(&mut events, timeout) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            let idle = events.is_empty()
                && self.backlog.is_empty()
                && self.held_backlog.is_empty()
                && self.client_backlog.is_empty();
            // Woken only for a compression step: nothing else is due, so
            // the rest of the turn (a full render among it) would do
            // nothing a turn without compression would have done. The
            // periodic checks (window names) still get a turn every
            // NAME_INTERVAL.
            let now = Instant::now();
            if idle && !self.timers_due() && now < full_turn + NAME_INTERVAL {
                self.compress_turn(now, true);
                continue;
            }
            // A client still flooding input is read after the events, once
            // a turn like any other, not again for an event of its own.
            let backlogged = std::mem::take(&mut self.client_backlog);
            self.dispatch(&events, &backlogged);
            for id in backlogged {
                self.client_readable(id);
            }
            if now < full_turn + NAME_INTERVAL
                && events_are_client_reads(&events)
                && self.ack_turn_is_quiet()
            {
                continue;
            }
            full_turn = now;
            for p in std::mem::take(&mut self.backlog) {
                self.pane_readable(p, true);
            }
            for i in std::mem::take(&mut self.held_backlog) {
                self.held_readable(i);
            }
            self.expire_repeat(Instant::now());
            self.start_timers(Instant::now());
            self.click_timers(Instant::now());
            self.status_timers(Instant::now());
            self.model.alerts_timers(Instant::now());
            self.run_alerts();
            self.key_timers(Instant::now());
            self.jobs_timers(Instant::now());
            if self.any_pane_in_mode() {
                self.copy_refresh_timers(Instant::now());
                self.copy_drag_timers(Instant::now());
                self.clock_timers(Instant::now());
                self.panes_timers(Instant::now());
            }
            self.model.scrollbar_timers(Instant::now());
            self.sync_timers(Instant::now());
            self.request_timers(Instant::now());
            self.subs_timers(Instant::now());
            self.lock_timer_fire(Instant::now());
            self.exit_timers(Instant::now());
            self.reattach_timers(Instant::now());
            self.upgrade_answer_due();
            // Events from outside commands (a pane exiting, a client
            // leaving, a rename, alerts) reach their sinks before the
            // queues run the hooks they add.
            self.close_dropped();
            self.drain_events();
            self.cmdq_process();
            self.check_window_names();
            self.check_window_resizes();
            self.drain_events();
            self.cmdq_process();
            // server_client_loop (server-client.c:1945-1949).
            self.send_theme_updates();
            self.apply_redraws();
            if self.any_pane_in_mode() {
                self.tree_updates();
                self.switch_resizes();
                self.tree_draws();
            }
            self.render_and_exit();
            self.send_pane_resizes();
            // Full turns process timers/queues/rendering too; only the
            // early compression-only path above is a quiet turn.
            self.compress_turn(Instant::now(), false);
            self.control_buffers();
            self.pane_reads();
            self.control_tick();
            // A monitor hook set or removed this turn: its timer.
            self.hook_monitors_sync();
            // Last, once this turn's output is queued: a waiting upgrade.
            self.upgrade_turn(Instant::now());
            if self.wants_flush() {
                // server_loop / server_send_exit: release every waiter.
                for c in self.waits.flush() {
                    self.wake(c);
                }
                self.cmdq_process();
            }
            if self.shutdown {
                self.send_exit();
            }
            if self.should_exit() {
                self.exit_clients();
                return Ok(());
            }
        }
    }

    /// Whether a turn whose events were only reads of attached clients'
    /// sockets would render what every client already shows: since the
    /// clients were last rendered nothing that can change a frame happened
    /// ([`Self::turn_work`]: only `FrameAck`s came), nothing is due or
    /// waiting to be read, no client is owed a frame its acknowledgement
    /// now lets out, and no redraw is asked for. The loop then waits again
    /// at once, as after a compression step: about a third of the turns
    /// of a key's echo, and one per frame of a busy pane
    /// (`server_client_check_redraw` does nothing for a client with
    /// nothing to redraw either).
    pub(crate) fn ack_turn_is_quiet(&self) -> bool {
        self.turn_work == self.rendered_work
            && self.dirty_pane_windows.is_empty()
            && self.backlog.is_empty()
            && self.held_backlog.is_empty()
            && self.client_backlog.is_empty()
            && self.model.redraw_panes.is_empty()
            && self.offset_due.is_empty()
            && self.burst_started.is_empty()
            && self.output_burst.is_empty()
            && self.mode_drawn.is_empty()
            && !self
                .clients
                .values()
                .any(|c| c.frame_owed || c.status.redraw_pending())
            && !self.timers_due()
    }

    /// One poll's events, each to what owns its token. A client in
    /// `backlogged` is read after them, so its read event is skipped.
    fn dispatch(&mut self, events: &Events, backlogged: &std::collections::BTreeSet<ClientId>) {
        for event in events {
            match event.token() {
                LISTENER => self.accept(),
                SIGNALS => self.on_signals(),
                Token(t) if (crate::popup::POPUP_BASE..CLIENT_BASE).contains(&t) => {
                    let id = ClientId(t - crate::popup::POPUP_BASE);
                    if event.is_writable() {
                        self.popup_writable(id);
                    }
                    if event.is_readable() || event.is_read_closed() {
                        self.popup_readable(id);
                    }
                }
                Token(t) if (crate::pipe::PIPE_BASE..crate::popup::POPUP_BASE).contains(&t) => {
                    let p = PaneId(u32::try_from(t - crate::pipe::PIPE_BASE).unwrap_or(u32::MAX));
                    self.pipe_event(p);
                }
                Token(t) if (crate::jobs::JOB_BASE..CLIENT_BASE).contains(&t) => {
                    let id = crate::jobs::JobId(t - crate::jobs::JOB_BASE);
                    self.job_writable(id);
                    self.job_readable(id);
                }
                Token(t) if t >= HELD_BASE => self.held_readable(t - HELD_BASE),
                Token(t) if t >= CLIENT_BASE => {
                    let id = ClientId(t - CLIENT_BASE);
                    if (event.is_readable() || event.is_read_closed()) && !backlogged.contains(&id)
                    {
                        self.client_readable(id);
                    }
                    if event.is_writable() {
                        self.flush_client(id);
                        self.control_pump(id);
                    }
                }
                Token(t) => {
                    let p = PaneId(u32::try_from(t - PANE_BASE).unwrap_or(u32::MAX));
                    if event.is_writable() {
                        self.pane_writable(p);
                    }
                    if event.is_readable() || event.is_read_closed() {
                        let flooding = self.backlog.contains(&p);
                        self.pane_readable(p, flooding);
                    }
                }
            }
        }
    }

    /// The poll timeout: the sooner of [`Self::timers_timeout`] and the
    /// next compression step.
    fn next_timeout(&self) -> Option<Duration> {
        let compress = self
            .compress_deadline()
            .map(|d| d.saturating_duration_since(Instant::now()));
        [self.timers_timeout(), compress]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether anything but compression wants this turn.
    fn timers_due(&self) -> bool {
        self.timers_timeout().is_some_and(|t| t.is_zero())
    }

    /// The sooner of the loop's own needs and the next silence timer
    /// (`alerts_reset`'s `event_add`), and the next queued pane size.
    fn timers_timeout(&self) -> Option<Duration> {
        let own = self.own_timeout();
        let now = Instant::now();
        [
            own,
            self.model
                .alerts_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.pane_resize_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.jobs
                .deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.copy_refresh_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.copy_drag_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.clock_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.panes_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.model
                .scrollbar_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.sync_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.hidden_view_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.request_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.subs_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.lock_timers
                .values()
                .min()
                .map(|d| d.saturating_duration_since(now)),
            self.upgrade_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.reattach_deadline()
                .map(|d| d.saturating_duration_since(now)),
            self.clients
                .values()
                .filter_map(|c| c.exit_deadline)
                .min()
                .map(|d| d.saturating_duration_since(now)),
            self.clients
                .values()
                .filter(|c| c.attached.is_some() && c.control.is_none() && !c.suspended)
                .filter_map(|c| c.compositor.due())
                .min()
                .map(|d| d.saturating_duration_since(now)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn own_timeout(&self) -> Option<Duration> {
        if !self.backlog.is_empty()
            || !self.held_backlog.is_empty()
            || !self.client_backlog.is_empty()
            || !self.pending_exits.is_empty()
            || self.cmdq.runnable()
            || !self.format_jobs.borrow().actions.is_empty()
        {
            return Some(Duration::ZERO);
        }

        if let Some(deadline) = self
            .clients
            .values()
            .flat_map(|c| {
                [
                    c.decoder.deadline(),
                    c.decoder.start_deadline(),
                    c.keys.repeat_deadline,
                    c.mouse.deadline(),
                    c.status.deadline(),
                ]
            })
            .flatten()
            .min()
        {
            return Some(deadline.saturating_duration_since(Instant::now()));
        }
        let pending = self.model.panes.values().any(|p| p.changed);
        if self.clients.values().any(|c| c.attached.is_some()) {
            Some(NAME_INTERVAL)
        } else {
            pending.then_some(NAME_INTERVAL)
        }
    }

    /// The server would exit but for its clients: `server_send_exit`, or
    /// `server_loop` with `exit-empty` on and no sessions, or none attached
    /// with `exit-unattached` (server.c:268-306).
    fn wants_flush(&self) -> bool {
        self.shutdown || (self.exit_empty() && self.nothing_attached())
    }

    /// `server_loop` (server.c:288-296): no sessions or, with
    /// `exit-unattached` on, sessions no client is attached to.
    fn nothing_attached(&self) -> bool {
        if self.model.sessions.is_empty() {
            return true;
        }
        matches!(
            self.model
                .options
                .get(TreeId::Server, "exit-unattached")
                .map(|e| &e.value),
            Some(OptionValue::Single(Value::Flag(true)))
        ) && self.clients.values().all(|c| c.attached.is_none())
    }

    fn exit_empty(&self) -> bool {
        // A client that left before saying Hello (`-CC` without a tty)
        // still counts: tmux exits once it has no sessions and no clients.
        self.held.is_empty()
            && (self.config_loaded || self.next_client > 0)
            && matches!(
                self.model
                    .options
                    .get(TreeId::Server, "exit-empty")
                    .map(|e| &e.value),
                Some(OptionValue::Single(Value::Flag(true)))
            )
    }

    /// `server_loop` (server.c:268-306): exit when told to, or when there
    /// are no sessions left (`exit-empty`) and no client is waiting; either
    /// way not while a job the server waits for runs (`job_still_running`).
    fn should_exit(&self) -> bool {
        if self.jobs.still_running() {
            return false;
        }
        if self.shutdown {
            return self.clients.values().all(|c| c.out.is_empty());
        }
        self.exit_empty()
            && self.nothing_attached()
            && self.clients.values().all(|c| c.closing && c.out.is_empty())
    }

    /// Whether telling the command clients `exits` theirs leaves the server
    /// only its clients' unwritten output to wait for before it exits
    /// ([`Self::should_exit`] with `exit-empty`): nothing queued or running
    /// that could make a session, and every other client on its way out.
    /// Then the socket closes before they are told, as `kill-server`'s does
    /// ([`Self::begin_shutdown`], D-037): a command that follows at once is
    /// refused and starts a fresh server, instead of connecting to this one
    /// and losing it ("server exited unexpectedly"; tmux accepts and drops
    /// it until it exits, server.c `server_accept`).
    fn exits_once_told(&self, exits: &[(ClientId, i32)]) -> bool {
        !self.shutdown
            && !self.jobs.still_running()
            && self.exit_empty()
            && self.nothing_attached()
            && self.cmdq.busy_queues().is_empty()
            && self
                .clients
                .iter()
                .all(|(id, c)| c.closing || exits.iter().any(|&(e, _)| e == *id))
    }

    /// `server_send_exit` (server.c:314-333), at once when `kill-server`
    /// runs: every session goes (its panes are hung up) and every client
    /// that is not on its way out gets `MSG_SHUTDOWN`, a waiting one
    /// included. Only the process exit waits for a running job
    /// (`job_still_running`, server.c:306).
    fn send_exit(&mut self) {
        self.hangup_panes();
        let ids: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| !c.closing && c.control.is_none() && c.attached.is_none())
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            // A command that ended this turn (a refused `vtmux-upgrade`:
            // "the server is exiting") has its status waiting; it is not
            // overridden by the shutdown's 0, which a script would take
            // for success.
            let mut code = 0;
            self.pending_exits.retain(|&(waiting, status)| {
                if waiting == id {
                    code = status;
                }
                waiting != id
            });
            self.finish_client(id, code);
        }
    }

    fn hangup_panes(&mut self) {
        let panes: Vec<_> = self.model.panes.keys().copied().collect();
        for p in panes {
            self.hangup_pane(p);
        }
    }

    /// `server_exit = 1` (server.c:442-446): the server is going away. With
    /// no job to wait for (`job_still_running`) it leaves within this turn,
    /// so the listening socket and the shim go now, before any client is
    /// told (`kill-server`'s own is answered later in the turn): a client
    /// that starts after that is refused and starts a fresh server, instead
    /// of connecting to this one and losing it ("server exited
    /// unexpectedly"). With a job running the socket (and the shim, which
    /// the job's `tmux` needs) stays, as tmux's does until it exits: a
    /// client meanwhile is accepted and dropped (`server_accept`).
    pub(crate) fn begin_shutdown(&mut self) {
        if !self.shutdown {
            self.shutdown = true;
            // server_send_exit (server.c:319-326) walks the clients in
            // order: a suspended one is lost at once, so its
            // client-detached reaches only the control clients after it;
            // every other is marked exiting, a control client hearing no
            // notification from then on.
            let ids: Vec<ClientId> = self.clients.keys().copied().collect();
            for id in ids {
                match self.clients.get(&id) {
                    Some(c) if c.suspended && !c.dead => self.drop_client(id),
                    Some(c) if c.control.is_some() => self.control_mark_shutdown(id),
                    _ => {}
                }
            }
        }
        if !self.jobs.still_running() {
            self.close_listener();
        }
    }

    /// Stop listening, the shim first: once the socket refuses, a client
    /// may start a fresh server on the same path, and that server's
    /// `.<socket>.bin` must not go when this one finishes exiting.
    fn close_listener(&mut self) {
        self.shim = None;
        if let Some(mut l) = self.listener.take() {
            let _ = self.poll.registry().deregister(&mut l);
        }
    }

    fn exit_clients(&mut self) {
        // Close the socket before the slower teardown below.
        self.close_listener();
        // server_exit -> job_kill_all (server.c:260), prompt_save_history.
        self.jobs_kill_all();
        if let Some(path) = self.history_file() {
            self.prompt_history.save(&path);
        }
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for id in ids {
            self.flush_client(id);
        }
        self.hangup_panes();
        // tmux leaves the socket file: a later client gets ECONNREFUSED and
        // prints `no server running on` (client.c:291-295).
    }

    // ------------------------------------------------------------ clients

    fn accept(&mut self) {
        loop {
            let Some(listener) = self.listener.as_ref() else {
                return;
            };
            match listener.accept() {
                // server_accept (server.c): once exiting, a new client is
                // closed on (`server_exit`).
                Ok(_) if self.shutdown => {}
                Ok((stream, _)) => self.add_client(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    /// The next client ID: counting up, wrapping at [`CLIENT_ID_SPAN`],
    /// never one a client still has.
    fn alloc_client_id(&mut self) -> ClientId {
        loop {
            let id = ClientId(self.next_client % CLIENT_ID_SPAN);
            self.next_client = id.0 + 1;
            if !self.clients.contains_key(&id) {
                return id;
            }
        }
    }

    /// `server_client_create`: a new client on `stream`, read from now on.
    fn add_client(&mut self, mut stream: mio::net::UnixStream) {
        let id = self.alloc_client_id();
        let activity = self.model.touch();
        if self
            .poll
            .registry()
            .register(&mut stream, Token(CLIENT_BASE + id.0), Interest::READABLE)
            .is_ok()
        {
            self.clients.insert(id, Client::new(stream, activity));
        }
    }

    /// The client that started the server, connected before the fork
    /// (proc.c `proc_fork_and_daemon` makes a socketpair, server.c
    /// `server_start` adds its end as the first client): no other client
    /// comes before it, so one that connects and leaves first cannot make
    /// the fresh server exit for having no sessions and no clients.
    ///
    /// # Errors
    /// The stream can't be made non-blocking.
    pub fn adopt_starter(&mut self, stream: std::os::unix::net::UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        self.add_client(mio::net::UnixStream::from_std(stream));
        Ok(())
    }

    /// The key timers (`tty_keys_callback`): what each client's decoder
    /// holds is decoded at `now`, an ESC whose `escape-time` is out as
    /// Escape. A client whose wait is out has its socket read first, as
    /// tmux reads before it fires the timer (libevent runs the read
    /// callbacks a wait returns before the timers it finds expired), so an
    /// `x` that came while the loop was held joins the ESC as M-x
    /// ([`crate::input::Decoder::take_in`]) whatever the platform's poll
    /// reports: kqueue on macOS, woken past its timeout (a server stopped
    /// in it, then continued), returns no event for a socket that became
    /// readable meanwhile, where epoll does.
    pub(crate) fn key_timers(&mut self, now: Instant) {
        let due: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| {
                !c.dead
                    && !c.closing
                    && c.reattach.is_none_or(|r| !r.gone)
                    && c.decoder.deadline().is_some_and(|t| now >= t)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            self.client_readable(id);
        }
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for id in ids {
            let _ = self.on_client_input(id, &[]);
        }
    }

    /// Client `id`'s socket is readable: what it sent, at most
    /// [`CLIENT_READ_BUDGET`] once it has said Hello (its environment,
    /// often tens of KB, is read whole), the rest on the next turns
    /// ([`Self::client_backlog`]).
    fn client_readable(&mut self, id: ClientId) {
        let budgeted = self.clients.get(&id).is_some_and(|c| c.hello.is_some());
        self.client_read(id, budgeted);
    }

    /// All that client `id`'s socket holds, budget or not: its connection
    /// is about to be replaced (a re-attach after an upgrade).
    fn client_read_all(&mut self, id: ClientId) {
        self.client_read(id, false);
    }

    fn client_read(&mut self, id: ClientId, budgeted: bool) {
        let mut closed = false;
        if let Some(c) = self.clients.get_mut(&id) {
            let mut buf = [0u8; CLIENT_READ_BUDGET];
            let mut read = 0;
            loop {
                if budgeted && read >= CLIENT_READ_BUDGET {
                    self.client_backlog.insert(id);
                    break;
                }
                let room = if budgeted {
                    CLIENT_READ_BUDGET - read
                } else {
                    buf.len()
                };
                // Not `read`: on macOS that keeps the descriptors a tmux
                // client passes (`sys::socket`).
                match crate::sys::socket::read_closing_fds(&c.stream, &mut buf[..room]) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        read += n;
                        c.inbuf.extend_from_slice(&buf[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        loop {
            let Some(c) = self.clients.get_mut(&id) else {
                return;
            };
            match protocol::decode::<ClientMsg>(&c.inbuf) {
                Ok((msg, used)) => {
                    c.inbuf.drain(..used);
                    self.on_message(id, msg);
                }
                Err(ProtocolError::Truncated) => break,
                Err(e) => {
                    // A Hello of another version that this build can't
                    // decode still gets the mismatch: the version comes
                    // first and is frozen (protocol module docs).
                    if c.hello.is_none()
                        && !c.closing
                        && let Some(client) = protocol::hello_version(&c.inbuf)
                        && client != protocol::PROTOCOL_VERSION
                    {
                        c.inbuf.clear();
                        let e = EdgeError::VersionMismatch {
                            client,
                            server: protocol::PROTOCOL_VERSION,
                        };
                        self.fail_client(id, &e);
                    } else if c.hello.is_some() && !c.closing && !c.dead && !closed {
                        // No more bytes complete a frame that doesn't
                        // decode: the client is dropped, as tmux drops a
                        // peer on a bad message (server-client.c
                        // `server_client_dispatch`, `bad:`), and told why.
                        c.inbuf.clear();
                        self.drop_bad_frame(id, &e);
                    } else {
                        closed = true;
                    }
                    break;
                }
            }
        }
        if closed && !self.reattach_closed(id) {
            self.drop_client(id);
        }
    }

    /// `server_client_lost`: the client's blocked commands never run
    /// (`cmd_wait_for_client_lost`, then `cmdq_next` drops the dead
    /// client's queue).
    fn drop_client(&mut self, id: ClientId) {
        match self.clients.get_mut(&id) {
            Some(c) if !c.dead => {}
            _ => return,
        }
        // Between an upgrade's snapshot and its exec the descriptors the
        // snapshot names must stay open (`Upgrade::held`): the client
        // waits, closing, for the exec to return.
        if let Some(held) = self.upgrade.held.as_mut() {
            if !held.contains(&id) {
                held.push(id);
            }
            if let Some(c) = self.clients.get_mut(&id) {
                c.closing = true;
            }
            return;
        }
        if let Some(c) = self.clients.get_mut(&id) {
            c.dead = true;
        }
        self.turn_work += 1;
        self.non_pane_work += 1;
        // server_client_lost (server-client.c:508-514): client-detached for
        // an attached client, client-closed for a control or terminal one,
        // while the client is still there to name.
        if self.clients.get(&id).is_some_and(|c| c.attached.is_some())
            && let Some(w) = self.client_window(id)
        {
            self.focus_stale.insert(w);
        }
        if let Some(c) = self.clients.get(&id) {
            let terminal = c.hello.as_ref().is_some_and(|h| h.tty.is_some());
            let control = c.control.is_some();
            if c.was_attached {
                let ev = self.lost_client_event("client-detached", id);
                self.model.push_event(ev);
            }
            if control || terminal {
                let ev = self.lost_client_event("client-closed", id);
                self.model.push_event(ev);
            }
            self.drain_events();
        }
        // server-client.c:493-494: server_client_clear_overlay, then
        // status_prompt_clear, whose free callback continues a command
        // waiting on the prompt.
        self.popup_close(id);
        self.status_prompt_clear(id);
        if let Some(mut c) = self.clients.remove(&id) {
            let _ = self.poll.registry().deregister(&mut c.stream);
        }
        // D34: the panes this client focused are not focused any more.
        self.program_status_focus_scan();
        // server-client.c:548.
        self.format_jobs_lost_client(id);
        self.waits.client_lost(id);
        self.event_waits.retain(|w| w.client != id);
        self.cmdq_client_lost(id);
        self.source_depths.remove(&Some(id));
        // server-client.c:489-490.
        if self.cfg_client == Some(id) {
            self.cfg_client = None;
        }
        self.attached_lost(id);
        // server-client.c:527.
        self.cancel_requests(id);
        // server-client.c:564-565.
        self.recalculate_sizes();
        self.check_unattached();
        self.files.remove(&id);
    }

    /// The client's name (server-client.c:3016-3019): its tty, else
    /// `client-PID`.
    pub fn client_name(&self, id: ClientId) -> String {
        let Some(hello) = self.clients.get(&id).and_then(|c| c.hello.as_ref()) else {
            return String::new();
        };
        match &hello.tty {
            Some(t) if !t.name.is_empty() => t.name.clone(),
            _ => format!("client-{}", hello.pid),
        }
    }

    /// The `update-environment` patterns as seen from `tree`, in key order.
    fn update_environment(&self, tree: TreeId) -> Vec<String> {
        self.array_option(tree, "update-environment")
    }

    /// The items of an array option (or the one value of a plain option)
    /// as seen from `tree`, in key order.
    pub(crate) fn array_option(&self, tree: TreeId, name: &str) -> Vec<String> {
        match self.model.options.get(tree, name) {
            Some(e) => match &e.value {
                OptionValue::Array(items) => {
                    items.values().map(|v| v.to_text(e.def, false)).collect()
                }
                OptionValue::Single(v) => vec![v.to_text(e.def, false)],
            },
            None => Vec::new(),
        }
    }

    /// `environ_update(s->options, c->environ, s->environ)`: what attach-session
    /// (cmd-attach-session.c:135,159) and switch-client (cmd-switch-client.c:160)
    /// do before `server_client_set_session`.
    pub fn update_session_environ(&mut self, client: ClientId, session: SessionId) {
        let Some(hello) = self.clients.get(&client).and_then(|c| c.hello.as_ref()) else {
            return;
        };
        let src = Environ::from_pairs(hello.env.clone());
        let patterns = self.update_environment(TreeId::Session(session));
        if let Some(s) = self.model.sessions.get_mut(&session) {
            crate::environ::update(&patterns, &src, &mut s.env);
        }
    }

    /// `tty_clipboard_query` (tty.c:3206-3216): ask the terminal for its
    /// clipboard, once at a time, for a started terminal that has `Ms`.
    /// The reply is the next OSC 52 the client sends; none within
    /// `TTY_QUERY_TIMEOUT` and the query is forgotten.
    pub(crate) fn clipboard_query(&mut self, id: ClientId) {
        let now = Instant::now();
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        if c.clipboard_query.is_some_and(|until| until > now) {
            return;
        }
        let Some(bytes) = c
            .attached
            .and(c.caps.as_ref())
            .and(c.term.as_deref())
            .and_then(vtmux_core::term_features::Term::clipboard_query)
        else {
            return;
        };
        c.clipboard_query = Some(now + Duration::from_secs(5));
        self.send(id, &ServerMsg::Frame(bytes));
    }

    /// `server_client_set_flags` (server-client.c:3120-3159).
    pub(crate) fn set_client_flags(&mut self, id: ClientId, flags: &str) {
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        let control = c.control.is_some();
        let no_output = c.flags.no_output;
        c.flags.set(control, flags);
        let reset = c.flags.no_output && !no_output;
        let wait_exit = c.flags.wait_exit;
        if reset {
            self.control_reset_panes(id);
        }
        // server_client_set_flags ends with MSG_FLAGS.
        self.send(id, &ServerMsg::Flags { wait_exit });
        // Flags can change which clients size a window (`ignore-size`).
        self.recalculate_sizes();
    }

    pub(crate) fn set_selection(&mut self, id: ClientId, data: &[u8]) {
        self.set_selection_clip(id, "", data);
    }

    /// [`Self::set_selection`] naming the clipboard: `tty_set_selection`
    /// (tty.c:2149-2166), OSC 52 through the client terminal's `Ms`,
    /// whatever `set-clipboard` says, once its tty has started. `clip` is its
    /// clipboard argument.
    pub(crate) fn set_selection_clip(&mut self, id: ClientId, clip: &str, data: &[u8]) {
        let Some(bytes) = self
            .clients
            .get(&id)
            .filter(|c| c.attached.is_some() && c.caps.is_some())
            .and_then(|c| c.term.as_ref())
            .and_then(|t| t.set_selection(clip, data))
        else {
            return;
        };
        self.send(id, &ServerMsg::Frame(bytes));
    }

    /// Whether client `id`'s queue has work besides the step firing now
    /// (a control client's next stdin line waits for it).
    pub(crate) fn is_parked(&self, id: ClientId) -> bool {
        self.cmdq.busy(Some(id))
    }

    /// Queue a message; write what the socket takes now.
    pub(crate) fn send(&mut self, id: ClientId, msg: &ServerMsg) {
        let kind = if matches!(
            msg,
            ServerMsg::Exit { .. } | ServerMsg::Exec { .. } | ServerMsg::UpgradeResult { .. }
        ) {
            OutKind::Last
        } else {
            OutKind::Other
        };
        self.send_as(id, msg, kind);
    }

    /// [`Self::send`] with what the message is.
    pub(crate) fn send_as(&mut self, id: ClientId, msg: &ServerMsg, kind: OutKind) {
        let Some(c) = self.clients.get_mut(&id).filter(|c| !c.dead) else {
            return;
        };
        // Another version's control client could misread anything but the
        // frozen frames (`MSG_FLAGS`, `MSG_EXEC`), so it gets none of them.
        if c.speaks == Speaks::Frozen && !msg.is_frozen() {
            return;
        }
        // A suspended client's terminal is not tmux's to write
        // (TTY_STARTED is off: tty_client_ready, tty.c:1634), nor is that
        // of a client told to re-attach across an upgrade (its teardown
        // goes just before the notice).
        if (c.suspended || c.reattach.is_some_and(|r| r.deadline.is_some()))
            && matches!(msg, ServerMsg::Frame(_))
        {
            return;
        }
        let batching = self.batching == Some(id) && kind != OutKind::Last;
        if batching
            && let ServerMsg::Stdout(b) = msg
            && c.out.extend_stdout(b, kind)
        {
            return;
        }
        // Large payloads are split so no frame exceeds MAX_FRAME.
        let frames: Vec<ServerMsg> = match msg {
            ServerMsg::Stdout(b) | ServerMsg::Stderr(b) | ServerMsg::Frame(b)
                if b.len() > protocol::MAX_FRAME / 2 =>
            {
                b.chunks(protocol::MAX_FRAME / 2)
                    .map(|chunk| match msg {
                        ServerMsg::Stdout(_) => ServerMsg::Stdout(chunk.to_vec()),
                        ServerMsg::Stderr(_) => ServerMsg::Stderr(chunk.to_vec()),
                        _ => ServerMsg::Frame(chunk.to_vec()),
                    })
                    .collect()
            }
            other => vec![other.clone()],
        };
        for f in &frames {
            if let Ok(bytes) = protocol::encode(f) {
                if matches!(f, ServerMsg::Frame(_)) {
                    c.unacked.sent(bytes.len());
                    c.written += bytes.len();
                }
                c.out.push(bytes, kind);
            }
        }
        if !batching {
            self.flush_client(id);
        }
    }

    /// `control_discard` (control.c:1040-1048) when a control client is
    /// told to exit: the pane output it has not been sent yet goes, so it
    /// gets the rest of its lines and the exit at once.
    pub(crate) fn discard_pane_output(&mut self, id: ClientId) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.out.discard(|k| k == OutKind::PaneOutput);
        }
    }

    pub(crate) fn flush_client(&mut self, id: ClientId) {
        let Some(c) = self.clients.get_mut(&id).filter(|c| !c.dead) else {
            return;
        };
        // Re-executing across an upgrade: its old connection is closed, and
        // the new one starts afresh.
        if c.reattach.is_some_and(|r| r.gone) {
            c.out = Outbox::default();
            if c.closing {
                self.drop_client(id);
            }
            return;
        }
        match c.out.write_to(&mut c.stream) {
            Ok(true) => c.last_write = Instant::now(),
            Ok(false) => {}
            Err(_) => {
                c.out = Outbox::default();
                c.closing = true;
                c.write_failed = true;
            }
        }
        // Re-armed only while output is left, or to drop WRITABLE: the
        // socket is read until WouldBlock, so re-arming READABLE alone
        // after each frame was an epoll_ctl per frame for nothing.
        if !c.out.is_empty() || c.writable_armed {
            c.writable_armed = !c.out.is_empty();
            let interest = if c.writable_armed {
                Interest::READABLE | Interest::WRITABLE
            } else {
                Interest::READABLE
            };
            let _ =
                self.poll
                    .registry()
                    .reregister(&mut c.stream, Token(CLIENT_BASE + id.0), interest);
        }
        if c.write_failed {
            // Lost once this turn's commands are done: attach-session sends
            // Ready and then the terminal setup, and a client gone between
            // them is still the attached client it made (client-detached).
            c.exit_deadline = Some(Instant::now());
        } else if c.closing && c.out.is_empty() {
            self.drop_client(id);
        } else if c.closing {
            c.exit_deadline
                .get_or_insert_with(|| Instant::now() + EXIT_TIMEOUT);
        }
    }

    /// The clients whose write failed, lost now rather than at the next
    /// turn's [`Self::exit_timers`]: before an upgrade's snapshot, which
    /// leaves closing clients out, so their client-detached and
    /// client-closed run in this image, before the exec.
    pub(crate) fn lose_failed_writes(&mut self) {
        let failed: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.write_failed && !c.dead)
            .map(|(&id, _)| id)
            .collect();
        for id in failed {
            self.drop_client(id);
        }
    }

    /// `server_client_exit_timer` and `server_client_check_exit(c, 1)`
    /// (server-client.c:2361-2440): a client still not gone
    /// [`EXIT_TIMEOUT`] after it was told to go has everything queued for
    /// it dropped but its exit message (`control_discard_all`), and is
    /// looked at again in another [`EXIT_TIMEOUT`]. One whose socket has
    /// taken nothing for [`EXIT_TIMEOUT`] is dropped: tmux's client reads
    /// its exit on a channel of its own and closes, but vtmux's reads it
    /// after the output its stalled terminal will not take
    /// (compat/DIVERGENCES.md D-029).
    fn exit_timers(&mut self, now: Instant) {
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.exit_deadline.is_some_and(|d| d <= now))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let Some(c) = self.clients.get_mut(&id) else {
                continue;
            };
            if c.write_failed {
                self.drop_client(id);
                continue;
            }
            c.out.discard(|k| k != OutKind::Last);
            c.exit_deadline = Some(now + EXIT_TIMEOUT);
            self.flush_client(id);
            let stalled = self.clients.get(&id).is_some_and(|c| {
                !c.dead && !c.out.is_empty() && now.duration_since(c.last_write) >= EXIT_TIMEOUT
            });
            if stalled {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.out = Outbox::default();
                }
                self.drop_client(id);
            }
        }
    }

    fn on_message(&mut self, id: ClientId, msg: ClientMsg) {
        if !matches!(msg, ClientMsg::FrameAck { .. }) {
            self.turn_work += 1;
            self.non_pane_work += 1;
        }
        match msg {
            ClientMsg::Hello(hello) => self.on_hello(id, hello),
            ClientMsg::Input(bytes) => {
                let fed = self
                    .clients
                    .get_mut(&id)
                    .map_or(Fed::Read, |c| c.given_back.next());
                if let Err(e) = self.client_input(id, &bytes, fed) {
                    self.fail_client(id, &e);
                }
            }
            ClientMsg::Resize {
                cols,
                rows,
                xpixel,
                ypixel,
            } => {
                // server-client.c:2716-2722: tty_resize, then the rest.
                if !self.is_control(id) {
                    self.tty_resize(id, cols, rows, (xpixel, ypixel));
                }
                self.resize_client(id, cols, rows);
            }
            ClientMsg::Stdin(bytes) => self.control_stdin(id, &bytes),
            ClientMsg::StdinEof => self.control_stdin_eof(id),
            ClientMsg::Detach => self.detach_client(id, false),
            // server-client.c:2741-2742: both end CLIENT_SUSPENDED.
            ClientMsg::Wakeup | ClientMsg::Unlock => self.wakeup_client(id),
            ClientMsg::ReadData(bytes) => self.file_read_data(id, &bytes),
            ClientMsg::FileDone { error } => self.file_done(id, error),
            ClientMsg::FrameAck { seq } => {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.unacked.ack(seq);
                }
            }
            ClientMsg::UpgradeRequest { binary } => self.upgrade_request(id, &binary),
        }
    }

    /// A frame from client `id` that doesn't decode: it is sent `Exit 1`
    /// (frozen, so a client of any build reads it) with the error as its
    /// reason, after the teardown of an attached client's terminal.
    fn drop_bad_frame(&mut self, id: ClientId, e: &ProtocolError) {
        let message = Some(e.to_string());
        let terminal = self
            .clients
            .get(&id)
            .is_some_and(|c| c.attached.is_some() && c.control.is_none());
        if terminal {
            self.exit_attached(id, 1, message, false);
        } else {
            self.finish_client_with(id, 1, message);
        }
    }

    fn fail_client(&mut self, id: ClientId, e: &EdgeError) {
        let mut line = e.to_bytes();
        line.push(b'\n');
        self.send(id, &ServerMsg::Stderr(line));
        self.finish_client(id, 1);
    }

    /// `CLIENT_EXIT` with `access not allowed` (server.c:402-404,
    /// server-acl.c `server_acl_update`): status 1 and the reason.
    fn refuse_client(&mut self, id: ClientId) {
        let message = Some("access not allowed".to_owned());
        if self
            .clients
            .get(&id)
            .is_some_and(|c| c.attached.is_some() && c.control.is_none())
        {
            self.exit_attached(id, 1, message, false);
            return;
        }
        self.send(
            id,
            &ServerMsg::Exit {
                code: 1,
                message,
                hup: false,
            },
        );
        if let Some(c) = self.clients.get_mut(&id) {
            c.closing = true;
        }
        self.flush_client(id);
    }

    /// `server_acl_update` (server-acl.c:96-113): after an entry is
    /// removed or its access changed, a client with no entry leaves and
    /// the others are read-only or not as their entries say.
    pub(crate) fn acl_update(&mut self) {
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for id in ids {
            let Some(c) = self.clients.get_mut(&id).filter(|c| !c.closing && !c.dead) else {
                continue;
            };
            match self.acl.check(c.peer) {
                crate::acl::Access::Denied => self.refuse_client(id),
                crate::acl::Access::ReadOnly => c.flags.read_only = true,
                crate::acl::Access::Write => c.flags.read_only = false,
            }
        }
    }

    pub(crate) fn finish_client(&mut self, id: ClientId, code: i32) {
        self.finish_client_with(id, code, None);
    }

    /// [`Self::finish_client`] with a reason the client prints
    /// (`c->exit_message`).
    pub(crate) fn finish_client_with(&mut self, id: ClientId, code: i32, message: Option<String>) {
        self.send(
            id,
            &ServerMsg::Exit {
                code,
                message,
                hup: false,
            },
        );
        if let Some(c) = self.clients.get_mut(&id) {
            c.closing = true;
        }
        self.flush_client(id);
    }

    /// cmd-find.c `cmd_find_inside_pane`: the live pane whose tty is the
    /// client's, else the one its `TMUX_PANE` names.
    fn inside_pane(&self, hello: &Hello) -> Option<PaneId> {
        let tty = hello
            .tty
            .as_ref()
            .map(|t| t.name.as_str())
            .filter(|n| !n.is_empty());
        tty.and_then(|name| {
            self.model
                .panes
                .iter()
                .find(|(_, p)| p.io.is_some() && p.tty == name)
                .map(|(&id, _)| id)
        })
        .or_else(|| {
            hello
                .env
                .iter()
                .find(|(k, _)| k == "TMUX_PANE")
                .and_then(|(_, v)| v.parse().ok())
        })
    }

    fn on_hello(&mut self, id: ClientId, mut hello: Hello) {
        // D35: an outer pane's token is never retained, nor readable by
        // formats (`#{I/e:...}`).
        hello.env.retain(|(k, _)| k != crate::environ::TOKEN_VAR);
        if let Some(tty) = hello.tty.as_mut() {
            (tty.cols, tty.rows) = tty_size(tty.cols, tty.rows);
        }
        let speaks = match hello.check_version() {
            Ok(speaks) => speaks,
            Err(e) => {
                self.fail_client(id, &e);
                return;
            }
        };
        if let Some(c) = self.clients.get_mut(&id) {
            c.speaks = speaks;
        }
        // server_accept (server.c:401-405): a client the access list does
        // not let in leaves with nothing run.
        let peer = self.clients.get(&id).and_then(|c| c.peer);
        match self.acl.check(peer) {
            crate::acl::Access::Denied => {
                self.refuse_client(id);
                return;
            }
            crate::acl::Access::ReadOnly => {
                if let Some(c) = self.clients.get_mut(&id) {
                    c.flags.read_only = true;
                }
            }
            crate::acl::Access::Write => {}
        }
        // A client re-executed by an upgrade, back with its token
        // (live-upgrade spec, decision 21): no command, no hook.
        if let Some(token) = hello.ext.reattach.clone() {
            self.reattach(id, &hello, &token);
            return;
        }
        let origin = Origin {
            attached: None,
            inside_pane: self.inside_pane(&hello),
            current: None,
            mouse: None,
        };
        let environ: std::rc::Rc<[(String, String)]> = hello.env.clone().into();
        let mut item = Item::new(Some(id), hello.cwd.clone());
        item.env = Some(std::rc::Rc::clone(&environ));
        item.tty.clone_from(&hello.tty);
        item.utf8 = hello.flags.utf8;
        item.origin = origin;
        let argv = hello.argv.clone();
        let hello_flags = hello.flags;
        let shell = hello.ext.shell;
        let control = hello_flags.control != vtmux_core::protocol::ControlMode::None;
        let terminal = hello.tty.is_some();
        if let Some(c) = self.clients.get_mut(&id) {
            c.environ = environ;
            // server_client_dispatch_identify -> tty_resize (server-client.c:
            // 3035): the pixel size from the terminal; no query yet, the
            // terminal is not open (`tty->out == NULL`).
            if let Some(tty) = &hello.tty {
                c.cell_pixels =
                    crate::term_queries::cell_pixels(tty.cols, tty.rows, hello.ext.pixels);
            }
            c.hello = Some(hello);
        }
        // `control_start` (server-client.c:3029, control.c:1025-1027): a
        // `-CC` client's stream opens with the DCS that tells the terminal
        // it is in control mode, before anything the hooks or the config
        // write. The client prints the matching `ST` when it exits.
        if hello_flags.control == vtmux_core::protocol::ControlMode::ControlControl {
            self.send(id, &ServerMsg::Stdout(b"\x1bP1000p".to_vec()));
        }
        // server-client.c:3042-3043.
        if control || terminal {
            self.fire_client("client-created", id);
            self.drain_events();
        }
        // The first client loads the configuration before its own command
        // runs (server-client.c:3052-3060, cfg.c start_cfg).
        if !self.config_loaded {
            self.start_cfg(id, origin);
        }
        // `-c` (MSG_SHELL): nothing to run; the answer waits for the config
        // as a command would (cfg_client_done), so the config's
        // default-shell counts.
        if shell {
            let batch = crate::cmdq::NewBatch::new(item, Vec::new(), crate::cmdq::End::Shell);
            self.cmdq_append(Some(id), batch);
            self.cmdq_process();
            return;
        }
        if control {
            // The argv command runs with guard flags 0 (cmd-queue.c:594).
            self.control_start(id);
            item.control = Some(0);
        }
        // Config causes wait for an attached session (cfg.c
        // cfg_show_causes): a command client never sees them.
        let end = if control {
            crate::cmdq::End::ControlArgv
        } else {
            crate::cmdq::End::Client
        };
        // No command: default-client-command, read when it runs
        // (server-client.c:2868-2870, server_client_default_command).
        if argv.is_empty() {
            let mut batch = crate::cmdq::NewBatch::new(item, Vec::new(), end);
            batch.before.push(crate::cmdq::Work::DefaultCommand);
            self.cmdq_append(Some(id), batch);
            self.cmdq_process();
            return;
        }
        let calls = match cmd::parse_argv_bytes(&argv) {
            Ok(calls) => calls,
            Err(e) => {
                item.error(self, cmd_error_bytes(&e));
                Vec::new()
            }
        };
        let calls = self.read_only_gate(id, &mut item, calls);
        self.cmdq_append(Some(id), crate::cmdq::NewBatch::new(item, calls, end));
        self.cmdq_process();
    }

    /// A read-only client's commands are refused unless every one is
    /// `CMD_READONLY` (`server_client_read_only`, server-client.c:2797-2800,
    /// 2884-2887; key-bindings.c:752-755, 766-769): the list becomes one
    /// error, `client is read-only`, on `item`. A control client's stdin
    /// lines are not checked (control.c:695-727).
    pub(crate) fn read_only_gate(
        &mut self,
        id: ClientId,
        item: &mut Item,
        calls: Vec<cmd::CommandCall>,
    ) -> Vec<cmd::CommandCall> {
        let refused = self.clients.get(&id).is_some_and(|c| c.flags.read_only)
            && !calls.iter().all(|c| c.entry.read_only());
        if !refused {
            return calls;
        }
        item.error(self, b"client is read-only".to_vec());
        Vec::new()
    }

    pub(crate) fn send_output(&mut self, id: ClientId, item: &mut Item) {
        for out in std::mem::take(&mut item.output) {
            let msg = match out.into_bytes(item.utf8) {
                (b, false) => ServerMsg::Stdout(b),
                (b, true) => ServerMsg::Stderr(b),
            };
            self.send(id, &msg);
        }
    }

    pub(crate) fn deliver(&mut self, id: ClientId, mut item: Item) {
        self.send_output(id, &mut item);
        if item.after == After::Exit || self.shutdown {
            self.pending_exits.push((id, item.status));
        }
    }

    // ------------------------------------------------------- attach hooks

    /// `tty_update_features` (tty.c:552-575) once the client's terminal
    /// changed (a reply to the startup queries, or the start timer):
    /// the capabilities are taken again, `Eneks` asks for extended keys
    /// when `extended-keys` is on, `Enfcs` for focus reports when
    /// `focus-events` is, and `Enesc` for the application escape mode. tmux then redraws the client in full; vtmux's
    /// frames are diffs of finished screens (D14), so it redraws only when
    /// the capabilities it draws with changed.
    pub(crate) fn update_features(&mut self, id: ClientId) {
        let extended_keys = self.model.extended_keys() != vtmux_vt::ExtendedKeys::Off;
        let focus = self.model.number_option(TreeId::Server, "focus-events") != 0;
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        let Some(term) = c.term.as_ref() else {
            return;
        };
        let mut out = Vec::new();
        if extended_keys && let Some(eneks) = term.enable_extended_keys() {
            out.extend_from_slice(eneks.as_bytes());
        }
        if focus {
            out.extend(term.code("Enfcs", &[]).unwrap_or_default().into_bytes());
        }
        out.extend(term.code("Enesc", &[]).unwrap_or_default().into_bytes());
        let caps = crate::render::Caps::from_term(term);
        // tty_apply_features (tty-features.c:562-563).
        if term
            .features()
            .has(vtmux_core::term_features::Feature::Utf8)
            && let Some(h) = c.hello.as_mut()
        {
            h.flags.utf8 = true;
        }
        let caps = crate::render::Caps {
            light_theme: c.reported.light(),
            ..caps
        };
        let changed = c.caps != Some(caps);
        c.caps = Some(caps);
        if !out.is_empty() {
            self.send(id, &ServerMsg::Frame(out));
        }
        if changed && let Some(c) = self.clients.get_mut(&id) {
            c.compositor.invalidate();
        }
        // tty_update_features ends in server_redraw_client whether or not
        // the capabilities changed: an open tree mode is built again
        // (server_client_check_modes), so its list and preview catch up.
        self.redraw_client(id);
    }

    /// `tty_start_timer_callback` (tty.c:311-322): `TTY_QUERY_TIMEOUT`
    /// after the queries, a terminal that answered none of DA, DA2 and
    /// XTVERSION gets `tty_update_features` anyway; later replies are not
    /// taken as answers.
    fn start_timers(&mut self, now: Instant) {
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.decoder.start_deadline().is_some_and(|t| t <= now))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let Some(c) = self.clients.get_mut(&id) else {
                continue;
            };
            if c.decoder.queries_expired() && c.attached.is_some() {
                self.update_features(id);
            }
        }
    }

    /// `server_client_open`'s `tty_open` for a terminal client, without
    /// keeping the terminal: the error attaching it would give. tmux opens
    /// the terminal before `new-session` makes the session
    /// (cmd-new-session.c:207-213), so a client that cannot attach leaves
    /// no session behind.
    pub(crate) fn check_terminal(&self, id: ClientId) -> Result<(), EdgeError> {
        let features = self.array_option(TreeId::Server, "terminal-features");
        let overrides = self.array_option(TreeId::Server, "terminal-overrides");
        match self
            .clients
            .get(&id)
            .and_then(|c| c.hello.as_ref())
            .and_then(|h| crate::render::Caps::open_term(h, &features, &overrides))
        {
            Some(Err(e)) => Err(open_error(&e)),
            _ => Ok(()),
        }
    }

    /// `cmd_attach_session`: Ready precedes encoded terminal output.
    pub fn attach_client(&mut self, id: ClientId, s: SessionId) -> Result<(), EdgeError> {
        self.model.current_of(s).ok_or(EdgeError::NoCurrentTarget)?;
        // tty_open -> tty_term_create reads the options now, so a later
        // `set terminal-features` does not reach this client.
        let features = self.array_option(TreeId::Server, "terminal-features");
        let overrides = self.array_option(TreeId::Server, "terminal-overrides");
        let client = self
            .clients
            .get_mut(&id)
            .ok_or(EdgeError::NoCurrentClient)?;
        let (term, caps) = client
            .hello
            .as_ref()
            .and_then(|h| crate::render::Caps::open_term(h, &features, &overrides))
            .ok_or_else(|| EdgeError::OpenTerminalFailed("not a terminal".into()))?
            .map_err(|e| open_error(&e))?;
        client.decoder.set_terminal(&term);
        client.caps = Some(caps);
        client.term_options = (features, overrides);
        // server-client.c:356: server_client_update_theme_colours.
        client.update_theme();
        // tty_apply_features (tty-features.c:562-563): the utf8 feature
        // marks the client UTF-8 (`-T utf8` with a C locale).
        if term
            .features()
            .has(vtmux_core::term_features::Feature::Utf8)
            && let Some(h) = client.hello.as_mut()
        {
            h.flags.utf8 = true;
        }
        let mut term = term;
        term.set_utf8(client.hello.as_ref().is_some_and(|h| h.flags.utf8));
        // REDRAW_ISOLATES reads CLIENT_UTF8, known only now.
        if let Some(caps) = client.caps.as_mut() {
            caps.isolates = crate::render::Caps::from_term(&term).isolates;
        }
        client
            .compositor
            .set_cursor_codes(crate::render::CursorCodes::from_term(&term));
        client.term = Some(std::rc::Rc::new(term));
        client.compositor.invalidate();
        client.attached = Some(s);
        // Caps::startup ends with the terminal queries (tty.c
        // tty_send_requests); tty_start_start_timer.
        client.decoder.query_sent(Instant::now());
        client.reported.palette_sent();
        // server_client_set_session: the current window's latest client
        // (server-client.c:465), then session_update_activity (468) and
        // session_theme_changed (469).
        self.set_latest(s, id);
        self.model.session_attached_now(s);
        self.session_theme_changed(Some(s));
        self.arm_lock_timer(s);
        self.send(id, &ServerMsg::Ready);
        // tty.c tty_start_tty / tty_stop_tty; reference PTY probe pins the
        // set of modes, not their ordering. Focus reports and extended
        // keys are asked for once the terminal answers or the start timer
        // fires ([`Server::update_features`]).
        let rows = self
            .clients
            .get(&id)
            .and_then(|c| c.hello.as_ref()?.tty.as_ref())
            .map_or(24, |t| t.rows);
        let clear = self.clear_on_attach();
        let bytes = self.clients[&id]
            .term
            .as_deref()
            .map(|term| crate::render::startup(term, clear, rows));
        if let Some(bytes) = bytes {
            self.send(id, &ServerMsg::Frame(bytes));
        }
        if let Some(tty) = self
            .clients
            .get(&id)
            .and_then(|c| c.hello.as_ref())
            .and_then(|h| h.tty.clone())
        {
            self.resize_client(id, tty.cols, tty.rows);
        }
        self.update_focus(self.model.current_of(s).map(|(_, w, _)| w));
        self.session_attached_alerts(s);
        // server_client_set_session (server-client.c:473).
        self.update_view(id);
        // server_client_set_session: status_timer_start,
        // client-session-changed, then server_redraw_client.
        self.status_timer_start(id);
        self.fire_session_changed(id, None);
        self.redraw_client(id);
        Ok(())
    }

    /// The sessions with a client (`s->attached != 0`), for
    /// `CMD_FIND_PREFER_UNATTACHED`.
    pub(crate) fn attached_sessions(&self) -> std::collections::BTreeSet<SessionId> {
        self.clients
            .values()
            .filter(|c| !c.suspended)
            .filter_map(|c| c.attached)
            .collect()
    }

    /// `server_client_set_session` (server-client.c:471-472): the current
    /// window's winlink loses its alert flags and the rest are checked
    /// again now there is a client.
    pub(crate) fn session_attached_alerts(&mut self, s: SessionId) {
        if let Some(session) = self.model.sessions.get_mut(&s) {
            let current = session.current;
            session.link_alerts.remove(&current);
        }
        let attached = self.attached_sessions();
        let alerts = self.model.alerts_check_session(s, &attached);
        self.handle_alerts(&alerts);
    }

    /// `alerts_callback`: check the windows queued since the last turn.
    fn run_alerts(&mut self) {
        let attached = self.attached_sessions();
        let alerts = self.model.alerts_run(&attached);
        self.handle_alerts(&alerts);
    }

    /// The part of the alert checks that reaches clients: the
    /// `alert-*` hooks and `alerts_set_message`.
    fn handle_alerts(&mut self, alerts: &[alerts::Alert]) {
        for a in alerts {
            // alerts.c:208,244,280.
            self.model
                .fire_winlink(a.kind.hook(), a.session, a.index, a.window);
            if a.message {
                self.alerts_set_message(a);
            }
        }
    }

    /// `alerts_set_message` (alerts.c:296-326): each terminal client of
    /// the session gets a bell, a message or both, by `visual-*`.
    fn alerts_set_message(&mut self, a: &alerts::Alert) {
        const OFF: i64 = 0;
        const BOTH: i64 = 2;
        let visual = self
            .model
            .number_option(TreeId::Session(a.session), a.kind.visual());
        let current = self
            .model
            .sessions
            .get(&a.session)
            .is_some_and(|s| s.current == a.index);
        let text = if current {
            format!("{} in current window", a.kind.title())
        } else {
            format!("{} in window {}", a.kind.title(), a.index)
        };
        let ids: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.attached == Some(a.session) && c.control.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if visual == OFF || visual == BOTH {
                // tty_putcode(TTYC_BEL).
                self.send(id, &ServerMsg::Frame(vec![7]));
            }
            if visual == OFF {
                continue;
            }
            self.status_message_set(id, text.clone());
        }
    }

    /// `MSG_RESIZE` (server-client.c:2712-2730): the client becomes the
    /// latest of the window it looks at, its terminal takes its new size
    /// and every window is fitted again (`recalculate_sizes`); the loop's
    /// check pass applies it.
    pub(crate) fn resize_client(&mut self, id: ClientId, cols: u32, rows: u32) {
        self.refit_client(id, cols, rows, true);
    }

    /// [`Self::resize_client`]; `fire` false for a client fitted again
    /// without a `MSG_RESIZE` (a switch of session, which fires no
    /// client-resized: server-client.c `server_client_set_session`).
    pub(crate) fn refit_client(&mut self, id: ClientId, cols: u32, rows: u32, fire: bool) {
        if self.is_control(id) {
            return;
        }
        self.update_latest(id);
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let mut old = None;
        if let Some(tty) = client.hello.as_mut().and_then(|h| h.tty.as_mut()) {
            old = Some((tty.cols, tty.rows));
            (tty.cols, tty.rows) = tty_size(cols, rows);
        }
        // server-client.c:2730-2731: client-resized once it has a session.
        if let Some((ox, oy)) = old
            && fire
            && client.attached.is_some()
            && client.was_attached
        {
            let (nx, ny) = tty_size(cols, rows);
            let ev = self
                .client_event("client-resized", id)
                .int("width", nx)
                .int("height", ny)
                .int("old_width", ox)
                .int("old_height", oy);
            self.model.push_event(ev);
        }
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        client.compositor.invalidate();
        // tty_resize -> tty_invalidate: the terminal modes are written again.
        client.mouse.invalidate();
        client.cursor.invalidate();
        // server-client.c:2729: server_redraw_client.
        client.status.request_full_redraw();
        self.recalculate_sizes();
        self.popup_resize(id);
        // server-client.c:2729: server_redraw_client, the popup in full.
        self.redraw_client(id);
    }

    /// `status_line_size` (status.c:113-122) with `CLIENT_STATUSOFF`
    /// (resize.c:457-460): the client's session's status lines, none for a
    /// control client or a terminal no taller than them.
    pub(crate) fn status_line_size(&self, c: &Client) -> u32 {
        if c.control.is_some() {
            return 0;
        }
        let tree = c.attached.map_or(TreeId::GlobalSession, TreeId::Session);
        let lines = self.model.status_lines(tree);
        match c.hello.as_ref().and_then(|h| h.tty.as_ref()) {
            Some(tty) if tty.rows <= lines => 0,
            _ => lines,
        }
    }

    /// Mark every attached client for a full redraw (`server_redraw_client`).
    pub fn request_full_redraw_all(&mut self) {
        for c in self.clients.values_mut() {
            if c.attached.is_some() {
                c.status.request_full_redraw();
            }
        }
    }

    /// `options_push_changes` (options.c:1409-1475) for the drawing and
    /// sizing part: every window is fitted to its clients again
    /// (`recalculate_sizes`) and every attached client redrawn
    /// (`server_redraw_client`). The compositor keeps its last frame so
    /// unchanged pane rows are diffed away instead of re-emitted whole on
    /// every `set-option` (such as polled `@user` options); an explicit
    /// `refresh-client` invalidates it to repair an out-of-sync terminal.
    pub fn push_option_changes(&mut self) {
        self.recalculate_sizes();
        self.request_full_redraw_all();
    }

    /// Every attached client (a session set), in connection order.
    pub fn attached_clients(&self) -> Vec<ClientId> {
        self.clients
            .iter()
            .filter_map(|(&id, c)| c.attached.map(|_| id))
            .collect()
    }

    /// Clients attached to a session, in connection order.
    pub fn session_clients(&self, session: SessionId) -> Vec<ClientId> {
        self.clients
            .iter()
            .filter_map(|(&id, c)| (c.attached == Some(session)).then_some(id))
            .collect()
    }

    /// `server_client_detach` (server-client.c:2733-2745): `hup` is
    /// `MSG_DETACHKILL`, which has the client hang up its parent.
    pub fn detach_client(&mut self, id: ClientId, hup: bool) {
        if self.is_control(id) {
            self.control_detach(id);
            return;
        }
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return;
        };
        let how = if hup {
            "detached and SIGHUP"
        } else {
            "detached"
        };
        let message = self
            .model
            .sessions
            .get(&s)
            .map(|s| format!("{how} (from session {})", s.name));
        self.exit_attached(id, 0, message, hup);
    }

    /// `server_client_exec` (server-client.c:630-655): the client runs
    /// `shell -c command` in place of itself, `shell` being the session's
    /// `default-shell` (the server's, with no session) unless it fails
    /// `checkshell`. An empty command does nothing, and so does a control
    /// client: tmux sends it `MSG_EXEC`, but its client reads that only once
    /// attached (client.c `client_dispatch_attached`), after a `MSG_READY`
    /// that no control client is sent (cmd-attach-session.c,
    /// cmd-new-session.c), so it stays connected and attached.
    pub fn exec_client(&mut self, id: ClientId, command: &str) {
        if command.is_empty() || self.is_control(id) {
            return;
        }
        let tree = self
            .clients
            .get(&id)
            .and_then(|c| c.attached)
            .map_or(TreeId::GlobalSession, TreeId::Session);
        let shell = self.default_shell(tree);
        // MSG_EXEC takes the client out like MSG_DETACH: the terminal is
        // restored first, then the process is replaced.
        self.exit_attached_with(
            id,
            &ServerMsg::Exec {
                command: command.to_owned(),
                shell,
            },
        );
    }

    /// `server_client_dispatch_shell` (server-client.c:3065-3078): the
    /// global `default-shell`, or /bin/sh when it fails `checkshell`, for a
    /// `-c` client to run its command with; then the connection closes
    /// (`proc_kill_peer`). The command is the client's own: `Exec`'s is
    /// empty.
    pub(crate) fn send_shell(&mut self, id: ClientId) {
        let shell = self.default_shell(TreeId::GlobalSession);
        self.send(
            id,
            &ServerMsg::Exec {
                command: String::new(),
                shell,
            },
        );
        if let Some(c) = self.clients.get_mut(&id) {
            c.closing = true;
        }
        self.flush_client(id);
    }

    /// `server_client_suspend` (server-client.c:598-610): the terminal is
    /// restored (`tty_stop_tty`) and the client told to stop itself. A
    /// client without a session, on its way out or already suspended is
    /// left alone. So is a control client, which tmux marks suspended for
    /// good (it never reads `MSG_SUSPEND`, so never wakes) and starves of pane
    /// output: compat/DIVERGENCES.md D-057.
    pub fn suspend_client(&mut self, id: ClientId) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        if c.attached.is_none() || c.suspended || c.closing || c.dead || c.control.is_some() {
            return;
        }
        self.send_teardown(id);
        if let Some(c) = self.clients.get_mut(&id) {
            c.suspended = true;
            c.stopped = true;
        }
        self.send(id, &ServerMsg::Suspend);
    }

    /// `server_lock_client` (server-fn.c:197-218): the terminal is
    /// restored, then the alternate screen entered and cleared for
    /// `lock-command`, which the client runs in the foreground before it
    /// answers `Unlock`. Control clients, suspended clients and an empty
    /// or oversized command are left alone.
    pub fn lock_client(&mut self, id: ClientId) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        if c.suspended || c.closing || c.dead || c.control.is_some() {
            return;
        }
        let Some(s) = c.attached else { return };
        let command = self
            .model
            .options
            .get(TreeId::Session(s), "lock-command")
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default();
        // MAX_IMSGSIZE - IMSG_HEADER_SIZE, with the NUL.
        if command.is_empty() || command.len() + 1 > 16384 - 16 {
            return;
        }
        self.send_teardown(id);
        // tty_raw: smcup, clear, E3.
        if let Some(term) = self.clients.get(&id).and_then(|c| c.term.as_ref()) {
            let bytes = crate::render::lock_screen(term);
            self.send(id, &ServerMsg::Frame(bytes));
        }
        if let Some(c) = self.clients.get_mut(&id) {
            c.suspended = true;
        }
        self.send(id, &ServerMsg::Lock { command });
    }

    /// `server_lock_session` (server-fn.c:185-194): every client on `s`.
    pub fn lock_session(&mut self, s: SessionId) {
        for id in self.session_clients(s) {
            self.lock_client(id);
        }
    }

    /// `server_lock` (server-fn.c:174-183): every client with a session.
    pub fn lock_server(&mut self) {
        for id in self.attached_clients() {
            self.lock_client(id);
        }
    }

    /// `session_update_activity`'s timer (session.c:262-272): disarmed,
    /// then armed for `lock-after-time` seconds if `s` has a client.
    pub(crate) fn arm_lock_timer(&mut self, s: SessionId) {
        self.lock_timers.remove(&s);
        if !self.attached_sessions().contains(&s) {
            return;
        }
        let secs = self
            .model
            .number_option(TreeId::Session(s), "lock-after-time");
        if let Ok(secs @ 1..) = u64::try_from(secs)
            && let Some(at) = Instant::now().checked_add(Duration::from_secs(secs))
        {
            self.lock_timers.insert(s, at);
        }
    }

    /// `session_lock_timer` (session.c:232-245): a session still with a
    /// client when its timer runs out is locked. The timer is not armed
    /// again until the session sees activity.
    fn lock_timer_fire(&mut self, now: Instant) {
        let due: Vec<SessionId> = self
            .lock_timers
            .iter()
            .filter(|&(_, &at)| at <= now)
            .map(|(&s, _)| s)
            .collect();
        if due.is_empty() {
            return;
        }
        let attached = self.attached_sessions();
        for s in due {
            self.lock_timers.remove(&s);
            if attached.contains(&s) {
                self.lock_session(s);
            }
        }
        self.recalculate_sizes();
    }

    /// `MSG_WAKEUP` and `MSG_UNLOCK` (server-client.c:2741-2763): the
    /// client is back (SIGCONT, or the lock command exited). The terminal
    /// is started again and redrawn in full.
    fn wakeup_client(&mut self, id: ClientId) {
        let stamp = self.model.touch();
        let Some(c) = self.clients.get_mut(&id).filter(|c| c.suspended) else {
            return;
        };
        c.suspended = false;
        c.stopped = false;
        let Some(s) = c.attached.filter(|_| !c.closing) else {
            return;
        };
        c.activity = stamp;
        c.activity_secs = now_epoch();
        c.compositor.invalidate();
        // tty_start_tty -> tty_invalidate: the modes are written again.
        c.mouse.invalidate();
        c.cursor.restart();
        let term = c.term.clone();
        // tty_start_tty: the startup modes without the terminal queries,
        // which tty_send_requests sends only once.
        if let Some(term) = term {
            let rows = self.tty_size(id).map_or(24, |(_, r)| u32::from(r));
            let clear = self.clear_on_attach();
            self.send(
                id,
                &ServerMsg::Frame(crate::render::restart(&term, clear, rows)),
            );
        }
        self.redraw_client(id);
        self.recalculate_sizes();
        self.model.touch_session(s);
        self.arm_lock_timer(s);
    }

    /// `default-shell` of `tree`, or /bin/sh when `checkshell` fails.
    pub(crate) fn default_shell(&self, tree: TreeId) -> PathBuf {
        let configured = self.model.options.get(tree, "default-shell").map_or_else(
            || "/bin/sh".to_owned(),
            |e| e.value.to_text(e.def, None, false),
        );
        if check_shell(Path::new(&configured)) {
            PathBuf::from(configured)
        } else {
            PathBuf::from("/bin/sh")
        }
    }

    fn exit_attached(&mut self, id: ClientId, code: i32, message: Option<String>, hup: bool) {
        self.exit_attached_with(id, &ServerMsg::Exit { code, message, hup });
    }

    /// `tty_stop_tty`: the teardown escapes, unless the terminal is
    /// stopped already (suspended).
    fn send_teardown(&mut self, id: ClientId) {
        let clear = self.clear_on_attach();
        let bytes = self
            .clients
            .get_mut(&id)
            .filter(|c| !c.suspended)
            .and_then(|c| {
                c.decoder.clear_winsize_query();
                let term = c.term.as_deref()?;
                Some(crate::render::teardown(term, clear, &c.cursor))
            });
        if let Some(bytes) = bytes {
            self.send(id, &ServerMsg::Frame(bytes));
        }
    }

    /// `clear-on-attach`: whether a client's terminal is started on the
    /// alternate screen (tty.c:357, 487, 512).
    fn clear_on_attach(&self) -> bool {
        self.model.number_option(TreeId::Server, "clear-on-attach") != 0
    }

    fn exit_attached_with(&mut self, id: ClientId, last: &ServerMsg) {
        // A suspended or locked client reads this once it is back. A
        // locked one is in its lock command, so tmux has its MSG_UNLOCK
        // before its MSG_EXITING; that starts the terminal again while the
        // client still has its session (server-client.c:2741-2763), so
        // tty_close writes the teardown, taking it off the lock screen. A
        // stopped one reads the detach before it sends MSG_WAKEUP, which
        // then finds no session: its terminal, handed back at the stop, is
        // never started or torn down again. Nor is one whose session is
        // gone (kill-session).
        let session_alive = |server: &Self, c: &Client| {
            c.attached
                .is_some_and(|s| server.model.sessions.contains_key(&s))
        };
        if let Some(c) = self.clients.get(&id)
            && c.suspended
            && !c.stopped
            && session_alive(self, c)
            && let Some(c) = self.clients.get_mut(&id)
        {
            c.suspended = false;
        }
        self.send_teardown(id);
        self.send(id, last);
        let left = self.client_window(id);
        if let Some(c) = self.clients.get_mut(&id) {
            c.left_session = c.attached.or(c.left_session);
            c.attached = None;
            c.closing = true;
        }
        // MSG_EXITING: server_client_set_session(c, NULL) looks at the
        // focus of the window the client left (server-client.c:462-463),
        // before server_client_lost fires client-detached.
        self.update_focus(left);
        // server_client_set_session(c, NULL) then recalculate_sizes
        // (server-client.c:2733-2738): the clients left size the windows.
        self.recalculate_sizes();
        self.flush_client(id);
    }

    /// The `escape-time` server option.
    fn escape_time(&self) -> Duration {
        let ms = self
            .model
            .number_option(vtmux_core::options::TreeId::Server, "escape-time");
        Duration::from_millis(u64::try_from(ms).unwrap_or(0))
    }

    /// Input from an attached terminal client: decode it into keys
    /// (tty-keys.c) and hand each to the key tables
    /// ([`Server::handle_key`], `server_client_key_callback`).
    pub fn on_client_input(&mut self, id: ClientId, bytes: &[u8]) -> Result<(), EdgeError> {
        self.client_input(id, bytes, Fed::Read)
    }

    /// [`Self::on_client_input`], for bytes read now or given back.
    #[expect(clippy::too_many_lines, reason = "dispatches every Event variant")]
    fn client_input(&mut self, id: ClientId, bytes: &[u8], fed: Fed) -> Result<(), EdgeError> {
        // CLIENT_UNATTACHEDFLAGS (server-client.c:1460): a suspended
        // client's keys go nowhere.
        let Some(s) = self
            .clients
            .get(&id)
            .filter(|c| c.control.is_none() && !c.suspended)
            .and_then(|c| c.attached)
        else {
            return Ok(());
        };
        // A session killed meanwhile has its clients told to exit once the
        // command's events are handled, and keys that come before that
        // go nowhere: tmux has already set `c->session` NULL
        // (server-fn.c `server_destroy_session`) and
        // `server_client_handle_key` ignores a client without one.
        if self.model.current_of(s).is_none() {
            return Ok(());
        }
        let escape_time = self.escape_time();
        let c = self
            .clients
            .get_mut(&id)
            .ok_or(EdgeError::NoCurrentClient)?;
        c.decoder.escape_time = Some(escape_time);
        let now = Instant::now();
        let events = fed.decode(&mut c.decoder, bytes, now);
        if !events.is_empty() {
            // The repeat timer fires before keys that arrive after it.
            self.expire_repeat(now);
        }
        let mut events = events.into_iter().peekable();
        while let Some((event, raw)) = events.next() {
            let Some(c) = self
                .clients
                .get_mut(&id)
                .filter(|c| c.attached.is_some() && !c.suspended)
            else {
                break;
            };
            match event {
                crate::input::Event::Ignore => {}
                crate::input::Event::Mouse(m, bytes) => {
                    self.handle_mouse_input(id, m, bytes, false);
                }
                crate::input::Event::Clipboard(..)
                | crate::input::Event::PixelSize(..)
                | crate::input::Event::Colour(..)
                | crate::input::Event::Palette(..)
                | crate::input::Event::Theme(_) => self.client_report(id, event),
                crate::input::Event::Sync(sync) => {
                    // tty_keys_sync: only a supported reply changes anything,
                    // and tty_update_features redraws the client.
                    if let (true, Some(term)) = (sync, &mut c.term) {
                        std::rc::Rc::make_mut(term).sync_supported();
                        c.term_replies.push(snapshot::TermReply::Sync);
                        self.update_features(id);
                    }
                }
                crate::input::Event::DeviceAttributes(params) => {
                    if let Some(term) = &mut c.term {
                        std::rc::Rc::make_mut(term).device_attributes(&params);
                        c.term_replies.push(snapshot::TermReply::Da(params));
                    }
                    self.update_features(id);
                }
                crate::input::Event::DeviceAttributes2(first) => {
                    if let Some(term) = &mut c.term {
                        std::rc::Rc::make_mut(term).secondary_device_attributes(first);
                        c.term_replies.push(snapshot::TermReply::Da2(first));
                    }
                    self.update_features(id);
                }
                crate::input::Event::ExtendedDeviceAttributes(text) => {
                    if let Some(term) = &mut c.term {
                        std::rc::Rc::make_mut(term).extended_device_attributes(&text);
                        c.term_replies.push(snapshot::TermReply::Xtversion(text));
                    }
                    self.update_features(id);
                }
                crate::input::Event::Paste(start) => {
                    self.handle_key0(id, crate::key_dispatch::KeyKind::Paste(start), None);
                }
                crate::input::Event::Focus(focused) => {
                    // tty_keys_next (tty-keys.c:1030-1039): focus out is the
                    // pane's focus-out then client-focus-out, focus in is
                    // client-focus-in then the pane's focus-in; then the key
                    // callback's activity update. Focus events are not keys
                    // and reach no table (server-client.c:1523).
                    c.focused = focused;
                    if focused {
                        self.fire_client("client-focus-in", id);
                        self.update_focus(self.client_window(id));
                    } else {
                        self.update_focus(self.client_window(id));
                        self.fire_client("client-focus-out", id);
                    }
                    // server_client_handle_key0 with the focus key: a
                    // message or a prompt (`-k` names it) may take it, and
                    // then there is no key callback.
                    let key = if focused {
                        vtmux_core::keys::Key::FOCUS_IN
                    } else {
                        vtmux_core::keys::Key::FOCUS_OUT
                    };
                    let taken = self.clients.get_mut(&id).is_none_or(|c| c.status.key())
                        || self.popup_key(id, key, None)
                        || self.menu_key(id, key, None)
                        || self.prompts_key(id, key);
                    if !taken {
                        self.touch_client(id);
                        if focused {
                            self.update_latest(id);
                        }
                    }
                }
                crate::input::Event::Key(key) => {
                    if let Some(p) = self.can_merge_paste_keys(id) {
                        let mut merged = raw;
                        let mut count: u32 = 1;
                        if events
                            .peek()
                            .is_some_and(|(e, _)| matches!(e, crate::input::Event::Key(_)))
                        {
                            merged.reserve(events.len());
                            while events
                                .peek()
                                .is_some_and(|(e, _)| matches!(e, crate::input::Event::Key(_)))
                            {
                                let (_, next_raw) = events.next().expect("peeked");
                                merged.extend_from_slice(&next_raw);
                                count = count.wrapping_add(1);
                            }
                        }
                        self.cmd_number = self.cmd_number.wrapping_add(count);
                        self.touch_client(id);
                        self.paste_to_pane(p, &merged);
                    } else {
                        // server_client_handle_key0: open overlays and prompts
                        // see the key now. Queued keys recheck when they run.
                        self.handle_key0(id, crate::key_dispatch::KeyKind::Key(key, raw), None);
                    }
                }
            }
        }
        self.cmdq_process();
        self.flush_pane_writes();
        Ok(())
    }

    /// Whether adjacent decoded `Event::Key` events from `id` can be merged
    /// and written directly via [`Self::paste_to_pane`] without going through
    /// the command queue.
    ///
    /// Requires `c.pasting` and an empty client command queue (paste markers,
    /// mouse events, and waiting commands live on that queue, so any queued
    /// item invalidates direct delivery and ordering). Falls back to per-key
    /// handling whenever any immediate overlay, prompt, status message, modal
    /// or non-writable pane, or `window.latest` update could apply.
    fn can_merge_paste_keys(&self, id: ClientId) -> Option<PaneId> {
        let c = self.clients.get(&id)?;
        if c.suspended
            || c.flags.read_only
            || !c.pasting
            || !self.cmdq.queue_empty(Some(id))
            || c.status.message().is_some()
            || c.status.prompt().is_some()
            || c.popup.is_some()
        {
            return None;
        }
        let s = c.attached?;
        if self.client_pane_prompt(id).is_some() {
            return None;
        }
        let (_, w, p) = self.model.current_of(s)?;
        let window = self.model.windows.get(&w)?;
        if window.menu.is_some() || window.latest != Some(id) || window.panes.modal == Some(p) {
            return None;
        }
        let pane = self.model.panes.get(&p)?;
        if !pane.modes.is_empty() || pane.capture_keys || pane.exited || pane.io.is_none() {
            return None;
        }
        Some(p)
    }

    /// `server_client_key_callback`'s activity update: the client's and the
    /// session's (server-client.c:1465-1469).
    pub(crate) fn touch_client(&mut self, id: ClientId) {
        let stamp = self.model.touch();
        let Some(c) = self.clients.get_mut(&id) else {
            return;
        };
        c.activity = stamp;
        c.activity_secs = now_epoch();
        c.keys.activity = Instant::now();
        if let Some(s) = c.attached {
            self.model.touch_session(s);
            self.arm_lock_timer(s);
        }
    }

    /// `session_set_current` and `window_set_active_pane` run
    /// `window_update_focus` for the windows they change when `focus-events`
    /// is on; looking at every window after a command finds the same changes.
    ///
    /// The D34 focus scan runs once, first: what the focus updates change
    /// (pane focus flags, focus reports, queued events) is nothing it reads.
    pub(crate) fn update_focus_all(&mut self) {
        self.program_status_focus_scan();
        // A window gone (killed, or its last link with its session) is
        // never looked at again.
        if !self.focus_stale.is_empty() {
            let windows = &self.model.windows;
            self.focus_stale.retain(|w| windows.contains_key(w));
        }
        if self.model.number_option(TreeId::Server, "focus-events") == 0 {
            return;
        }
        let windows: Vec<_> = self
            .model
            .windows
            .keys()
            .filter(|w| !self.focus_stale.contains(w))
            .copied()
            .collect();
        for w in windows {
            self.update_focus_scanned(Some(w));
        }
    }

    /// The window a client is looking at.
    pub(crate) fn client_window(&self, id: ClientId) -> Option<WindowId> {
        let s = self.clients.get(&id)?.attached?;
        Some(self.model.current_of(s)?.1)
    }

    /// `window_update_focus` (window.c:707-713): the window's active pane.
    pub(crate) fn update_focus(&mut self, w: Option<WindowId>) {
        self.program_status_focus_scan();
        self.update_focus_scanned(w);
    }

    /// [`Self::update_focus`] after the focus scan has run.
    fn update_focus_scanned(&mut self, w: Option<WindowId>) {
        let Some(p) = w
            .and_then(|w| self.model.windows.get(&w))
            .map(Window::active)
        else {
            return;
        };
        if let Some(ev) = self.pane_focus_scanned(p) {
            self.model.push_event(ev);
        }
    }

    /// `window_pane_update_focus` (window.c:716-752): a pane is focused
    /// when it is its window's active pane and a focused client looks at
    /// the window. A change is reported to a pane that asked for it
    /// (`?1004h`) and is the pane-focus-in/out event returned.
    pub(crate) fn pane_focus(&mut self, p: PaneId) -> Option<crate::events::Event> {
        self.program_status_focus_scan();
        self.pane_focus_scanned(p)
    }

    /// [`Self::pane_focus`] after the focus scan has run.
    fn pane_focus_scanned(&mut self, p: PaneId) -> Option<crate::events::Event> {
        let pane = self.model.panes.get(&p)?;
        if pane.exited {
            return None;
        }
        let w = pane.window;
        self.focus_stale.remove(&w);
        let window = self.model.windows.get(&w);
        let active = window.map(Window::active) == Some(p);
        // window.c:731: not while the window has a menu up.
        let focused = active
            && window.is_some_and(|x| x.menu.is_none())
            && self.clients.values().any(|c| {
                c.focused
                    && c.popup.is_none()
                    && c.attached
                        .and_then(|s| self.model.current_of(s))
                        .is_some_and(|(_, cw, _)| cw == w)
            });
        let pane = self.model.panes.get_mut(&p)?;
        if focused == pane.focused {
            return None;
        }
        pane.focused = focused;
        if pane.term.focus_events() {
            if let Some(io) = pane.io.as_mut() {
                io.write(if focused { b"\x1b[I" } else { b"\x1b[O" });
            }
            self.pane_output_queued(p);
        }
        // window.c:741-747.
        let name = if focused {
            "pane-focus-in"
        } else {
            "pane-focus-out"
        };
        let ev = crate::events::Event::new(name)
            .target(crate::target::Found::from_pane(&self.model, p))
            .pane("pane", p)
            .window(&self.model, "window", w);
        Some(ev)
    }

    /// The pane a client's keys go to (`cmd_find_from_client`).
    pub(crate) fn client_pane(&self, id: ClientId) -> Option<PaneId> {
        let s = self.clients.get(&id)?.attached?;
        Some(self.model.current_of(s)?.2)
    }

    /// `window_pane_key`: the key from client `c` goes to the pane's shown
    /// mode if it is in one, else encoded to the program, and with
    /// `synchronize-panes` to the window's other panes
    /// (`window_pane_copy_key`, each encoded for its own screen).
    pub(crate) fn forward_key(&mut self, p: PaneId, c: Option<ClientId>, key: &crate::keys::Key) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        // A pane in a mode gives the key to the mode, and copy mode takes
        // keys only through its table (no `key` callback).
        if !pane.modes.is_empty() {
            self.mode_key(p, c, key.to_core(), true);
            return;
        }
        let Some(modes) = self.model.key_modes_now(p) else {
            return;
        };
        let bytes = crate::keys::encode(key, modes);
        self.write_pane(p, &bytes);
        self.copy_to_synchronized(p, |server, other| {
            server
                .model
                .key_modes(other)
                .map(|m| crate::keys::encode(key, m))
                .unwrap_or_default()
        });
    }

    /// `window_pane_paste` (window.c:2053-2069): bytes of a bracketed
    /// paste (a key or a mouse report, as the terminal sent them) to pane
    /// `p` and, with `synchronize-panes`, to its peers as they are. A pane
    /// in a mode gets nothing.
    pub(crate) fn paste_to_pane(&mut self, p: PaneId, bytes: &[u8]) {
        if self.model.panes.get(&p).is_none_or(|x| !x.modes.is_empty()) {
            return;
        }
        self.write_pane(p, bytes);
        self.copy_to_synchronized(p, |_, _| bytes.to_vec());
    }

    /// `window_pane_copy_key` / `window_pane_copy_paste` (window.c:2019-2050)
    /// after a write to pane `p`: with `synchronize-panes` on for `p`, and
    /// `p` taking input (no mode, a program, input not off), every other
    /// pane of the window with the option on that is not in a mode, has a
    /// program, takes input and is visible (not hidden by a zoom) gets the
    /// bytes `bytes_for` makes for it.
    pub(crate) fn copy_to_synchronized(
        &mut self,
        p: PaneId,
        bytes_for: impl Fn(&Self, PaneId) -> Vec<u8>,
    ) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        if !pane.modes.is_empty() || pane.io.is_none() || pane.input_off {
            return;
        }
        for other in self.model.synchronized_peers(p) {
            if let Some(o) = self.model.panes.get_mut(&other) {
                o.end_dead_kitty_grants();
            }
            let bytes = bytes_for(self, other);
            if let Some(o) = self.model.panes.get_mut(&other)
                && let Some(io) = o.io.as_mut()
            {
                io.queue(&bytes);
                o.last_input_at = Some(Instant::now());
                self.pane_writes.insert(other);
            }
        }
    }

    /// Bytes to a pane's PTY, unless its input is off (window.c:2095),
    /// written by [`Self::flush_pane_writes`] once the keys at hand are
    /// handled. A write straight to the pane meanwhile (`paste-buffer`, a
    /// query's reply) writes these first, so the order holds.
    pub(crate) fn write_pane(&mut self, p: PaneId, bytes: &[u8]) {
        let Some(pane) = self.model.panes.get_mut(&p) else {
            return;
        };
        if let Some(io) = pane.io.as_mut().filter(|_| !pane.input_off) {
            io.queue(bytes);
            pane.last_input_at = Some(Instant::now());
            self.pane_writes.insert(p);
        }
    }

    /// Write what [`Self::write_pane`] queued: after a client's input,
    /// and before the loop waits.
    fn flush_pane_writes(&mut self) {
        for p in std::mem::take(&mut self.pane_writes) {
            if let Some(io) = self.model.panes.get_mut(&p).and_then(|x| x.io.as_mut()) {
                io.flush();
            }
            self.pane_output_queued(p);
        }
    }

    /// This turn's frames, then the command clients whose commands are
    /// done ([`Self::pending_exits`]) and the format jobs; the turn's pane
    /// redraws and bursts are used up.
    fn render_and_exit(&mut self) {
        // D33: a lowered `vtmux-graphics-limit` evicts at once.
        self.model.balance_graphics(None, Instant::now());
        self.render_clients();
        self.release_hidden_screens(Instant::now());
        let exits = std::mem::take(&mut self.pending_exits);
        if !exits.is_empty() && self.exits_once_told(&exits) {
            self.close_listener();
        }
        for (id, code) in exits {
            self.finish_client(id, code);
        }
        self.format_jobs_flush();
        self.model.redraw_panes.clear();
        self.burst_started.clear();
        self.output_burst.clear();
        self.activity_fired.clear();
        self.mode_drawn.clear();
    }

    /// Whether client `id` takes no frame now: the server is exiting, its
    /// session is gone, or it is suspended (its terminal is not ours).
    fn render_skips(&mut self, id: ClientId, s: SessionId) -> bool {
        // Gone while an earlier client of the turn was drawn or let go.
        let Some(c) = self.clients.get(&id) else {
            return true;
        };
        let suspended = c.suspended;
        if self.shutdown {
            // server_send_exit (server.c:321-323): a suspended client
            // is dropped, not told.
            if suspended {
                self.drop_client(id);
            } else {
                self.exit_attached(id, 1, Some("server exited".into()), false);
            }
            return true;
        }
        if self.model.current_of(s).is_none() {
            self.exit_attached(id, 0, Some("exited".into()), false);
            return true;
        }
        // server_client_check_redraw (server-client.c:2510); a client
        // re-attaching across an upgrade is drawn once it is back (one with
        // a token not sent yet, while the dry run runs, is drawn as any).
        if suspended
            || self.clients[&id]
                .reattach
                .is_some_and(|r| r.deadline.is_some())
        {
            let client = self.clients.get_mut(&id).expect("client");
            client.passthrough.clear();
            client.notifications.clear();
            return true;
        }
        false
    }

    /// Client `id` (on session `s`) redraws more than its panes this
    /// frame: `CLIENT_REDRAWWINDOW`, `CLIENT_REDRAWBORDERS` or
    /// `CLIENT_REDRAWSTATUS`. `redraw_draw` then expands the border styles of
    /// its window's panes again (screen-redraw.c:1726-1731).
    fn redraw_pending(&self, id: ClientId, s: SessionId) -> bool {
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        let pending = client.status.redraw_pending();
        if pending && let Some((_, w, _)) = self.model.current_of(s) {
            client.window_cache.borders.forget(&self.model, w);
        }
        pending
    }

    /// `tty_set_italics` (tty.c:728-740): with `default-terminal` screen
    /// or `screen-*`, italics are written as standout.
    fn italics_as_standout(&self) -> bool {
        let t = self
            .model
            .options
            .get(TreeId::Server, "default-terminal")
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default();
        t == "screen" || t.starts_with("screen-")
    }

    /// Whether client `id` (on session `s`) cannot have changed on a
    /// pane-output-only turn and can skip [`Self::render_client`] outright.
    /// Conservative: any pending redraw, overlay, mode, popup, prompt,
    /// graphics, deferred frame, queued passthrough/notification, or dirty
    /// pane in `id`'s active window falls through to a full render.
    fn is_idle_bystander(
        &self,
        id: ClientId,
        s: SessionId,
        dirty_pane_windows: &BTreeSet<WindowId>,
        flushed: &BTreeMap<PaneId, Vec<bool>>,
    ) -> bool {
        if self.shutdown || self.graphics_tick.is_some() {
            return false;
        }
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        if client.suspended
            || client.reattach.is_some_and(|r| r.deadline.is_some())
            || client.frame_owed
            || client.status.redraw_pending()
            || !client.status.quiet()
            || client.popup.is_some()
            || !client.passthrough.is_empty()
            || !client.notifications.is_empty()
            || client.graphics.holds_any()
            || client.window_cache.plain.get().is_none()
            || client.window_cache.format_style.get()
        {
            return false;
        }
        let Some(tty) = client.hello.as_ref().and_then(|h| h.tty.as_ref()) else {
            return false;
        };
        let (cols, rows) = crate::resize::drawn_size(tty.cols, tty.rows);
        if !client.compositor.shows(cols, rows) {
            return false;
        }
        let Some((_, w, _)) = self.model.current_of(s) else {
            return false;
        };
        if dirty_pane_windows.contains(&w) || self.focus_stale.contains(&w) {
            return false;
        }
        let Some(window) = self.model.windows.get(&w) else {
            return false;
        };
        if window.menu.is_some() {
            return false;
        }
        let check_redraw = !self.model.redraw_panes.is_empty();
        let check_burst = !self.burst_started.is_empty();
        let check_mode_drawn = !self.mode_drawn.is_empty();
        let check_flushed = !flushed.is_empty();
        for p in &window.panes.panes {
            let Some(pane) = self.model.panes.get(p) else {
                return false;
            };
            if !pane.modes.is_empty() || pane.prompt.is_some() || pane.term.has_sync_flush() {
                return false;
            }
            if (check_redraw && self.model.redraw_panes.contains(p))
                || (check_burst && self.burst_started.contains(p))
                || (check_mode_drawn && self.mode_drawn.contains(p))
                || (check_flushed && flushed.contains_key(p))
            {
                return false;
            }
        }
        true
    }

    fn render_clients(&mut self) {
        // Work from here on (during the render or after it) is drawn by
        // the next render, so it is not "since the last render".
        self.rendered_work = self.turn_work;
        let dirty_pane_windows = std::mem::take(&mut self.dirty_pane_windows);
        let pane_only =
            self.non_pane_work == self.rendered_non_pane_work && !dirty_pane_windows.is_empty();
        self.rendered_non_pane_work = self.non_pane_work;
        let attached: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.control.is_none() && c.attached.is_some())
            .map(|(&id, _)| id)
            .collect();
        // The rows each pane wrote under synchronized output that ended,
        // drawn whole for every client ([`Self::force_sync_flush`]).
        let mut flushed: BTreeMap<PaneId, Vec<bool>> = BTreeMap::new();
        // What the clients before this one drew, for those after it.
        let mut turn = crate::render::share::Turn::default();
        self.update_moved_offsets();
        // D33: every pane's placements, read once for every client.
        self.graphics_tick = self.model.graphics_used.then(|| {
            Rc::new(crate::render::graphics::Tick::build(
                &self.model,
                &mut self.graphics_ids,
            ))
        });
        // Every client of the turn sees one time and one foreground
        // process per pane (crate::live).
        self.model.live.hold();
        for id in attached {
            // Its session as of its turn: letting an earlier client go can
            // move it on (server_check_unattached, then detach-on-destroy).
            let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
                continue;
            };
            if pane_only && self.is_idle_bystander(id, s, &dirty_pane_windows, &flushed) {
                #[cfg(test)]
                if let Some(c) = self.clients.get(&id) {
                    c.window_cache
                        .bystander_skipped
                        .set(c.window_cache.bystander_skipped.get() + 1);
                }
                continue;
            }
            #[cfg(test)]
            if self.sharing == crate::render::share::Sharing::Off {
                turn = crate::render::share::Turn::default();
            }
            let before = self.clients.len();
            self.render_client(id, s, &mut flushed, &mut turn);
            if self.clients.len() != before {
                // A client went, and the model may have changed with it.
                turn.forget_draws();
            }
        }
        self.model.live.release();
    }

    /// Client `id`'s frame of this turn ([`Self::render_clients`]).
    #[expect(clippy::too_many_lines, reason = "one frame's steps")]
    fn render_client(
        &mut self,
        id: ClientId,
        s: SessionId,
        flushed: &mut BTreeMap<PaneId, Vec<bool>>,
        turn: &mut crate::render::share::Turn,
    ) {
        if self.render_skips(id, s) {
            return;
        }
        let client = &self.clients[&id];
        let Some(tty) = client.hello.as_ref().and_then(|h| h.tty.as_ref()) else {
            return;
        };
        let Some(mut caps) = client.caps else {
            return;
        };
        caps.overlay = client.popup.is_some();
        caps.attrs.italics_as_standout = self.italics_as_standout();
        caps.graphics = self.graphics_client(client, caps);
        let (cols, rows) = crate::resize::drawn_size(tty.cols, tty.rows);
        let queued = client.unacked.bytes;
        let lines = u16::try_from(self.status_line_size(client)).unwrap_or(u16::MAX);
        let client = self.clients.get_mut(&id).expect("client");
        client.frame_owed = true;
        if !client.compositor.ready(queued, cols, rows) {
            // tty_add drops what comes while the client is blocked.
            client.passthrough.clear();
            client.notifications.clear();
            return;
        }
        if self.defer_frame(id, s, queued) {
            // tty_cmd_rawstring writes the payloads to `tty->out` as they
            // come, whether a redraw is deferred or not; they count
            // towards the block threshold like any output, so a client
            // that stops reading blocks and the rest is dropped
            // (tty_add) instead of piling up here.
            self.send_passthrough(id, caps);
            return;
        }
        if let Some(c) = self.clients.get_mut(&id) {
            c.frame_owed = false;
        }
        if self.redraw_stops_sync(id, s) {
            // The drawings so far showed the panes still held.
            turn.forget_draws();
        }
        if let Some((_, w, _)) = self.model.current_of(s)
            && let Some(window) = self.model.windows.get(&w)
        {
            for &p in &window.panes.panes {
                if let Some(pane) = self.model.panes.get_mut(&p)
                    && let Some(rows) = pane.term.take_sync_flush()
                {
                    flushed.insert(p, rows);
                }
            }
        }
        // screen-redraw.c redraw_set_context: the scene sits below a
        // top status (REDRAW_STATUS_TOP) and above a bottom one.
        let area = rows.saturating_sub(lines);
        let top = self.model.status_top(TreeId::Session(s));
        let scene_y = if top { lines } else { 0 };
        // TTY_FREEZE (status.c:385-386, tty.c:1646): under a message
        // pane output is not written, so the terminal keeps the pane
        // content it shows until a full redraw (server_redraw_client)
        // or the message clears. Borders and pane status lines still
        // draw (CLIENT_REDRAWBORDERS is not frozen).
        let redrawing = self.redraw_pending(id, s);
        let (jobs, window_jobs) = self.redraw_jobs(id, redrawing);
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let frozen = client.status.hold_window();
        let held = frozen
            .then(|| client.compositor.shown_rows(cols, rows, scene_y, area))
            .flatten()
            .map(<[vtmux_vt::Cell]>::to_vec);
        // The popup's rectangle is frozen the same way: its job's
        // output is not written under a prompt (tty.c:1646), so the
        // terminal keeps what it shows until a full redraw.
        let held_popup = frozen
            .then(|| client.compositor.shown_rows(cols, rows, 0, rows))
            .flatten()
            .map(<[vtmux_vt::Cell]>::to_vec);
        let repeat = !redrawing
            && !frozen
            && self.repeats_plain_frame(id, s, caps, (cols, rows), (scene_y, area));
        let plain = !frozen
            && self
                .plain_frame(id, s, caps, (cols, rows), (scene_y, area))
                .is_some();
        let drawing = self.window_drawing(id, s, caps, cols, (scene_y, area), &window_jobs, turn);
        let cache = &self.clients[&id].window_cache;
        if let Some(d) = &drawing {
            if repeat && !d.composed && cache.plain.get().is_some_and(|p| p.cursor == d.cursor) {
                #[cfg(test)]
                cache.skipped.set(cache.skipped.get() + 1);
                let mut frame = Vec::new();
                self.add_outer_modes(id, &mut frame);
                if !frame.is_empty() {
                    self.send(id, &ServerMsg::Frame(frame));
                }
                self.send_passthrough(id, caps);
                return;
            }
            if let Some(mut p) = cache.plain.get() {
                p.cursor = d.cursor;
                cache.plain.set(Some(p));
            }
        }
        self.force_sync_flush(id, s, flushed, scene_y, area);
        let at = (scene_y, area, lines, top);
        let shared = drawing
            .as_ref()
            .filter(|_| plain)
            .and_then(|d| self.take_plain_frame(id, s, caps, (cols, rows), at, d, &jobs, turn));
        let mut frame = if let Some(frame) = shared {
            frame
        } else {
            let held = (held.as_deref(), held_popup.as_deref());
            let drawing = drawing.as_ref();
            self.draw_frame(
                id,
                s,
                caps,
                (cols, rows),
                at,
                plain,
                held,
                drawing,
                jobs,
                turn,
            )
        };
        self.add_outer_modes(id, &mut frame);
        if redrawing {
            let ahead = self.redraw_head(id, s);
            frame.splice(0..0, ahead);
        }
        self.frame_graphics(id, caps, &mut frame);
        if !frame.is_empty() {
            self.send(id, &ServerMsg::Frame(frame));
        }
        self.send_passthrough(id, caps);
    }

    /// D33: whether client `id` (`client`) draws panes' kitty graphics, and
    /// with what cell size: while a pane has any, for a terminal that
    /// identifies as Ghostty (as D30) and writes the RGB colours and
    /// underline colours placeholder cells name their image with. Never a
    /// control client (no frames).
    fn graphics_client(&self, client: &Client, caps: crate::render::Caps) -> Option<(u32, u32)> {
        let ghostty = client
            .term
            .as_ref()
            .is_some_and(|t| crate::notify::is_ghostty(t.term_type()));
        (self.graphics_tick.is_some() && ghostty && caps.rgb && caps.attrs.underline_rgb)
            .then_some(client.cell_pixels)
    }

    /// D33: client `id`'s uploads before `frame` and frees after it, for
    /// the screen it now shows ([`crate::render::graphics::ClientGraphics`]).
    /// A client that stopped drawing graphics frees what it holds.
    fn frame_graphics(&mut self, id: ClientId, caps: crate::render::Caps, frame: &mut Vec<u8>) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let empty = crate::render::graphics::Tick::default();
        let (tick, screen) = match (&self.graphics_tick, caps.graphics) {
            (Some(tick), Some(_)) => match client.compositor.last() {
                Some((screen, _)) => (tick.as_ref(), Some(screen)),
                None => return,
            },
            _ if client.graphics.holds_any() => (&empty, None),
            _ => return,
        };
        let blank = crate::render::blank(None, 1, 1);
        let panes = &self.model.panes;
        // Only the images of the panes it shows: the window its session
        // is on.
        let window = client
            .attached
            .and_then(|s| crate::target::Found::from_session(&self.model, s).window);
        let shows = |key: crate::render::graphics::ImageKey| {
            window.is_some() && panes.get(&key.pane).map(|p| p.window) == window
        };
        let (before, after) = client.graphics.frame(
            screen.unwrap_or(&blank),
            tick,
            &self.graphics_ids,
            shows,
            |key| {
                let term = &panes.get(&key.pane)?.term;
                if term.alternate_on() != key.alternate {
                    return None;
                }
                let (generation, px) = term.graphics_image(key.image)?;
                (generation == key.generation).then_some(px)
            },
        );
        if !before.is_empty() {
            frame.splice(0..0, before);
        }
        frame.extend(after);
    }

    /// Client `id`'s frame, drawn: its window `drawing`, status lines and
    /// popup (`held` and `held_popup` as frozen), then the compositor's
    /// frame of it ([`Self::frame_shared`]).
    #[expect(clippy::too_many_arguments, reason = "the frame's inputs")]
    fn draw_frame(
        &mut self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        (cols, rows): (u16, u16),
        (scene_y, area, lines, top): (u16, u16, u16, bool),
        plain: bool,
        (held, held_popup): (Option<&[vtmux_vt::Cell]>, Option<&[vtmux_vt::Cell]>),
        drawing: Option<&WindowDrawing>,
        jobs: crate::format_jobs::JobHandle,
        turn: &mut crate::render::share::Turn,
    ) -> Vec<u8> {
        // A plain frame's window rows are the composed rows and its status
        // rows the status line's, each tagged: the buffer keeps them.
        let keep = if plain { 0..rows } else { 0..0 };
        let Some(client) = self.clients.get_mut(&id) else {
            return Vec::new();
        };
        let (mut screen, mut tags, held_used) = client.compositor.buffer_used(cols, rows, keep);
        let window = (&mut screen, &mut tags[..], &held_used[..], plain);
        self.draw_window(id, s, caps, window, (scene_y, area), held, drawing);
        let status_tags = plain.then_some(tags.as_mut_slice());
        self.draw_status(
            id,
            s,
            caps,
            (&mut screen, status_tags),
            lines,
            top,
            jobs,
            turn,
        );
        // screen-redraw.c:1813: the overlay over everything else.
        self.draw_popup(id, caps, &mut screen, held_popup);
        let used = drawing.map_or_else(Vec::new, |d| {
            let compose = d.shared.composition.compose.borrow();
            compose.row_used(&tags, scene_y)
        });
        self.frame_shared(id, screen, (tags, used), caps, turn)
    }

    /// Client `id`'s plain frame taken from a client before it this turn
    /// without drawing it: when the screen it would draw (the rows of
    /// `drawing`'s composition and its status rows, by their tags, and the
    /// cursor) is the one that client's frame left, and its terminal shows
    /// what that client's showed ([`crate::render::Compositor::shows_as`]).
    /// The terminal's screen is then that client's, shared.
    #[expect(clippy::too_many_arguments, reason = "the frame's inputs")]
    fn take_plain_frame(
        &mut self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        (cols, rows): (u16, u16),
        (y, area, lines, top): (u16, u16, u16, bool),
        drawing: &WindowDrawing,
        jobs: &crate::format_jobs::JobHandle,
        turn: &mut crate::render::share::Turn,
    ) -> Option<Vec<u8>> {
        turn.frames(caps, (cols, rows)).next()?;
        let status = self.prepare_status(id, s, caps, (cols, rows), lines, top, jobs.clone(), turn);
        let mut tags = vec![0; usize::from(rows)];
        let composition = &drawing.shared.composition;
        composition.compose.borrow().row_tags(&mut tags, y, area);
        let client = &self.clients[&id];
        if let Some(at) = status {
            let lines = tags.iter_mut().skip(usize::from(at));
            for (tag, &status) in lines.zip(client.status.tags()) {
                *tag = status;
            }
        }
        let compositor = &client.compositor;
        let same = turn.frames(caps, (cols, rows)).find(|f| {
            self.clients.get(&ClientId(f.leader)).is_some_and(|l| {
                let shows = (&l.compositor, f.forced.as_slice(), f.frame.as_slice());
                compositor.shows_as(shows, &tags, drawing.cursor)
            })
        })?;
        let leader = &self.clients[&ClientId(same.leader)].compositor;
        // Debug builds draw the frame and check it is the one taken.
        #[cfg(debug_assertions)]
        {
            let mut screen = crate::render::blank(None, cols, rows);
            let mut drawn = vec![0; usize::from(rows)];
            composition
                .compose
                .borrow()
                .copy_rows(&mut screen, y, area, &mut drawn);
            (screen.cursor, screen.cursor_visible) = drawing.cursor;
            client.status.paint(&mut screen, Some(&mut drawn), status);
            assert_eq!(drawn, tags, "the tags of a frame taken are its own");
            let own = compositor.clone().frame_tagged(screen, drawn, caps);
            assert_eq!(own, same.frame, "a frame taken is the client's own");
        }
        let leader = leader.clone_shown();
        let used = composition.compose.borrow().row_used(&tags, y);
        #[cfg(test)]
        {
            let (draws, frames, taken) = client.window_cache.shared.get();
            client.window_cache.shared.set((draws, frames, taken + 1));
        }
        let client = self.clients.get_mut(&id).expect("client");
        let compositor = &mut client.compositor;
        Some(compositor.take_shown_used(leader, tags, used, &same.frame))
    }

    /// Client `id`'s compositor's frame of `screen`: the bytes a client
    /// before it wrote this turn when its terminal showed the same and its
    /// new screen is the same ([`crate::render::Compositor::writes_as`]),
    /// else its own, offered to the clients after it. `screen` comes with
    /// its row tags and used columns ([`crate::render::used_cols`]).
    fn frame_shared(
        &mut self,
        id: ClientId,
        screen: vtmux_vt::Snapshot,
        (tags, used): (Vec<u64>, Vec<u16>),
        caps: crate::render::Caps,
        turn: &mut crate::render::share::Turn,
    ) -> Vec<u8> {
        let size = (screen.cols, screen.rows);
        let compositor = &self.clients[&id].compositor;
        let same = turn.frames(caps, size).find(|f| {
            self.clients.get(&ClientId(f.leader)).is_some_and(|l| {
                let shown = (&l.compositor, f.forced.as_slice(), f.frame.as_slice());
                compositor.writes_as(shown, &screen, &tags)
            })
        });
        if let Some(crate::render::share::SharedFrame { frame, .. }) = same {
            // Debug builds check that the frame is the client's own.
            #[cfg(debug_assertions)]
            let own = compositor
                .clone()
                .frame_tagged(screen.clone(), tags.clone(), caps);
            let client = self.clients.get_mut(&id).expect("client");
            #[cfg(test)]
            {
                let (draws, frames, taken) = client.window_cache.shared.get();
                client.window_cache.shared.set((draws, frames + 1, taken));
            }
            let frame = client.compositor.take_frame_used(screen, tags, used, frame);
            #[cfg(debug_assertions)]
            assert_eq!(frame, own, "a shared frame is the client's own");
            return frame;
        }
        let compositor = &mut self.clients.get_mut(&id).expect("client").compositor;
        let forced = compositor.forced().to_vec();
        let frame = compositor.frame_tagged_used(screen, tags, used, caps);
        turn.publish_frame(id.0, caps, size, forced, &frame);
        frame
    }

    /// Drop the screen view ([`vtmux_vt::PaneTerm::release_screen`]) of
    /// every pane no attached client's window shows, once it has had no
    /// output for [`HIDDEN_VIEW_IDLE`] ([`hidden_view_kept`]): an idle
    /// hidden pane keeps only its terminal, and its view is read again
    /// when it is drawn (about 0.7 MB per full 100x50 pane;
    /// `docs/test-health/2026-11-09-performance-detail.md`, *Hidden panes*). A busy one keeps it, as
    /// each synchronized update reads it (`?2026h` holds the screen, and
    /// its end compares the rows): rebuilt from a whole-screen read at
    /// every update, that cost 5x tmux's CPU with agent TUIs in hidden
    /// windows (*Agent panes*). Output while shown does not count. A
    /// preview (choose-tree, display-panes) reads a released view again
    /// each frame it draws.
    fn release_hidden_screens(&mut self, now: Instant) {
        let shown: BTreeSet<WindowId> = self
            .clients
            .values()
            .filter(|c| c.control.is_none())
            .filter_map(|c| self.model.current_of(c.attached?))
            .map(|(_, w, _)| w)
            .collect();
        let windows = &self.model.windows;
        for pane in self.model.panes.values_mut() {
            let visible = shown.contains(&pane.window)
                && windows
                    .get(&pane.window)
                    .is_some_and(|w| w.is_visible(pane.id));
            pane.term.set_shown(visible);
            if visible {
                pane.output_at = None;
            } else if !hidden_view_kept(pane.output_at, now) {
                pane.output_at = None;
                pane.term.release_screen();
            }
        }
    }

    /// When the next hidden pane's view is due to be released
    /// ([`Self::release_hidden_screens`]).
    fn hidden_view_deadline(&self) -> Option<Instant> {
        self.model
            .panes
            .values()
            .filter_map(|p| p.output_at)
            .min()
            .map(|t| t + HIDDEN_VIEW_IDLE)
    }

    /// Whether client `id`'s next frame has nothing over the window but the
    /// status line and the same inputs as the last one, which was too: it
    /// is that frame again unless a window row or the cursor changes
    /// ([`Self::draw_window`]'s `repeat`). Records the frame's inputs.
    fn repeats_plain_frame(
        &mut self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        size: (u16, u16),
        area: (u16, u16),
    ) -> bool {
        let plain = self.plain_frame(id, s, caps, size, area);
        let Some(client) = self.clients.get_mut(&id) else {
            return false;
        };
        let last = client.window_cache.plain.get();
        // The last cursor stays until this frame's drawing sets it.
        client
            .window_cache
            .plain
            .set(plain.map(|p| crate::render::PlainFrame {
                cursor: last.map_or(p.cursor, |l| l.cursor),
                ..p
            }));
        plain.zip(last).is_some_and(|(p, l)| p.same_inputs(l))
            && client.compositor.shows(size.0, size.1)
    }

    /// What client `id`'s next frame is drawn from, if nothing but the
    /// status line is over the window ([`crate::render::PlainFrame`]).
    fn plain_frame(
        &self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        size: (u16, u16),
        area: (u16, u16),
    ) -> Option<crate::render::PlainFrame> {
        let client = self.clients.get(&id)?;
        if client.popup.is_some() || !client.status.plain() {
            return None;
        }
        let (_, w, _) = self.model.current_of(s)?;
        let window = self.model.windows.get(&w)?;
        if window.menu.is_some() {
            return None;
        }
        let prompts = window
            .panes
            .panes
            .iter()
            .any(|p| self.model.panes.get(p).is_some_and(|x| x.prompt.is_some()));
        if prompts {
            return None;
        }
        Some(crate::render::PlainFrame {
            caps,
            size,
            area,
            cursor: (None, false),
        })
    }

    /// `redraw_draw` with `REDRAW_PANE` (screen-redraw.c:1757-1770): a pane
    /// drawn whole ends its synchronized output (`screen_write_stop_sync`)
    /// — every visible pane of the window under a window redraw
    /// (`CLIENT_REDRAWWINDOW`), else each pane with `PANE_REDRAW`.
    /// Whether a pane's synchronized output ended.
    fn redraw_stops_sync(&mut self, id: ClientId, s: SessionId) -> bool {
        let Some((_, w, _)) = self.model.current_of(s) else {
            return false;
        };
        let all = self
            .clients
            .get(&id)
            .is_some_and(|c| c.status.redraw_window_pending());
        let Some(window) = self.model.windows.get(&w) else {
            return false;
        };
        let panes: Vec<PaneId> = window
            .panes
            .panes
            .iter()
            .copied()
            .filter(|&p| window.is_visible(p) && (all || self.model.redraw_panes.contains(&p)))
            .collect();
        let mut stopped = false;
        for p in panes {
            if let Some(pane) = self.model.panes.get_mut(&p) {
                stopped |= pane.term.stop_sync();
            }
        }
        if stopped {
            // Sibling clients on `w` that already rendered earlier this
            // turn saw the held screen; mark `w` dirty so the next turn
            // does not skip them as idle bystanders.
            self.dirty_pane_windows.insert(w);
        }
        stopped
    }

    /// `screen_write_flush_dirty` (screen-write.c:1267-1290): when a
    /// pane's synchronized output ends, each line it wrote meanwhile goes
    /// to the terminal whole (`tty_cmd_redrawline`), not as a diff, so the
    /// update arrives as whole rows in one synchronized frame. `flushed`
    /// has those rows per pane; the ones of client `id`'s current window
    /// that show the pane's own screen are forced into its next frame.
    fn force_sync_flush(
        &mut self,
        id: ClientId,
        s: SessionId,
        flushed: &BTreeMap<PaneId, Vec<bool>>,
        scene_y: u16,
        area: u16,
    ) {
        if flushed.is_empty() {
            return;
        }
        let Some((_, w, _)) = self.model.current_of(s) else {
            return;
        };
        let Some(window) = self.model.windows.get(&w) else {
            return;
        };
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        for (p, rows) in flushed {
            let Some(pane) = self.model.panes.get(p) else {
                continue;
            };
            if pane.window != w || !window.is_visible(*p) || !pane.modes.is_empty() {
                continue;
            }
            let rect = pane.rect;
            let left = i64::from(rect.xoff);
            let (Ok(left), Ok(width)) = (u16::try_from(left), u16::try_from(rect.sx)) else {
                continue;
            };
            for (py, _) in rows.iter().enumerate().filter(|(_, d)| **d) {
                let wy = i64::from(rect.yoff) + i64::try_from(py).unwrap_or(i64::MAX);
                if let Ok(wy) = u16::try_from(wy)
                    && wy < area
                {
                    client.compositor.force(scene_y + wy, left, width);
                }
            }
        }
    }

    /// When the soonest sync timer expires (`screen_write_sync_callback`).
    fn sync_deadline(&self) -> Option<Instant> {
        self.model
            .panes
            .values()
            .filter_map(|p| p.term.sync_deadline())
            .min()
    }

    /// `screen_write_sync_callback` (screen-write.c:1017-1029): a pane still
    /// in synchronized output a second after it began is drawn as it is;
    /// a hung program must not freeze it.
    fn sync_timers(&mut self, now: Instant) {
        for pane in self.model.panes.values_mut() {
            if pane.term.sync_deadline().is_some_and(|d| d <= now) && pane.term.stop_sync() {
                self.dirty_pane_windows.insert(pane.window);
            }
        }
    }

    /// The `DCS tmux;` payloads queued for client `id` since its last
    /// frame, written raw (`tty_cmd_rawstring`), then the cursor put back.
    fn send_passthrough(&mut self, id: ClientId, caps: crate::render::Caps) {
        // The frame's write may have dropped the client.
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let mut raw = std::mem::take(&mut client.passthrough);
        if let Some(title) = osc_title(&raw) {
            client.terminal_title = Some(title);
        }
        // Delivered now, so only now does one use the limit's slot.
        let now = Instant::now();
        let mut shown = Vec::new();
        let mut from = 0;
        for (at, n) in std::mem::take(&mut client.notifications) {
            // An offset past the passthrough (cleared under it) puts the
            // notification after what there is: a frame never panics.
            let at = at.clamp(from, raw.len());
            if client.notified.admit(now, &n.title, &n.body) {
                shown.extend_from_slice(&raw[from..at]);
                shown.extend_from_slice(&n.osc());
                from = at;
            }
        }
        if !shown.is_empty() {
            shown.extend_from_slice(&raw[from..]);
            raw = shown;
        }
        if !raw.is_empty() {
            // The program may have moved the terminal's cursor.
            raw.extend(client.compositor.cursor_bytes(caps));
            self.send(id, &ServerMsg::Frame(raw));
        }
    }

    /// `server_client_check_redraw` (server-client.c:2532-2558): while the
    /// client's terminal still has output to write (`queued`), defer the
    /// frame; the client's `FrameAck` turns the loop and lands here again.
    /// Streaming PTY output (a pane in `backlog` or `output_burst`) is drawn
    /// at most once per [`crate::render::FRAME_INTERVAL`], not once per pane
    /// read, unless the frame also shows an interactive echo or non-output
    /// change ([`Self::urgent_change`]) or pending passthrough. A pane's
    /// `PANE_REDRAW` (cleared at the end of this turn) becomes
    /// `CLIENT_REDRAWWINDOW`, as tmux's deferred redraw does.
    fn defer_frame(&mut self, id: ClientId, s: SessionId, queued: usize) -> bool {
        let output = self.model.current_of(s).is_some_and(|(_, w, _)| {
            self.output_burst
                .iter()
                .any(|p| self.model.panes.get(p).is_some_and(|x| x.window == w))
        });
        let passthrough = self
            .clients
            .get(&id)
            .is_some_and(|c| !c.passthrough.is_empty());
        let flood = !self.backlog.is_empty() || output;
        let urgent = self.urgent_change(id, s) || passthrough;
        let Some(client) = self.clients.get_mut(&id) else {
            return true;
        };
        if urgent {
            client.compositor.expedite();
        }
        if queued == 0 {
            if client.compositor.paced(Instant::now(), flood) {
                return false;
            }
        } else if flood {
            client.compositor.hold();
        }
        let pane_redraw = self.model.current_of(s).is_some_and(|(_, w, _)| {
            self.model
                .redraw_panes
                .iter()
                .any(|p| self.model.panes.get(p).is_some_and(|x| x.window == w))
        });
        if pane_redraw {
            client.status.request_window_redraw();
        }
        true
    }

    /// Whether client `id`'s next frame shows a change that is not flood
    /// output, so the flood's pacing must not delay it: output that started
    /// a burst in a pane of its current window (a key's echo next to a
    /// flood), a pane of that window to redraw whole (a mode entered or
    /// left, a screen switch), or a status or window redraw asked for.
    fn urgent_change(&self, id: ClientId, s: SessionId) -> bool {
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        if client.status.redraw_pending() || !self.model.redraws.is_empty() {
            return true;
        }
        self.model
            .current_of(s)
            .is_some_and(|(_, w, _)| self.unpaced_change_in(w))
    }

    /// A pane of window `w` started a burst of output this turn, had its
    /// copy mode drawn ([`Self::mode_drawn`]) or is to be redrawn whole.
    fn unpaced_change_in(&self, w: WindowId) -> bool {
        self.burst_started
            .iter()
            .chain(&self.mode_drawn)
            .chain(&self.model.redraw_panes)
            .any(|p| self.model.panes.get(p).is_some_and(|x| x.window == w))
    }

    /// The job handles for one frame: the status line's, and the pane
    /// borders'. `CLIENT_STATUSFORCE` (used up here) runs the status line's jobs
    /// again; a border's are never forced (window-border.c:199 passes
    /// `FORMAT_STATUS` alone). Pane status lines only expand, and so only start
    /// jobs, when the status or borders redraw (`redraw_screen`,
    /// screen-redraw.c:1876-1879); other frames show what the jobs last said.
    fn redraw_jobs(
        &mut self,
        id: ClientId,
        redrawing: bool,
    ) -> (crate::format_jobs::JobHandle, crate::format_jobs::JobHandle) {
        let force = self
            .clients
            .get_mut(&id)
            .is_some_and(|c| c.status.take_force());
        let border = self.job_handle(Some(id)).status(false);
        let border = if redrawing { border } else { border.peek() };
        (self.job_handle(Some(id)).status(force), border)
    }

    /// `server_client_reset_state`: the terminal's cursor style and colour
    /// follow the screen the client looks at, its mouse modes `mouse` and
    /// the panes (`tty_update_mode`), written after the drawing and inside
    /// the frame's synchronized update when there is one. A frame drawn
    /// hid the cursor, so the update shows it.
    fn add_outer_modes(&mut self, id: ClientId, frame: &mut Vec<u8>) {
        if !frame.is_empty()
            && let Some(c) = self.clients.get_mut(&id)
        {
            c.cursor.hidden();
        }
        let mut modes = self.outer_cursor_bytes(id);
        modes.extend(self.outer_mouse_bytes(id));
        if modes.is_empty() {
            return;
        }
        let at = if frame.ends_with(b"\x1b[?2026l") {
            frame.len() - 8
        } else {
            frame.len()
        };
        frame.splice(at..at, modes);
    }

    /// `server_client_set_title` (server-client.c:2588-2610), run on a
    /// redraw with `set-titles` on: `set-titles-string` expanded for the
    /// client, as `tty_set_title` writes it unless it is the title last
    /// written.
    fn client_title(&mut self, id: ClientId, s: SessionId) -> Option<Vec<u8>> {
        let tree = TreeId::Session(s);
        if self.model.number_option(tree, "set-titles") == 0 {
            return None;
        }
        let template = self
            .model
            .options
            .get(tree, "set-titles-string")
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default();
        let mut ctx = self.format_ctx(crate::target::Found::from_session(&self.model, s), Some(id));
        // format_defaults(ft, c, NULL, NULL, NULL) (server-client.c:2624).
        ctx.kind = crate::format_ctx::Kind::Unknown;
        let title = vtmux_core::format::expand_time(&template, &ctx);
        let client = self.clients.get_mut(&id)?;
        if client.title.as_deref() == Some(title.as_str()) {
            return None;
        }
        client.title = Some(title.clone());
        let bytes = client.term.as_ref()?.set_title(&title)?;
        client.terminal_title = Some(title);
        Some(bytes)
    }

    /// What goes ahead of a redraw's frame (`server_client_check_redraw`,
    /// server-client.c:2588-2594): the title, the path, then the progress bar.
    fn redraw_head(&mut self, id: ClientId, s: SessionId) -> Vec<u8> {
        let mut head = self.client_title(id, s).unwrap_or_default();
        head.extend(self.client_path(id, s).unwrap_or_default());
        head.extend(self.client_progress_bar(id, s).unwrap_or_default());
        head
    }

    /// `server_client_set_path` (server-client.c:2638-2655), with
    /// `set-titles` on: the working directory of the session's active pane
    /// (OSC 7 from its program, empty without one), as `tty_set_path`
    /// writes it (`Swd`, from the `osc7` feature) unless it is the path
    /// last written.
    fn client_path(&mut self, id: ClientId, s: SessionId) -> Option<Vec<u8>> {
        if self.model.number_option(TreeId::Session(s), "set-titles") == 0 {
            return None;
        }
        let (_, _, p) = self.model.current_of(s)?;
        let path = self.model.panes.get(&p)?.term.pwd();
        let client = self.clients.get_mut(&id)?;
        if client.path.as_deref() == Some(path.as_str()) {
            return None;
        }
        let bytes = client.term.as_ref()?.set_path(&path);
        client.path = Some(path);
        bytes
    }

    /// `server_client_set_progress_bar` (server-client.c:2657-2672), run
    /// on a redraw: the progress bar of the active pane of session `s`'s
    /// current window, as `tty_set_progress_bar` writes it unless it is the
    /// one last passed. A terminal without `Spb` is passed nothing, but the
    /// bar is still taken as passed.
    fn client_progress_bar(&mut self, id: ClientId, s: SessionId) -> Option<Vec<u8>> {
        let (_, _, p) = self.model.current_of(s)?;
        let bar = self.model.panes.get(&p)?.term.progress_bar();
        let client = self.clients.get_mut(&id)?;
        if client.progress_bar == bar {
            return None;
        }
        client.progress_bar = bar;
        client
            .term
            .as_ref()?
            .set_progress_bar(bar.state.number(), bar.progress)
    }

    /// Client `id`'s drawing of session `s`'s current window, on rows
    /// `y..y + rows` of a terminal `cols` wide: another client's of this
    /// turn when it would draw the same ([`crate::render::share`]), else
    /// its own, offered to the clients after it. `None` without a window.
    #[expect(clippy::too_many_arguments, reason = "the redraw's inputs")]
    fn window_drawing(
        &self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        cols: u16,
        (y, rows): (u16, u16),
        jobs: &crate::format_jobs::JobHandle,
        turn: &mut crate::render::share::Turn,
    ) -> Option<WindowDrawing> {
        let source = self.drawing_source(id);
        let client = &self.clients[&id];
        let cache = &client.window_cache;
        let view = client.view;
        let origin = (view.ox, view.oy);
        let theme = source.theme(caps);
        let key = crate::render::share::ShareKey {
            session: s,
            size: (cols, rows),
            origin,
            caps,
            colours: client.reported.blend_colours(),
            dim: client.reported.dim_defaults(),
        };
        let shared = if let Some(d) = turn
            .draw(&key)
            .filter(|d| self.follows_draw(id, &key, d, jobs))
        {
            if !Rc::ptr_eq(&cache.composition.borrow(), &d.composition) {
                *cache.composition.borrow_mut() = Rc::clone(&d.composition);
                cache.seen.set(None);
            }
            #[cfg(test)]
            {
                let (draws, frames, taken) = cache.shared.get();
                cache.shared.set((draws + 1, frames, taken));
            }
            d
        } else {
            // This client draws into its composition, which no other
            // client of this turn may have drawn into.
            if !turn.claim(&cache.composition.borrow()) {
                *cache.composition.borrow_mut() = Rc::default();
                cache.seen.set(None);
                turn.claim(&cache.composition.borrow());
            }
            let before_formats = self.styles.format_expansions();
            let (scene, mut draw) =
                source.window(s, cols, rows, origin, caps, Some(jobs), Some(cache))?;
            let format_style = self.styles.format_expansions() != before_formats;
            for dim in draw.panes.values_mut().filter_map(|d| d.dim.as_mut()) {
                (dim.fg, dim.bg) = key.dim;
            }
            source.blend(s, &mut draw, &key.colours, caps, &theme);
            let composition = Rc::clone(&cache.composition.borrow());
            crate::render::compose::compose_cached(
                &mut composition.compose.borrow_mut(),
                &scene,
                &draw,
                &theme,
                cols,
                rows,
            );
            let d = Rc::new(crate::render::share::SharedDraw {
                borders: cache.borders.share(&draw),
                composition,
                scene,
                draw,
                format_style,
            });
            // A drawing that read the client itself, its own jobs or its
            // animation clock is its own.
            if !jobs.used()
                && !source
                    .client
                    .as_ref()
                    .is_some_and(crate::render::window::DrawnFor::seen)
            {
                turn.publish(key, Rc::clone(&d));
            }
            d
        };
        cache.format_style.set(shared.format_style);
        let draw = &shared.draw;
        *cache.border_ranges.borrow_mut() = draw
            .panes
            .iter()
            .filter(|(_, d)| !d.status_ranges.is_empty())
            .map(|(p, d)| (*p, d.status_ranges.clone()))
            .collect();
        let generation = shared.composition.compose.borrow().generation();
        let composed = cache.seen.replace(Some(generation)) != Some(generation);
        let cursor = crate::render::window::cursor_of(draw, &self.model, cols, view, y);
        Some(WindowDrawing {
            shared,
            composed,
            cursor,
        })
    }

    /// Client `id`'s window `drawing` in rows `y..y + rows` of `screen`,
    /// with the active pane's cursor. `held` is what the terminal shows in
    /// those rows while pane output is frozen: pane content cells keep it.
    /// `screen` comes with its row tags and used columns
    /// ([`crate::render::Compositor::buffer_used`]) and whether the frame is
    /// plain (nothing drawn over the window), in which case its window rows
    /// still hold an earlier frame's and only the changed ones are copied.
    #[expect(clippy::too_many_arguments, reason = "the redraw's inputs")]
    fn draw_window(
        &self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        (screen, tags, used, plain): (&mut vtmux_vt::Snapshot, &mut [u64], &[u16], bool),
        (y, rows): (u16, u16),
        held: Option<&[vtmux_vt::Cell]>,
        drawing: Option<&WindowDrawing>,
    ) {
        let source = self.render_source();
        let client = &self.clients[&id];
        let cache = &client.window_cache;
        let origin = (client.view.ox, client.view.oy);
        let theme = source.theme(caps);
        let Some(drawing) = drawing else {
            // Nothing to draw: the rows are blank, as from a fresh buffer.
            crate::render::compose::ComposeCache::default().copy_rows(screen, y, rows, tags);
            return;
        };
        let (composition, cursor) = (&drawing.shared.composition, drawing.cursor);
        if plain {
            composition
                .compose
                .borrow()
                .copy_rows_used(screen, y, rows, tags, used);
            (screen.cursor, screen.cursor_visible) = cursor;
            return;
        }
        for tag in tags.iter_mut().skip(usize::from(y)).take(usize::from(rows)) {
            *tag = 0;
        }
        let cols = usize::from(screen.cols);
        let kept = cache.buffer.borrow_mut().take();
        let mut window = crate::render::blank(kept, screen.cols, rows);
        window.wrapped.clone_from(&screen.wrapped);
        window.cursor = screen.cursor;
        window.cursor_visible = screen.cursor_visible;
        composition.compose.borrow().copy_to(&mut window);
        // The window's own rows: a pane prompt or the window menu may
        // place the cursor there instead.
        let local = (
            cursor.0.and_then(|(x, cy)| Some((x, cy.checked_sub(y)?))),
            cursor.1,
        );
        (window.cursor, window.cursor_visible) = local;
        if let Some(held) = held {
            for (i, (cell, shown)) in window.cells.iter_mut().zip(held).enumerate() {
                if let Some(crate::render::scene::SceneCell::Pane { pane, .. }) =
                    drawing.shared.scene.cells.get(i)
                    && !self.model.redraw_panes.contains(pane)
                {
                    cell.clone_from(shown);
                }
            }
        }
        self.draw_pane_prompts(s, &source, &theme, caps, &mut window, origin);
        self.draw_menu(s, &source, &theme, caps, &mut window, origin);
        let at = usize::from(y) * cols;
        // A swap, not a copy: the window buffer is blanked before its next
        // use anyway.
        screen.cells[at..at + window.cells.len()].swap_with_slice(&mut window.cells);
        (screen.cursor, screen.cursor_visible) = if (window.cursor, window.cursor_visible) == local
        {
            cursor
        } else {
            (
                window.cursor.map(|(x, cy)| (x, cy + y)),
                window.cursor_visible,
            )
        };
        *cache.buffer.borrow_mut() = Some(window);
    }

    /// Whether client `id` would draw what `shared` is, with job handle
    /// `jobs`: its border styles follow it ([`window::BorderStyles::follow`];
    /// the rest of a drawing depends on the [`crate::render::share::ShareKey`]
    /// alone). Debug builds draw it anyway and check.
    fn follows_draw(
        &self,
        id: ClientId,
        key: &crate::render::share::ShareKey,
        shared: &crate::render::share::SharedDraw,
        jobs: &crate::format_jobs::JobHandle,
    ) -> bool {
        let client = &self.clients[&id];
        let cache = &client.window_cache;
        #[cfg(debug_assertions)]
        let own = crate::render::WindowCache {
            borders: cache.borders.clone(),
            ..Default::default()
        };
        if !cache.borders.follow(&shared.borders) {
            return false;
        }
        #[cfg(debug_assertions)]
        {
            let source = self.drawing_source(id);
            let ((cols, rows), caps) = (key.size, key.caps);
            let jobs = jobs.clone().peek();
            let (scene, mut draw) = source
                .window(
                    key.session,
                    cols,
                    rows,
                    key.origin,
                    caps,
                    Some(&jobs),
                    Some(&own),
                )
                .expect("a drawing");
            let theme = source.theme(caps);
            source.blend(key.session, &mut draw, &key.colours, caps, &theme);
            assert_eq!(*scene, *shared.scene, "a shared scene is the client's own");
            assert_eq!(draw, shared.draw, "a shared drawing is the client's own");
        }
        #[cfg(not(debug_assertions))]
        let _ = (key, jobs);
        true
    }

    /// Client `id`'s popup over `screen` (`popup_draw_cb`), and the cursor
    /// in it (`popup_mode_cb`, server-client.c:2198-2200).
    fn draw_popup(
        &self,
        id: ClientId,
        caps: crate::render::Caps,
        screen: &mut vtmux_vt::Snapshot,
        held: Option<&[vtmux_vt::Cell]>,
    ) {
        let Some(p) = self.clients.get(&id).and_then(|c| c.popup.as_ref()) else {
            return;
        };
        let source = self.render_source();
        let Some((defaults, border)) = self.popup_styles(id, &source) else {
            return;
        };
        let mut content = vtmux_vt::snapshot(&p.term);
        // D33: vtmux's image ids are its panes' alone.
        if caps.graphics.is_some()
            && self.graphics_tick.is_some()
            && let Some((scrubbed, _)) = crate::render::graphics::scrub(&content, &[])
        {
            content = scrubbed;
        }
        let theme = source.theme(caps);
        // pd->palette takes pane-colours from the global window options
        // (popup.c:625-626). tmux reads them once, as the popup opens;
        // vtmux at each draw, so a change shows in an open popup
        // (compat/DIVERGENCES.md D-059).
        let palette = crate::render::window::palette(
            &self.model,
            vtmux_core::options::TreeId::GlobalWindow,
            &p.term,
            &theme,
        );
        let draw = crate::render::popup::PopupDraw {
            px: p.px,
            py: p.py,
            sx: p.sx,
            sy: p.sy,
            lines: p.lines,
            border: &border,
            defaults: &defaults,
            title: &p.title,
            content: &content,
            palette: palette.as_deref(),
            nobr: caps.attrs.nobr,
            redrawn: p.redrawn,
        };
        // popup_draw_cb clears overlay_check while it draws (popup.c:229-231):
        // its own empty runs are erased as without an overlay.
        let clear = crate::render::Caps {
            overlay: false,
            ..caps
        }
        .clear();
        if let Some(held) = held {
            crate::render::popup::keep(&draw, held, screen);
        } else {
            crate::render::popup::draw(&draw, &theme, clear, screen);
        }
        // server_client_reset_state: an open prompt keeps the cursor
        // (server-client.c:2220-2222); the popup's screen still gives the
        // cursor's visibility (its mode).
        let prompt = self
            .clients
            .get(&id)
            .is_some_and(|c| c.status.prompt().is_some());
        if !prompt {
            let (cx, cy) = p.cursor();
            // A popup clipped to a narrow terminal leaves the cursor beyond
            // it (popup_resize_cb keeps the job's screen); the terminal
            // clamps a cursor move to its last column.
            screen.cursor = Some((
                cx.min(screen.cols.saturating_sub(1)),
                cy.min(screen.rows.saturating_sub(1)),
            ));
        }
        let nocursor = self.clients.get(&id).is_some_and(|c| c.status.nocursor());
        screen.cursor_visible = content.cursor_visible && !nocursor;
    }

    /// The menu of session `s`'s window over its scene
    /// (`redraw_draw_menu_lines`), and the cursor at its choice, hidden
    /// (`menu_get_cursor`; the menu's screen has no `MODE_CURSOR`).
    fn draw_menu(
        &self,
        s: SessionId,
        source: &crate::render::window::Source<'_>,
        theme: &crate::render::compose::Theme,
        caps: crate::render::Caps,
        window: &mut vtmux_vt::Snapshot,
        (ox, oy): (u32, u32),
    ) {
        let Some((_, w, _)) = self.model.current_of(s) else {
            return;
        };
        let Some(win) = self.model.windows.get(&w) else {
            return;
        };
        let Some(menu) = win.menu.as_ref() else {
            return;
        };
        let styles = self.menu_styles(w, menu, source);
        crate::render::menu::draw(
            menu,
            &styles,
            theme,
            caps.clear(),
            window,
            (win.sx(), win.sy()),
            (ox, oy),
        );
        // server_client_reset_state (server-client.c:2224-2233): in the
        // view, else hidden where it was.
        let (cx, cy) = menu.cursor();
        window.cursor = cx
            .checked_sub(ox)
            .zip(cy.checked_sub(oy))
            .and_then(|(x, y)| u16::try_from(x).ok().zip(u16::try_from(y).ok()))
            .filter(|&(x, y)| x < window.cols && y < window.rows);
        window.cursor_visible = false;
    }

    /// `redraw_draw_pane_prompt` for every visible pane of session `s`'s
    /// window (screen-redraw.c:1625-1673, 1780-1788): the prompt over the
    /// pane's last line, or its first under a top status; and
    /// `server_client_prompt_cursor` (server-client.c:2129-2165): with a
    /// prompt on the active pane the cursor goes to its edit point, shown.
    fn draw_pane_prompts(
        &self,
        s: SessionId,
        source: &crate::render::window::Source<'_>,
        theme: &crate::render::compose::Theme,
        caps: crate::render::Caps,
        window: &mut vtmux_vt::Snapshot,
        (ox, oy): (u32, u32),
    ) {
        let Some((_, w, active)) = self.model.current_of(s) else {
            return;
        };
        let Some(win) = self.model.windows.get(&w) else {
            return;
        };
        let tree = TreeId::Session(s);
        let top = self.model.status_top(tree);
        let cols = usize::from(window.cols);
        for &p in &win.panes.panes {
            let Some(pane) = self.model.panes.get(&p) else {
                continue;
            };
            let Some(prompt) = pane.prompt.as_ref() else {
                continue;
            };
            let (sx, sy) = (pane.rect.sx, pane.rect.sy);
            if !win.is_visible(p) || sx == 0 || sy == 0 {
                continue;
            }
            // In view coordinates (redraw_draw_pane_prompt): a prompt
            // row outside the view is not drawn, and the active pane's
            // cursor is hidden (server_client_prompt_cursor).
            let wy = pane.rect.yoff + if top { 0 } else { int(sy) - 1 } - int(oy);
            let xoff = pane.rect.xoff - int(ox);
            let (Ok(wy), Ok(width)) = (usize::try_from(wy), usize::try_from(sx)) else {
                if p == active {
                    window.cursor_visible = false;
                }
                continue;
            };
            if wy >= usize::from(window.rows) {
                if p == active {
                    window.cursor_visible = false;
                }
                continue;
            }
            let (row, cx) = crate::render::status::pane_prompt_row(source, tree, prompt, width);
            // Columns left of the scene are cut off (`xoff`), and the
            // line ends at the scene's edge.
            let skip = usize::try_from(-xoff).unwrap_or(0);
            let px = usize::try_from(xoff).unwrap_or(0);
            if px >= cols || skip >= width {
                if p == active {
                    window.cursor_visible = false;
                }
                continue;
            }
            let n = (width - skip).min(cols - px);
            let at = wy * cols + px;
            let cells = &mut window.cells[at..at + n];
            for (cell, drawn) in cells.iter_mut().zip(&row[skip..]) {
                *cell = theme.cell(drawn);
            }
            let bgs: Vec<vtmux_core::colour::Colour> =
                row[skip..skip + n].iter().map(|c| c.style.bg).collect();
            crate::render::compose::draw_line_by(
                cells,
                &bgs,
                vtmux_core::colour::Colour::Default,
                caps.clear(),
                false,
            );
            if p == active {
                let x = xoff + int(u32::try_from(cx).unwrap_or(u32::MAX));
                window.cursor = u16::try_from(x)
                    .ok()
                    .filter(|&x| x <= window.cols)
                    .map(|x| (x.min(window.cols), u16::try_from(wy).unwrap_or(0)));
                window.cursor_visible = window.cursor.is_some();
            }
        }
    }

    /// The client's status lines, or its message, over `screen`
    /// ([`crate::render::status::draw`]), expanded in the client's format
    /// tree when they need drawing again.
    #[expect(clippy::too_many_arguments, reason = "the redraw's inputs")]
    fn draw_status(
        &mut self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        (screen, tags): (&mut vtmux_vt::Snapshot, Option<&mut [u64]>),
        lines: u16,
        top: bool,
        jobs: crate::format_jobs::JobHandle,
        turn: &mut crate::render::share::Turn,
    ) {
        let size = (screen.cols, screen.rows);
        let at = self.prepare_status(id, s, caps, size, lines, top, jobs, turn);
        if let Some(c) = self.clients.get(&id) {
            c.status.paint(screen, tags, at);
        }
    }

    /// [`Self::draw_status`] but the drawing
    /// ([`crate::render::status::StatusLine::prepare`]), for a `cols` x
    /// `rows` terminal: the first row of the status lines, if any.
    #[expect(clippy::too_many_arguments, reason = "the redraw's inputs")]
    fn prepare_status(
        &mut self,
        id: ClientId,
        s: SessionId,
        caps: crate::render::Caps,
        size: (u16, u16),
        lines: u16,
        top: bool,
        jobs: crate::format_jobs::JobHandle,
        turn: &mut crate::render::share::Turn,
    ) -> Option<u16> {
        let mut status = self
            .clients
            .get_mut(&id)
            .map(|c| std::mem::take(&mut c.status))?;
        let at = {
            let source = self.render_source();
            // status_redraw (status.c:241-244): the client's tree, FORMAT_STATUS
            // and maybe FORMAT_FORCE, format_defaults(ft, c, NULL, NULL, NULL).
            let ctx = || {
                let mut ctx =
                    self.format_ctx(crate::target::Found::from_session(&self.model, s), Some(id));
                ctx.jobs = Some(jobs);
                ctx.kind = crate::format_ctx::Kind::Unknown;
                ctx.tree_client = crate::format_ctx::TreeClient::Described;
                ctx
            };
            status.prepare(&source, ctx, s, caps, size, lines, top, Some(turn))
        };
        if let Some(c) = self.clients.get_mut(&id) {
            c.status = status;
        }
        at
    }

    // ------------------------------------------------------ status line

    /// `status_message_set(c, -1, 1, 0, 0, "%s", text)`: the message most
    /// callers show (errors from bound keys, alerts, `list-keys -1`):
    /// `display-time`, styles ignored, keys clear it, the pane area frozen.
    pub fn status_message_set(&mut self, id: ClientId, text: String) {
        let flags = crate::render::status::MessageFlags {
            ignore_styles: true,
            ..Default::default()
        };
        self.status_message(id, text, None, flags);
    }

    /// `status_message_set` (status.c:339-390) in full: `delay_ms` `None`
    /// is the session's `display-time`, 0 waits for a key. A client with
    /// no session or a control client shows nothing.
    pub fn status_message(
        &mut self,
        id: ClientId,
        text: String,
        delay_ms: Option<u64>,
        flags: crate::render::status::MessageFlags,
    ) {
        // status_message_set (status.c:354-362): logged first.
        self.add_message(format!("{} message: {text}", self.client_name(id)));
        let Some(s) = self
            .clients
            .get(&id)
            .filter(|c| c.control.is_none())
            .and_then(|c| c.attached)
        else {
            return;
        };
        let delay = delay_ms.unwrap_or_else(|| {
            u64::try_from(self.model.number_option(TreeId::Session(s), "display-time")).unwrap_or(0)
        });
        if let Some(c) = self.clients.get_mut(&id) {
            c.status.set_message(Instant::now(), text, delay, flags);
        }
    }

    /// `status_timer_start(c)`: the client's `status-interval` timer from
    /// its session's options, aligned to [`Self::status_epoch`].
    pub(crate) fn status_timer_start(&mut self, id: ClientId) {
        self.status_timer_start_at(id, Instant::now());
    }

    fn status_timer_start_at(&mut self, id: ClientId, now: Instant) {
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return;
        };
        let tree = TreeId::Session(s);
        let on = self.model.status_lines(tree) != 0;
        let interval =
            u64::try_from(self.model.number_option(tree, "status-interval")).unwrap_or(0);
        let epoch = self.status_epoch;
        if let Some(c) = self.clients.get_mut(&id) {
            c.status.start_timer_aligned(now, epoch, on, interval);
        }
    }

    /// `status_timer_start_all`.
    pub(crate) fn status_timer_start_all(&mut self) {
        let now = Instant::now();
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for id in ids {
            self.status_timer_start_at(id, now);
        }
    }

    /// The message and status timers that are due.
    fn status_timers(&mut self, now: Instant) {
        let epoch = self.status_epoch;
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for id in ids {
            let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
                continue;
            };
            let interval = u64::try_from(
                self.model
                    .number_option(TreeId::Session(s), "status-interval"),
            )
            .unwrap_or(0);
            if let Some(c) = self.clients.get_mut(&id) {
                c.status.tick_aligned(now, epoch, interval);
            }
        }
    }

    /// `server_status_client`: the status lines are drawn again.
    pub(crate) fn status_redraw_client(&mut self, id: ClientId) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.status.request_redraw();
        }
    }

    /// `server_redraw_client`: the status and the pane area, even under a
    /// message (`CLIENT_REDRAWWINDOW` draws through `TTY_FREEZE`).
    pub(crate) fn redraw_client(&mut self, id: ClientId) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.status.request_full_redraw();
            // CLIENT_REDRAWOVERLAY: the popup is drawn again in full.
            if let Some(p) = c.popup.as_mut() {
                p.redrawn = true;
            }
        }
    }

    /// Apply the redraws the model asked for (server-fn.c
    /// `server_redraw_*` and `server_status_*`) to the clients.
    fn apply_redraws(&mut self) {
        use crate::model::Redraw;
        for r in std::mem::take(&mut self.model.redraws) {
            let ids: Vec<ClientId> = self
                .clients
                .iter()
                .filter(|(_, c)| {
                    let Some(s) = c.attached else { return false };
                    match r {
                        Redraw::Session(x) | Redraw::SessionStatus(x) => x == s,
                        Redraw::Window(w) | Redraw::WindowBorders(w) => {
                            self.model.current_of(s).is_some_and(|(_, cw, _)| cw == w)
                        }
                        Redraw::WindowStatus(w) => self
                            .model
                            .sessions
                            .get(&s)
                            .is_some_and(|x| x.windows.values().any(|v| *v == w)),
                    }
                })
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                match r {
                    Redraw::Session(_) | Redraw::Window(_) => self.redraw_client(id),
                    Redraw::WindowBorders(_) => {
                        if let Some(c) = self.clients.get_mut(&id) {
                            c.status.request_borders_redraw();
                        }
                    }
                    Redraw::SessionStatus(_) | Redraw::WindowStatus(_) => {
                        self.status_redraw_client(id);
                    }
                }
            }
        }
    }

    /// The session client `id` is attached to.
    #[must_use]
    pub fn client_session(&self, id: ClientId) -> Option<SessionId> {
        self.clients.get(&id)?.attached
    }

    /// The attached clients in connection order, as formats see them
    /// (`sort_get_clients`, sort.c:461-480).
    /// What drawing a window reads from the server.
    pub(crate) fn render_source(&self) -> crate::render::window::Source<'_> {
        crate::render::window::Source {
            model: &self.model,
            info: &self.info,
            env: &self.global_env,
            clients: crate::render::window::Clients::new(|| self.client_views()),
            themes: &self.themes,
            styles: &self.styles,
            keys: &self.key_bindings,
            client: None,
            links: &self.link_numbers,
            graphics: self.graphics_tick.as_deref(),
        }
    }

    /// [`Self::render_source`] for a window drawn for client `id`.
    fn drawing_source(&self, id: ClientId) -> crate::render::window::Source<'_> {
        crate::render::window::Source {
            client: Some(crate::render::window::DrawnFor::new(move || {
                self.client_view(id, &self.clients[&id])
            })),
            ..self.render_source()
        }
    }

    pub fn client_views(&self) -> std::rc::Rc<[ClientView]> {
        self.clients
            .iter()
            .filter(|(_, c)| c.attached.is_some() && !c.suspended)
            .map(|(&id, c)| self.client_view(id, c))
            .collect()
    }

    fn client_view(&self, id: ClientId, c: &Client) -> ClientView {
        let hello = c.hello.as_ref();
        let tty = hello.and_then(|h| h.tty.as_ref());
        let started = c.control.is_none() && tty.is_some();
        let term_name = tty
            .map(|t| t.term.clone())
            .or_else(|| {
                hello?
                    .env
                    .iter()
                    .find(|(k, _)| k == "TERM")
                    .map(|(_, v)| v.clone())
            })
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        ClientView {
            order: u32::try_from(id.0).unwrap_or(u32::MAX),
            name: self.client_name(id),
            session: c.attached,
            activity: c.activity,
            activity_secs: c.activity_secs,
            created_secs: c.created_secs,
            // server-client.c:299: tty.sx starts at 80; tty.c tty_resize
            // sets it for a terminal, cmd-refresh-client.c
            // cmd_refresh_client_control_client_size (tty_set_size) for a
            // control client.
            width: if started {
                tty.map_or(80, |t| t.cols)
            } else {
                c.control.as_ref().map_or(80, |cs| cs.size().0)
            },
            height: started.then(|| tty.map_or(24, |t| t.rows)),
            cell_pixels: c.cell_pixels,
            term_name,
            tty: tty.map(|t| t.name.clone()).filter(|n| !n.is_empty()),
            control: c.control.is_some(),
            focused: c.focused,
            utf8: hello.is_some_and(|h| h.flags.utf8),
            suspended: c.suspended,
            pid: hello.map_or(0, |h| h.pid),
            uid: c.peer.map(|(uid, _)| uid),
            key_table: c.keys.table.clone(),
            default_key_table: self.default_key_table(id),
            last_session: c.last_session,
            written: c.written,
            termfeatures: c.term.as_ref().map_or_else(
                || {
                    // c->term_features before tty_open: what the client sent.
                    let sent = c.hello.as_ref().and_then(|h| h.tty.as_ref());
                    vtmux_core::term_features::Features::from_client(
                        sent.map_or(&[][..], |t| &t.features),
                    )
                    .list()
                },
                |t| t.features().list(),
            ),
            termtype: c
                .term
                .as_ref()
                .map(|t| t.term_type().to_owned())
                .unwrap_or_default(),
            colours: c.caps.map(|caps| caps.colours),
            theme: c.reported.theme,
            flags: c.flags.clone(),
            term: c
                .term
                .as_ref()
                .filter(|_| !c.dead && !c.closing && !c.suspended)
                .map(std::rc::Rc::clone),
            environ: std::rc::Rc::clone(&c.environ),
            view: c.view,
            seen: std::rc::Rc::default(),
        }
    }

    /// What `show-messages -T` says about a client's terminal: its `TERM`
    /// name, `tty_term`'s `flags` (`TERM_256COLOURS` 0x1, `TERM_NOAM` 0x2,
    /// `TERM_RGBCOLOURS` 0x10, `TERM_VT100LIKE` 0x20) and its feature list.
    /// `None` before the terminal is open.
    pub(crate) fn client_term(&self, id: ClientId) -> Option<(String, u32, String)> {
        let c = self.clients.get(&id)?;
        let term = c.term.as_ref()?;
        let name = c.hello.as_ref()?.tty.as_ref()?.term.clone();
        let flags = u32::from(term.colours256())
            | if term.flag("am") { 0 } else { 0x2 }
            | if term.rgb() { 0x10 } else { 0 }
            | if term.vt100_like() { 0x20 } else { 0 };
        Some((name, flags, term.features().list()))
    }

    /// `cmd_find_best_client` (cmd-find.c:112-130): the most recently active
    /// client attached to `s`, or to any session when `s` has none.
    pub fn best_client(&self, s: Option<SessionId>) -> Option<ClientId> {
        // s->attached == 0 (cmd-find.c:117): suspended clients do not count.
        let s = s.filter(|&s| {
            self.clients
                .values()
                .any(|c| c.attached == Some(s) && !c.suspended)
        });
        let mut best: Option<(ClientId, u64)> = None;
        for (&id, c) in &self.clients {
            let Some(cs) = c.attached else { continue };
            if s.is_some_and(|s| s != cs) {
                continue;
            }
            // timercmp(>): the first of equals stays.
            if best.is_none_or(|(_, a)| c.activity > a) {
                best = Some((id, c.activity));
            }
        }
        best.map(|(id, _)| id)
    }

    /// `cmd_find_current_client` (cmd-find.c:1278-1305) without its error:
    /// the calling client when attached, else the best client of the session
    /// the command runs in.
    pub fn target_client(&self, client: Option<ClientId>, origin: Origin) -> Option<ClientId> {
        if let Some(c) = client.filter(|&c| self.client_session(c).is_some()) {
            return Some(c);
        }
        let s = crate::target::current(&self.model, origin)?.session?;
        self.best_client(Some(s))
    }

    /// `cmd_find_client` (cmd-find.c:1308-1349) for a `-c` / `-t` client
    /// name: the first attached client, in connection order, whose name
    /// or tty is `target` (a trailing `:` dropped, `/dev/` optional).
    /// `None` is the current client ([`Self::target_client`]).
    pub fn find_client(
        &self,
        client: Option<ClientId>,
        origin: Origin,
        target: Option<&str>,
    ) -> Option<ClientId> {
        let Some(target) = target else {
            return self.target_client(client, origin);
        };
        let target = target.strip_suffix(':').unwrap_or(target);
        self.clients.iter().find_map(|(&id, c)| {
            c.attached?;
            let tty = c
                .hello
                .as_ref()
                .and_then(|h| h.tty.as_ref())
                .map_or("", |t| t.name.as_str());
            crate::model::ClientTarget::matches(&self.client_name(id), tty, target).then_some(id)
        })
    }

    /// Refresh [`crate::model::Model::client_targets`] from the attached
    /// clients, so a target's session part can name one.
    pub fn refresh_client_targets(&mut self) {
        let targets = self
            .clients
            .iter()
            .filter_map(|(&id, c)| {
                Some(crate::model::ClientTarget {
                    name: self.client_name(id),
                    tty: c
                        .hello
                        .as_ref()
                        .and_then(|h| h.tty.as_ref())
                        .map(|t| t.name.clone())
                        .unwrap_or_default(),
                    session: c.attached?,
                })
            })
            .collect();
        self.model.client_targets = targets;
    }

    /// A format context over `found` with `client` as `ft->c`.
    pub fn format_ctx(&self, found: crate::target::Found, client: Option<ClientId>) -> Ctx<'_> {
        let mut ctx = Ctx::new(&self.model, &self.info, &self.global_env, found);
        // cmdq_merge_formats: a hook's commands see its formats.
        ctx.extra.extend(
            self.cmd_formats
                .iter()
                .map(|(k, v)| (k.clone().into(), v.clone())),
        );
        ctx.clients = self.client_views();
        ctx.client = client.and_then(|id| Some(self.client_view(id, self.clients.get(&id)?)));
        // format_create(cmdq_get_client(item), ...): the running command's
        // client owns the jobs, whatever client the formats describe.
        ctx.jobs = Some(self.job_handle(self.cmd_client));
        ctx.old_layouts = self.old_layouts(self.cmd_client);
        ctx.tree_client = crate::format_ctx::TreeClient::Command(
            self.cmd_client
                .and_then(|id| self.clients.get(&id))
                .map(|c| std::rc::Rc::clone(&c.environ)),
        );
        ctx
    }

    /// `client` is a control client without `new-layouts`, which is dumped
    /// v1 layouts (`LAYOUT_CUSTOM_OLD_FORMAT`, format.c:874-877).
    pub fn old_layouts(&self, client: Option<ClientId>) -> bool {
        client
            .and_then(|id| self.clients.get(&id))
            .is_some_and(|c| c.control.is_some() && !c.flags.new_layouts)
    }

    // ------------------------------------------------------------- config

    /// cfg.c `start_cfg` (cfg.c:64-91): the files' commands go on the
    /// global queue with no client, parsed for `first`, the client that
    /// started the server (`pi.c`, attached or not), so `%if` conditions
    /// see it; errors become causes `file:line: message`. `first` waits
    /// for them (`cfg_client_done`) before its own command.
    fn start_cfg(&mut self, first: ClientId, origin: Origin) {
        use crate::cmdq::{End, NewBatch, Work};
        self.config_loaded = true;
        self.cfg_client = Some(first);
        let cwd = self
            .clients
            .get(&first)
            .and_then(|c| c.hello.as_ref())
            .map(|h| h.cwd.clone())
            .unwrap_or_default();
        let mut wait = NewBatch::new(Item::new(Some(first), cwd.clone()), Vec::new(), End::Quiet);
        wait.before.push(Work::CfgClientWait);
        self.cmdq_append(Some(first), wait);
        let opts = commands::source_file::LoadOpts {
            quiet: self.config.config_quiet,
            parse_client: Some((first, origin)),
            ..Default::default()
        };
        let mut item = Item::new(None, cwd);
        let mut groups = Vec::new();
        for file in self.config.config_files.clone() {
            groups.extend(commands::source_file::parse(self, &mut item, &file, opts));
        }
        let mut batch = NewBatch::new(item, Vec::new(), End::Config);
        batch.groups = groups;
        self.cmdq_append(None, batch);
    }

    /// `prompt_find_history_file` for the `history-file` option.
    fn history_file(&self) -> Option<PathBuf> {
        let option = self
            .model
            .options
            .get(TreeId::Server, "history-file")
            .map(|e| e.value.to_text(e.def, None, false))?;
        crate::prompt_history::history_path(&option, find_home(&self.global_env).as_deref())
    }

    /// `prompt_load_history` (prompt-history.c:79-106), once the config has
    /// run.
    fn prompt_load_history(&mut self) {
        let limit = usize::try_from(
            self.model
                .number_option(TreeId::Server, "prompt-history-limit"),
        )
        .unwrap_or(0);
        if let Some(path) = self.history_file() {
            self.prompt_history.load(&path, limit);
        }
    }

    /// `cfg_done` (cfg.c:47-62): the config has run; the first client's
    /// command may go.
    pub(crate) fn cfg_done(&mut self) {
        if self.cfg_finished {
            return;
        }
        self.cfg_finished = true;
        self.prompt_load_history();
        self.cfg_show_causes(None);
        if let Some(step) = self.cfg_wait.take() {
            self.cmdq_continue(step);
        }
    }

    // --------------------------------------------------------------- panes

    /// `default-terminal`, the `TERM` panes and jobs get.
    pub(crate) fn default_terminal(&self) -> String {
        self.model
            .options
            .get(TreeId::Server, "default-terminal")
            .map_or_else(
                || "tmux-256color".to_owned(),
                |e| e.value.to_text(e.def, None, false),
            )
    }

    /// `session_create` (session.c:135-147): a given name keeps one ID;
    /// otherwise the ID, after the group's name and a dash, with a new ID
    /// for each name already taken.
    fn new_session_id(&mut self, spec: &NewSession) -> (SessionId, String) {
        let prefix = spec.group.as_ref().map(|g| g.name.as_str());
        if let Some(n) = spec.name.clone() {
            return (self.model.session_ids.allocate(), n);
        }
        loop {
            let id = self.model.session_ids.allocate();
            let name = match prefix {
                Some(p) => format!("{p}-{}", id.0),
                None => id.0.to_string(),
            };
            if self.model.session_named(&name).is_none() {
                return (id, name);
            }
        }
    }

    /// Create a session with one window and one pane.
    pub fn create_session(&mut self, spec: NewSession) -> io::Result<SessionId> {
        let (id, name) = self.new_session_id(&spec);
        // cmd-new-session.c:282-283: update-environment from the global
        // session options, then `-e`.
        let mut env = Environ::default();
        if spec.update_env {
            let patterns = self.update_environment(TreeId::GlobalSession);
            crate::environ::update(
                &patterns,
                &Environ::from_pairs(spec.client_env.clone()),
                &mut env,
            );
        }
        for e in &spec.extra_env {
            if let Some((k, v)) = e.split_once('=') {
                env.set(k, v, false);
            }
        }
        let window_id = self.model.window_ids.allocate();
        let pane_id = self.model.pane_ids.allocate();
        let (cols, rows) = (u32::from(spec.cols), u32::from(spec.rows));
        let pane = self.spawn_pane(&PaneSpawn {
            pane: pane_id,
            window: window_id,
            session: id,
            session_env: &env,
            control_chars: spec.control_chars.as_deref(),
            extra_env: &[],
            client_path: client_path(&spec.client_env),
            argv: spec.argv,
            cwd: spec.cwd.clone(),
            rect: Geometry::new(cols, rows, 0, 0),
            cell_pixels: crate::model::cell_pixels(spec.cell_pixels),
            shell: None,
            empty: false,
        })?;
        self.insert_window(
            window_id,
            pane,
            spec.window_name,
            (cols, rows),
            spec.cell_pixels,
            None,
        );
        // spawn_window with idx -1: the first free index from base-index
        // (spawn.c:183-185); the session is new, so that is base-index.
        let index = u32::try_from(
            self.model
                .number_option(TreeId::GlobalSession, "base-index"),
        )
        .unwrap_or(0);
        let activity = self.model.touch();
        self.model.insert_session(Session {
            id,
            name,
            created: now_epoch(),
            activity,
            activity_secs: now_epoch(),
            cwd: spec.cwd,
            windows: BTreeMap::from([(index, window_id)]),
            current: index,
            last: Vec::new(),
            env,
            link_alerts: BTreeMap::new(),
            link_seq: BTreeMap::new(),
            link_tree: {
                let mut t = crate::model::rb::Tree::default();
                t.insert(index);
                t
            },
            last_attached: None,
            control_chars: spec.control_chars,
        });
        if let Some((x, y)) = spec.default_size {
            // cmd-new-session.c:274-280: -x/-y become the session's
            // default-size, which later windows use.
            self.model.options.set_table_value(
                TreeId::Session(id),
                "default-size",
                Value::String(format!("{x}x{y}")),
            );
        }
        // spawn_window (spawn.c:233-235), then cmd-new-session.c:328.
        self.fire_spawned(id, index, window_id, false);
        if let Some(g) = spec.group {
            // cmd-new-session.c:317-326.
            if let Some(with) = g.with {
                self.model.group_add(&g.name, with);
            }
            self.model.group_add(&g.name, id);
            self.model.group_sync_to(id);
            if let Some(first) = self.model.sessions[&id].windows.keys().next().copied() {
                self.model.set_current(id, first);
            }
        }
        self.model.fire_session("session-created", id, true);
        Ok(id)
    }

    /// The events of `spawn_window` / `spawn_pane` once the new window is
    /// linked (spawn.c:79-110, 233-235): pane-created, window-created,
    /// window-linked.
    pub(crate) fn fire_spawned(&mut self, s: SessionId, index: u32, w: WindowId, respawn: bool) {
        let Some(p) = self.model.windows.get(&w).map(Window::active) else {
            return;
        };
        self.fire_pane_created(s, index, p, false, respawn);
        if !respawn {
            self.model.fire_window("window-created", w);
            self.model.fire_winlink("window-linked", s, index, w);
        }
    }

    /// `spawn_fire_pane_created` (spawn.c:73-111).
    pub(crate) fn fire_pane_created(
        &mut self,
        s: SessionId,
        index: u32,
        p: PaneId,
        empty: bool,
        respawn: bool,
    ) {
        let m = &self.model;
        let Some(pane) = m.panes.get(&p) else { return };
        let w = pane.window;
        let cmd = crate::names::stringify_argv(&pane.argv);
        let command = if cmd.is_empty() {
            pane.shell.to_string_lossy().into_owned()
        } else {
            cmd
        };
        let cwd = vtmux_core::rawstr::from_os_str(pane.cwd.as_os_str());
        let ev = crate::events::Event::new("pane-created")
            .target(crate::target::Found {
                pane: Some(p),
                ..crate::target::Found::from_winlink(m, s, index)
            })
            .session(m, "session", s)
            .window(m, "window", w)
            .int("window_index", index)
            .pane("pane", p)
            .text("pane_command", command)
            .text("pane_current_path", cwd)
            .int("created_empty", i64::from(empty))
            .int("created_respawn", i64::from(respawn));
        self.model.push_event(ev);
    }

    /// The window half of `spawn_window` (spawn.c:183-241) once its first
    /// pane exists: the name (`default_window_name`, or the given one with
    /// `automatic-rename` turned off in the window's options), the option
    /// trees, the layout, and the pane marked changed as
    /// `window_set_active_pane` does, so automatic-rename looks at it.
    fn insert_window(
        &mut self,
        window_id: WindowId,
        mut pane: Pane,
        name: Option<String>,
        (cols, rows): (u32, u32),
        cell_pixels: (u32, u32),
        latest: Option<ClientId>,
    ) {
        let pane_id = pane.id;
        self.model.options.add_window(window_id);
        self.model.options.add_pane(pane_id, window_id);
        let name = if let Some(n) = name {
            self.model.options.set_table_value(
                TreeId::Window(window_id),
                "automatic-rename",
                Value::Flag(false),
            );
            n
        } else {
            // default_window_name (names.c:107-121).
            let cmd = crate::names::stringify_argv(&pane.argv);
            let from = if cmd.is_empty() {
                pane.shell.to_string_lossy().into_owned()
            } else {
                cmd
            };
            parse_window_name(&from)
        };
        // The name clock already started in spawn_pane (D-012).
        pane.changed = true;
        self.model.panes.insert(pane_id, pane);
        // spawn.c:601-609: the first pane goes through window_set_active_pane
        // (w->active is NULL even with -d), which stamps its active_point.
        self.model.stamp_active(pane_id);
        let activity = self.model.touch();
        self.model.windows.insert(
            window_id,
            Window {
                id: window_id,
                name,
                activity,
                activity_secs: now_epoch(),
                layout: CoreLayout::new(cols, rows, pane_id),
                panes: WindowPanes::new(pane_id),
                zoom: None,
                was_zoomed: None,
                last_layout: None,
                old_layout: None,
                pending_size: None,
                pending_pixels: (0, 0),
                // window_create (window.c:414-417).
                cell_pixels: crate::model::cell_pixels(cell_pixels),
                manual_size: (cols, rows),
                latest,
                alerts: crate::alerts::WindowAlerts::default(),
                menu: None,
                menu_last: (0, 0),
            },
        );
        // window_create -> window_update_activity.
        self.model.alerts_queue(window_id, crate::alerts::ACTIVITY);
        self.model.fix_panes(window_id);
    }

    /// `spawn_window` (spawn.c:79-241) for `new-window`: a window with one
    /// pane linked into an existing session at `index` (or the first free
    /// one from `base-index`), replacing the window there with `kill`, and
    /// made current unless `detached`. Errors are `spawn_window`'s causes.
    pub fn new_window(&mut self, nw: &NewWindow<'_>) -> Result<u32, String> {
        let s = nw.session;
        let mut detached = nw.detached;
        if let Some(index) = nw.index
            && self.model.sessions[&s].windows.contains_key(&index)
        {
            if !nw.kill {
                return Err(format!("index {index} in use"));
            }
            // spawn.c:162-180: unlink without session_detach; replacing the
            // current window always selects the new one.
            if self.model.sessions[&s].current == index {
                detached = false;
            }
            for pane in self.model.unlink_index(s, index) {
                self.close_pane_io(pane);
            }
        }
        let index = if let Some(i) = nw.index {
            i
        } else {
            let base = self.model.number_option(TreeId::Session(s), "base-index");
            let base = u32::try_from(base).unwrap_or(0);
            self.model
                .next_free_index(s, base)
                .ok_or_else(|| format!("couldn't add window -{}", i64::from(base) + 1))?
        };
        let ((cols, rows), pixels) = self.default_window_size(nw.client, s, None, None);
        let window_id = self.model.window_ids.allocate();
        let pane_id = self.model.pane_ids.allocate();
        let session_env = self.model.sessions[&s].env.clone();
        let session_chars = self.model.sessions[&s].control_chars.clone();
        let pane = self
            .spawn_pane(&PaneSpawn {
                pane: pane_id,
                window: window_id,
                session: s,
                session_env: &session_env,
                control_chars: session_chars.as_deref(),
                extra_env: nw.extra_env,
                client_path: nw.client_path,
                argv: nw.argv.clone(),
                cwd: nw.cwd.clone(),
                rect: Geometry::new(cols, rows, 0, 0),
                cell_pixels: crate::model::cell_pixels(pixels),
                shell: None,
                empty: nw.empty,
            })
            .map_err(|e| spawn_failed(&e))?;
        self.insert_window(
            window_id,
            pane,
            nw.name.clone(),
            (cols, rows),
            pixels,
            nw.client,
        );
        let session = self.model.sessions.get_mut(&s).expect("target session");
        session.windows.insert(index, window_id);
        session.sync_link_tree();
        if !session.windows.contains_key(&session.current) {
            session.current = index;
        }
        // spawn_pane fires pane-created; spawn_window selects, then fires
        // window-created and window-linked.
        let p = self.model.windows[&window_id].active();
        self.fire_pane_created(s, index, p, nw.empty, false);
        if !detached {
            self.model.set_current(s, index);
        }
        self.model.fire_window("window-created", window_id);
        self.model
            .fire_winlink("window-linked", s, index, window_id);
        // spawn.c:238.
        self.model.group_sync_from(s);
        Ok(index)
    }

    /// `server_kill_window` (server-fn.c:239-262) with the PTYs closed and
    /// control clients told.
    pub fn kill_window(&mut self, w: WindowId, renumber: bool) {
        let panes = self.model.kill_window(w, renumber);
        if !self.model.windows.contains_key(&w) {
            self.focus_stale.remove(&w);
        }
        for pane in panes {
            self.close_pane_io(pane);
        }
        self.recalculate_sizes();
    }

    /// The new pane's environment (`environ_for_session` plus the spawn
    /// additions, spawn.c:400-424), before `SHELL`.
    fn pane_environ(&self, ps: &PaneSpawn<'_>) -> Environ {
        let mut child = self.global_env.clone();
        ps.session_env.copy_into(&mut child);
        // environ_for_session (environ.c:243-250): TERM from default-terminal.
        child.set("TERM", &self.default_terminal(), false);
        child.set("TERM_PROGRAM", "tmux", false);
        child.set(
            "TERM_PROGRAM_VERSION",
            vtmux_core::version::TMUX_VERSION,
            false,
        );
        child.set("COLORTERM", "truecolor", false);
        child.set(
            "TMUX",
            &format!(
                "{},{},{}",
                self.socket.display(),
                std::process::id(),
                ps.session.0
            ),
            false,
        );
        for e in ps.extra_env {
            if let Some((k, v)) = e.split_once('=') {
                child.set(k, v, false);
            }
        }
        child.set("TMUX_PANE", &ps.pane.to_string(), false);
        // spawn.c:418-424: an unattached client's PATH replaces the
        // session's, so `tmux new myprogram` finds myprogram.
        if let Some(path) = ps.client_path {
            child.set("PATH", path, false);
        }
        child.set("PATH", &self.pane_path(child.get("PATH")), false);
        // D35: whatever token came in is not this pane's, option or not.
        child.unset(crate::environ::TOKEN_VAR);
        child
    }

    /// D35: a fresh token for a pane with a program, while the option is on;
    /// it goes into the pane's environment `child`.
    fn mint_resume(
        &self,
        ps: &PaneSpawn<'_>,
        child: &mut Environ,
    ) -> Option<crate::program_resume::ResumeStore> {
        if ps.empty
            || self
                .model
                .number_option(TreeId::Server, "vtmux-program-resume")
                == 0
        {
            return None;
        }
        let token = crate::program_resume::generate_token().ok()?;
        child.set(crate::environ::TOKEN_VAR, &token, false);
        Some(crate::program_resume::ResumeStore::new(token))
    }

    /// A new pane's terminal (`window_pane_create`, `screen_init`), or
    /// `ENOMEM` when libghostty can't allocate it (a 10000x10000 pane is
    /// about 800 MB): the command fails as a fork that fails does.
    fn new_pane_term(
        &self,
        ps: &PaneSpawn<'_>,
        (cols, rows): (u16, u16),
        history: usize,
    ) -> io::Result<PaneTerm> {
        let mut term = PaneTerm::try_new(cols, rows, history)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))?;
        term.set_cell_pixels(ps.cell_pixels);
        term.number_links_from(&self.link_numbers);
        term.set_colour_names(vtmux_core::colour::x11_rgb);
        // screen_init: the new screen's key mode follows `extended-keys`.
        term.set_extended_keys(self.model.extended_keys());
        term.reset_key_mode();
        // window.c:1479-1480: the host name, set directly (no event).
        term.set_title(&self.info.host);
        if ps.empty {
            empty_pane_modes(&mut term);
        }
        Ok(term)
    }

    /// The control characters of client `c`'s terminal (`tcgetattr` on
    /// its descriptor), as its `Hello` gave them.
    pub(crate) fn client_control_chars(&self, c: ClientId) -> Option<Vec<u8>> {
        let hello = self.clients.get(&c)?.hello.as_ref()?;
        Some(hello.ext.control_chars.clone()).filter(|cc| !cc.is_empty())
    }

    /// A pane terminal's VERASE (spawn.c:528-532): the server's `backspace`
    /// key when it is below 0x7f (a character key without modifiers), else
    /// `^?`.
    fn erase_char(&self) -> u8 {
        match self
            .model
            .options
            .get(TreeId::Server, "backspace")
            .map(|e| &e.value)
        {
            Some(OptionValue::Single(Value::Key(k))) => {
                u8::try_from(k.code()).ok().filter(|&b| b < 0x7f)
            }
            _ => None,
        }
        .unwrap_or(0o177)
    }

    /// `default-command` in `tree`, unless empty.
    fn default_command(&self, tree: TreeId) -> Option<String> {
        self.model
            .options
            .get(tree, "default-command")
            .map(|e| e.value.to_text(e.def, None, false))
            .filter(|cmd| !cmd.is_empty())
    }

    /// `spawn_pane` (spawn.c:216-617) for a new pane: the child environment
    /// (`environ_for_session` plus the spawn additions), the shell from
    /// `default-shell`, the PTY sized to `rect` (in pixels too), and a terminal whose title
    /// starts as the host name (window.c:1479-1480). The caller links the
    /// returned pane into the model.
    pub fn spawn_pane(&mut self, ps: &PaneSpawn<'_>) -> io::Result<Pane> {
        let mut child = self.pane_environ(ps);
        // The shell and history budget come from the session's options,
        // not the starting client's shell.
        let session_tree = TreeId::Session(ps.session);
        let shell = ps
            .shell
            .clone()
            .unwrap_or_else(|| self.default_shell(session_tree));
        // spawn.c:379-390: with no command and not respawning, the
        // session's `default-command` is the one word `$SHELL -c` runs.
        // A respawn keeps the pane's stored words.
        let mut argv = ps.argv.clone();
        if argv.is_empty() && ps.shell.is_none() {
            argv.extend(self.default_command(session_tree));
        }
        child.set("SHELL", &shell.to_string_lossy(), false);
        let program_resume = self.mint_resume(ps, &mut child);
        let cols = u16::try_from(ps.rect.sx).unwrap_or(u16::MAX).max(1);
        let rows = u16::try_from(ps.rect.sy).unwrap_or(u16::MAX).max(1);
        // The terminal before the fork: no child is left behind when
        // there is no memory for it.
        let history_limit =
            usize::try_from(self.model.number_option(session_tree, "history-limit")).unwrap_or(0);
        let mut term = self.new_pane_term(ps, (cols, rows), history_limit)?;
        term.set_program_resume_enabled(program_resume.is_some());
        // spawn.c:458-464: an empty pane forks nothing.
        let spawned = if ps.empty {
            None
        } else {
            Some(sys::pty::spawn(&sys::pty::SpawnSpec {
                program: sys::pty::Program::Pane(argv.clone()),
                shell: shell.clone(),
                cwd: ps.cwd.clone(),
                home: find_home(&self.global_env),
                env: child.for_process(),
                cols,
                rows,
                pixels: crate::model::pty_pixels((cols, rows), ps.cell_pixels),
                chars: sys::pty::PaneChars {
                    session: ps.control_chars.map(<[u8]>::to_vec),
                    erase: self.erase_char(),
                },
            })?)
        };
        let (io, pid, tty) = match spawned {
            Some(spawned) => {
                let tty = sys::pty::tty_name(&spawned.master).unwrap_or_default();
                let io = PaneIo::new(spawned.master);
                io.register(self.poll.registry(), Token(PANE_BASE + ps.pane.0 as usize))?;
                (Some(io), spawned.pid.as_raw_nonzero().get(), tty)
            }
            None => (None, 0, String::new()),
        };
        Ok(Pane {
            id: ps.pane,
            window: ps.window,
            term,
            io,
            empty: ps.empty,
            wait_step: None,
            editor: None,
            pid,
            tty,
            argv,
            shell,
            cwd: ps.cwd.clone(),
            exited: false,
            status: None,
            dead_time: None,
            changed: false,
            unseen_changes: false,
            output_at: None,
            last_input_at: None,
            // tmux's first check_window_name runs the turn it forked, when
            // #{pane_current_command} is still the forked server ("tmux")
            // or the shell before it execs: a race that goes differently
            // every run, and a pane that prints nothing keeps what it read.
            // The name clock starts at the spawn instead (a new window, a
            // split, a respawn), so the first check comes one NAME_INTERVAL
            // later and sees the command (D-012).
            last_rename: Some(Instant::now()),
            rect: ps.rect,
            history_limit,
            input_off: false,
            focused: false,
            active_point: 0,
            resizes: Vec::new(),
            resize_timer: None,
            modes: Vec::new(),
            search: None,
            prompt: None,
            prompt_owner: None,
            mode_prompt: None,
            mode_prompt_owner: None,
            compress: crate::compress::PaneCompress::default(),
            pipe: None,
            sb: crate::scrollbar::AutoHide::default(),
            over_zoom: false,
            capture_keys: false,
            close_on_click: false,
            close_on_cancel: false,
            requests: crate::term_queries::PaneRequests::default(),
            output_generation: 0,
            last_output_time: None,
            shell_commands: crate::model::ShellCommands::default(),
            program_status: crate::program_status::ProgramStatus::default(),
            program_resume,
            kitty_owner: [None; 2],
            graphics: crate::model::PaneGraphics::default(),
        })
    }

    /// `server_destroy_session` + `session_destroy`: its panes' processes
    /// get SIGHUP when their PTYs close.
    pub fn destroy_session(&mut self, s: SessionId) {
        let panes = self.model.remove_session(s);
        for pane in panes {
            self.close_pane_io(pane);
        }
        self.close_dropped();
    }

    /// `server_check_unattached` (server-fn.c:529-560), after a client
    /// leaves or changes session: every session with no attached client
    /// whose `destroy-unattached` says so goes, in name order, each
    /// judged once the ones before it are gone (`keep-last` keeps the
    /// last of a group, `keep-group` a session alone in its group).
    pub(crate) fn check_unattached(&mut self) {
        let names: Vec<SessionId> = self.model.by_name.values().copied().collect();
        for s in names {
            if !self.model.sessions.contains_key(&s) || self.attached_sessions().contains(&s) {
                continue;
            }
            let group = self.model.groups.members_of(s).map(<[_]>::len);
            let destroy = match self
                .model
                .number_option(TreeId::Session(s), "destroy-unattached")
            {
                1 => true,
                2 => group.is_some_and(|n| n > 1),
                3 => group != Some(1),
                _ => false,
            };
            if destroy {
                self.destroy_session(s);
                self.drain_events();
            }
        }
    }

    /// `server_destroy_session` (server-fn.c:486-527): the clients of a
    /// session that went move to the session `detach-on-destroy` picks, or
    /// are left to exit. A session it picks that went in the same command
    /// (a group destroyed together) is only noted: that session's own
    /// destruction moves them on again.
    pub(crate) fn session_destroyed(&mut self, d: &crate::events::Destroyed) {
        let attached = self.attached_sessions();
        let activity =
            |(s, a): (SessionId, u64)| self.model.sessions.get(&s).map_or(a, |x| x.activity);
        // server_find_session: the most recently active session but this
        // one, the first in name order on a tie.
        let newest = |detached_only: bool| {
            let mut out: Option<(SessionId, u64)> = None;
            for &(s, a) in &d.sessions {
                let a = activity((s, a));
                if s == d.session || (detached_only && attached.contains(&s)) {
                    continue;
                }
                if out.is_none_or(|(_, b)| a > b) {
                    out = Some((s, a));
                }
            }
            out.map(|(s, _)| s)
        };
        // session_previous_session / session_next_session by name.
        let step = |forward: bool| {
            let n = d.sessions.len();
            let i = d.sessions.iter().position(|(s, _)| *s == d.session)?;
            let j = if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            };
            Some(d.sessions[j].0).filter(|s| *s != d.session)
        };
        let s_new = match d.mode {
            0 => newest(false),
            2 => newest(true),
            3 => step(false),
            4 => step(true),
            _ => None,
        };
        let cs_new = if s_new.is_none() && matches!(d.mode, 1 | 2) {
            newest(false)
        } else {
            None
        };
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.attached == Some(d.session))
            .map(|(id, _)| *id)
            .collect();
        // Moving one client on can drop another (a notification flushes a
        // closing control client whose queue drained): a client gone by
        // its turn is skipped.
        for id in ids {
            let Some(c) = self.clients.get(&id) else {
                continue;
            };
            let no_detach = c.flags.no_detach_on_destroy;
            let Some(to) = s_new.or(cs_new.filter(|_| no_detach)) else {
                continue;
            };
            let Some(c) = self.clients.get_mut(&id) else {
                continue;
            };
            // c->session = NULL, c->last_session = NULL first.
            c.attached = None;
            c.last_session = None;
            if self.model.sessions.contains_key(&to) {
                self.switch_session(id, to);
            } else {
                c.attached = Some(to);
            }
        }
    }

    /// `server_destroy_pane` with remain-on-exit off: hang up the pane,
    /// take it out of its window; the window and an emptied session go
    /// with the last pane.
    pub fn destroy_pane(&mut self, p: PaneId) {
        self.hangup_pane(p);
        let panes = self.model.remove_pane(p);
        for pane in panes {
            self.close_pane_io(pane);
        }
    }

    /// `server_destroy_pane(wp, 1)` for a pane whose program went
    /// ([`Self::destroy_exited_pane`], remain-on-exit aside).
    pub(crate) fn pane_exited(&mut self, p: PaneId) {
        self.non_pane_work += 1;
        self.destroy_exited_pane(p, true);
    }

    /// `server_fire_pane_exit` (server-fn.c:35-56) once the status is in
    /// (`PANE_STATUSREADY`): kill-pane and friends fire nothing.
    pub(crate) fn fire_pane_exit(&mut self, name: &str, p: PaneId) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        let Some(status) = pane.status else { return };
        let w = pane.window;
        let mut ev = crate::events::Event::new(name)
            .target(crate::target::Found::from_pane(&self.model, p))
            .pane("pane", p)
            .window(&self.model, "window", w);
        ev = match status {
            crate::jobs::JobStatus::Exited(code) => ev.int("exit_status", code),
            crate::jobs::JobStatus::Signaled(sig) => ev.text("exit_signal", sig_name(sig)),
            crate::jobs::JobStatus::Unknown => ev,
        };
        ev = ev.int("exit_success", i64::from(status.success()));
        self.model.push_event(ev);
    }

    /// `respawn-pane` (spawn.c:312-345 with `SPAWN_RESPAWN|SPAWN_KILL`):
    /// close the pane's PTY (its process gets SIGHUP), reset its screen
    /// (`screen_reinit`: history and title stay) and start `ps` in it. The
    /// pane keeps its ID, place and terminal; the old process's exit no
    /// longer matches the pane, which now has the new pid.
    pub fn respawn_pane(&mut self, ps: &PaneSpawn<'_>) -> io::Result<()> {
        let p = ps.pane;
        // The old process is hung up once the new PTY is made: while its
        // master is open, the new one cannot take its minor ([`hang_up`]).
        let old = self.model.panes.get_mut(&p).and_then(|pane| {
            let io = pane.io.take()?;
            io.deregister(self.poll.registry());
            Some((io, pane.pid))
        });
        // D35: records of exited or pid-reused owners no longer count, and
        // whether one is left is read while the old process is still up:
        // hanging it up first would drop its own report.
        let resume_had = self.model.panes.get_mut(&p).is_some_and(|pane| {
            pane.program_resume.as_mut().is_some_and(|r| {
                r.prune(&sys::pty::process_info);
                r.best(&sys::pty::process_info).is_some()
            })
        });
        // spawn.c:343-346: output the control clients still had queued
        // from the old process goes.
        self.control_reset_pane(p);
        // spawn.c:328: the pane leaves its modes.
        self.reset_mode_all(p);
        let fresh = self
            .model
            .panes
            .contains_key(&p)
            .then(|| self.spawn_pane(ps));
        if let Some((io, pid)) = old {
            hang_up(io, pid);
        }
        let Some(fresh) = fresh else {
            return Ok(());
        };
        // D34: the records go with a hook for the change to empty.
        self.program_status_change(p, crate::program_status::ProgramStatus::reset);
        // input_free: the old program's requests go.
        let gone = self
            .model
            .panes
            .get_mut(&p)
            .map(|pane| pane.requests.clear())
            .unwrap_or_default();
        self.requests_gone(gone);
        let extended_keys = self.model.extended_keys();
        let Some(pane) = self.model.panes.get_mut(&p) else {
            return fresh.map(|_| ());
        };
        // screen_reinit and a fresh input parser: alternate screen off,
        // scroll region, cursor home, visible lines cleared, modes back to
        // cursor+wrap, default attributes, default tabs (DECST8C,
        // `screen_reset_tabs`). input_free ends
        // synchronized output (input.c:922).
        pane.term.reset_input();
        pane.term.stop_sync();
        // D29: a respawn ends the old program's kitty keyboard grant, on
        // both screens.
        pane.term.reset_kitty_keys();
        pane.kitty_owner = [None; 2];
        // D33: and its graphics grants, with its images.
        pane.reset_graphics();
        // grid_clear_lines: an erase, never into history (scroll-on-clear
        // is for the program's clears).
        pane.term.set_scroll_on_clear(false);
        // input_free: its grant of mode 2048 (D31) goes with the old
        // program's requests (above).
        pane.term.end_inband_resize();
        // D34: and its program status, grant and records.
        pane.term.set_program_status_granted(false);
        // D35: and its resume token and records; the bodies still queued
        // went with the scanner switched off.
        pane.program_resume = None;
        pane.term.set_program_resume_enabled(false);
        // The cursor goes home first (screen.c:111-117; DECSTBM and DECOM
        // home it too, so they come before), then screen_alternate_off(s,
        // NULL, 0): no cursor restored, but its resize back to the pane's
        // size moves the homed one (a taller pane pulls history back above
        // it), and nothing homes it again; then saved_cx and saved_cy go
        // (screen.c:122-125). MODE_CRLF stays (screen.c:117): a pane once
        // empty keeps it.
        pane.term.feed(
            b"\x1b[r\x1b[?6l\x1b[H\x1b[?47l\x1b[m\x1b[2J\x1b[?7h\x1b[?25h\x1b[?1l\x1b>\x1b[4l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1004l\x1b[?2031l",
        );
        let _ = pane.term.take_replies();
        // Default tab stops (DECST8C), past the scanner: it drops the
        // sequence as one tmux does not know from a program.
        pane.term.reset_tab_stops();
        // The mode bits the terminal does not hold: blinking and the very
        // visible cursor (the shape stays).
        pane.term.reinit_cursor_modes();
        pane.term.forget_alternate_saved();
        pane.term.reset_progress_bar();
        // screen_reinit (spawn.c:329) under the current `extended-keys`.
        pane.term.set_extended_keys(extended_keys);
        pane.term.reset_key_mode();
        if ps.empty {
            empty_pane_modes(&mut pane.term);
        }
        pane.compress.observe(&pane.term, Instant::now());
        // spawn.c:349, 587: the old status and the dead pane's line go
        // with the old process.
        pane.exited = false;
        pane.status = None;
        pane.dead_time = None;
        pane.changed = true;
        let fresh = match fresh {
            Ok(fresh) => fresh,
            Err(e) => {
                // spawn.c:478-488: a failed fork leaves the pane in place
                // with its new command and directory and no process (pid
                // -1): the old process's exit matches no pane, so the pane
                // stays, not dead, until a respawn or kill-pane.
                pane.pid = 0;
                pane.empty = false;
                if !ps.argv.is_empty() {
                    pane.argv.clone_from(&ps.argv);
                }
                pane.cwd.clone_from(&ps.cwd);
                if resume_had {
                    self.model.fire_pane("vtmux-pane-program-resume", p);
                }
                return Err(e);
            }
        };
        pane.program_resume = fresh.program_resume;
        pane.term
            .set_program_resume_enabled(pane.program_resume.is_some());
        pane.io = fresh.io;
        pane.empty = fresh.empty;
        pane.last_rename = fresh.last_rename;
        // spawn.c (tmux 3.8a #5701): an empty respawn clears pid/tty so the
        // hung-up old process's SIGCHLD does not destroy the empty pane.
        pane.pid = fresh.pid;
        pane.tty = fresh.tty;
        pane.argv = fresh.argv;
        pane.shell = fresh.shell;
        pane.cwd = fresh.cwd;
        if resume_had {
            self.model.fire_pane("vtmux-pane-program-resume", p);
        }
        Ok(())
    }

    /// `window_pane_wait_finish` (window.c:1486-1507): the `split-window
    /// -W` waiting on the pane goes on, an unattached client exiting with
    /// the process's status (128 + SIGHUP when it has none yet: the pane was
    /// killed).
    fn pane_wait_finish(&mut self, pane: &mut Pane) {
        let Some(step) = pane.wait_step.take() else {
            return;
        };
        let retval = match pane.status {
            Some(crate::jobs::JobStatus::Exited(code)) => code,
            Some(crate::jobs::JobStatus::Signaled(sig)) => 128 + sig,
            None | Some(crate::jobs::JobStatus::Unknown) => 128 + libc::SIGHUP,
        };
        self.cmdq_with_item(step, |server, item| {
            if item
                .client
                .is_some_and(|c| server.client_session(c).is_none())
            {
                item.status = retval;
            }
        });
        self.cmdq_continue(step);
    }

    pub(crate) fn close_pane_io(&mut self, mut pane: Pane) {
        // input_free: the requests the pane's program had out go with it.
        let gone = pane.requests.clear();
        self.requests_gone(gone);
        // Any window destroyed along with this pane (destroy-unattached,
        // last-pane exit, kill-window, group-sync) leaves focus_stale too.
        if !self.model.windows.contains_key(&pane.window) {
            self.focus_stale.remove(&pane.window);
        }
        // window_pane_destroy: window_pane_wait_finish and
        // spawn_editor_finish first.
        self.pane_wait_finish(&mut pane);
        if let Some(editor) = pane.editor.take() {
            self.editor_finish(editor, pane.status);
        }
        // window_pane_destroy: window_pane_clear_prompt frees the prompt's
        // owner, with no pane-prompt-closed (PANE_DESTROYED).
        if let Some(owner) = pane.prompt_owner.take() {
            owner.free(self);
        }
        if let Some(owner) = pane.mode_prompt_owner.take() {
            owner.free(self);
        }
        if let Some(pipe) = pane.pipe.take() {
            self.pipe_drop(pipe);
        }
        if let Some(io) = pane.io.take() {
            io.deregister(self.poll.registry());
            // window_pane_destroy closes the master; the kernel sends the
            // session leader SIGHUP. Sending it ourselves too covers a
            // child that has not set up its controlling terminal yet.
            // The master closes first ([`hang_up`]).
            hang_up(io, pane.pid);
        }
    }

    /// Close the panes of windows a group synchronisation destroyed
    /// ([`crate::model::Model::group_sync1`]).
    pub(crate) fn close_dropped(&mut self) {
        for pane in std::mem::take(&mut self.model.dropped) {
            self.close_pane_io(pane);
        }
    }

    pub(crate) fn hangup_pane(&mut self, p: PaneId) {
        if let Some(pane) = self.model.panes.get_mut(&p)
            && let Some(io) = pane.io.take()
        {
            io.deregister(self.poll.registry());
            hang_up(io, pane.pid);
        }
    }

    /// Keys were queued for pane `p`: arm WRITABLE if they did not all go.
    pub fn pane_output_queued(&mut self, p: PaneId) {
        if let Some(io) = self.model.panes.get(&p).and_then(|x| x.io.as_ref()) {
            let _ = io.reregister(self.poll.registry(), Token(PANE_BASE + p.0 as usize));
        }
    }

    fn pane_writable(&mut self, p: PaneId) {
        if let Some(io) = self.model.panes.get_mut(&p).and_then(|x| x.io.as_mut()) {
            io.flush();
        }
        self.pane_output_queued(p);
    }

    /// `input_parse_buffer` (input.c:1044-1075): `bytes` from pane `p`'s
    /// program, or written to an empty pane (`display-message -I`), into
    /// its terminal, with what that sets off. `flooding`: more of a flood
    /// rather than the start of a burst.
    #[expect(clippy::too_many_lines, reason = "one step per thing a read does")]
    pub(crate) fn pane_input(&mut self, p: PaneId, bytes: &[u8], flooding: bool) {
        if bytes.is_empty() {
            return;
        }
        self.turn_work += 1;
        let PaneInputOptions {
            cursor_style,
            input_buffer,
            extended_keys,
            kitty_keys,
            scroll_on_clear,
            allow_set_title,
            inband_resize,
            program_status,
        } = self.pane_input_options.get(&self.model, p);
        let redraw_pending = self.model.redraw_panes.contains(&p);
        let cell = self.model.cell_pixels_of(p);
        self.model.prepare_graphics(p);
        let Some(pane) = self.model.panes.get_mut(&p) else {
            return;
        };
        // input.c:2163-2180 read the window's cell size as they answer.
        pane.term.set_cell_pixels(cell);
        pane.term.set_cursor_style_option(cursor_style);
        pane.term.set_scroll_on_clear(scroll_on_clear);
        pane.term.set_allow_set_title(allow_set_title);
        pane.term.set_inband_resize(inband_resize);
        pane.term.set_program_status_enabled(program_status);
        let before = (pane.term.title(), pane.term.pwd());
        let alternate = pane.term.alternate_on();
        pane.term
            .set_input_buffer_size(usize::try_from(input_buffer).unwrap_or(0));
        pane.term.set_extended_keys(extended_keys);
        pane.term.set_kitty_keys(kitty_keys);
        pane.end_dead_kitty_grants();
        pane.term.feed(bytes);
        pane.note_kitty_grants();
        // input.c:1065-1068: output to a pane not in a mode is written
        // through it, so its cursor moves arm the window's offset timer.
        let cursor_moved = pane.modes.is_empty();
        let passthrough = pane.term.take_passthrough();
        let renames = pane.term.take_renames();
        let now = Instant::now();
        pane.compress.observe(&pane.term, now);
        pane.output_at = Some(now);
        let echo = pane
            .last_input_at
            .is_some_and(|t| now.saturating_duration_since(t) < INPUT_ECHO_WINDOW);
        let entered_alternate = !alternate && pane.term.alternate_on();
        // input.c:2725-2740: a new title (OSC 0/2) or path
        // (OSC 7) redraws the status of the window's sessions.
        let retitled = (pane.term.title(), pane.term.pwd()) != before;
        let events = pane.term.take_events();
        let titled = events.iter().any(|e| matches!(e, TermEvent::Title(_)));
        pane.output_generation += 1;
        pane.changed = true;
        // input.c:1061: new input while in a mode.
        pane.unseen_changes |= !pane.modes.is_empty();
        let redraw = pane.term.take_redraw();
        let answers = pane.term.take_answers();
        let toggled_alternate = alternate != pane.term.alternate_on();
        // A mode 2048 report (D31) may have gone to the program.
        let reported = entered_alternate && pane.flush_resizes(cell);
        // input_parse_buffer -> window_update_activity on every
        // non-empty read (input.c:1053): W/t sorts and lsw -O
        // activity order by it.
        let window = pane.window;
        self.dirty_pane_windows.insert(window);
        self.model.graphics_fed(p, now);
        // input.c:1054-1056: pane-activity once a loop turn
        // (server_client_loop clears PANE_ACTIVITY), before what the
        // output itself fires.
        if self.activity_fired.insert(p) {
            self.fire_pane_often("pane-activity", p);
        }
        if cursor_moved {
            self.cursor_moved_in(window);
        }
        let stamp = self.model.touch();
        if let Some(w) = self.model.windows.get_mut(&window) {
            w.activity = stamp;
            w.activity_secs = crate::model::now_epoch();
        }
        self.model.alerts_queue(window, alerts::ACTIVITY);
        self.model.follow_term(p);
        // screen_write_alternateon/off (screen-write.c:3162, 3191):
        // layout_fix_panes, so a reserved scrollbar comes and goes.
        if toggled_alternate && self.model.scrollbars(window) != crate::scrollbar::Scrollbars::Off {
            self.model.fix_panes(window);
            self.model.redraw(crate::model::Redraw::Window(window));
        }
        // ...and server_redraw_window_borders: a border style reading
        // #{alternate_on} is expanded again.
        if toggled_alternate {
            self.model
                .redraw(crate::model::Redraw::WindowBorders(window));
        }
        if !flooding {
            if echo {
                self.burst_started.insert(p);
            } else {
                self.output_burst.insert(p);
            }
        }
        if redraw {
            self.model.redraw_panes.insert(p);
        }
        if retitled || titled {
            self.model
                .redraw(crate::model::Redraw::WindowStatus(window));
        }
        for event in events {
            self.pane_term_event(p, window, event);
        }
        self.program_resume_drain(p);
        for name in renames {
            self.pane_rename(p, window, &name);
        }
        // An empty pane has no program to answer (pane_reply writes
        // nowhere).
        if !answers.is_empty() {
            self.pane_answers(p, answers);
        }
        if reported {
            self.pane_output_queued(p);
        }
        self.control_output(p, bytes);
        self.pipe_write(p, bytes);
        self.pane_passthrough(p, passthrough, redraw_pending);
    }

    /// What pane `p`'s program did while its output was parsed, in order.
    fn pane_term_event(&mut self, p: PaneId, window: WindowId, event: TermEvent) {
        let now = crate::model::now_epoch();
        let commands = self.model.panes.get_mut(&p).map(|x| &mut x.shell_commands);
        match event {
            // input_fire_pane_title_changed (input.c:795-809): one event
            // per OSC 0/2 and per title stack pop.
            TermEvent::Title(title) => {
                let ev = crate::events::Event::new("pane-title-changed")
                    .target(crate::target::Found::from_pane(&self.model, p))
                    .pane("pane", p)
                    .window(&self.model, "window", window)
                    .text("new_title", title);
                self.model.push_event(ev);
            }
            // input_c0_dispatch BEL (input.c:1322-1326): pane-bell for
            // each, whatever monitor-bell says, then alerts_queue.
            TermEvent::Bells(n) => {
                for _ in 0..n {
                    self.model.fire_pane("pane-bell", p);
                }
                self.model.alerts_queue(window, alerts::BELL);
            }
            // input_osc_133 (input.c:3289-3328).
            TermEvent::Prompt => {
                if let Some(c) = commands {
                    c.last_prompt = Some(now);
                }
                self.model.fire_pane("pane-shell-prompt", p);
                self.program_status_change(
                    p,
                    crate::program_status::ProgramStatus::on_prompt_start,
                );
            }
            TermEvent::CommandStarted => {
                if let Some(c) = commands {
                    c.start(now);
                }
                self.fire_command_event("pane-command-started", p, window, now);
            }
            TermEvent::CommandFinished(status) => {
                if let Some(c) = commands {
                    c.finish(now, status);
                }
                self.fire_command_event("pane-command-finished", p, window, now);
            }
            // input_set_progress_bar (input.c:3016-3026): the borders and
            // status of the window, which the next redraw passes to each
            // client's terminal (`client_progress_bar`).
            TermEvent::Progress => {
                self.model
                    .redraw(crate::model::Redraw::WindowBorders(window));
                self.model
                    .redraw(crate::model::Redraw::WindowStatus(window));
            }
            TermEvent::Notification(n) => self.pane_notification(window, &n),
            // D34: in order with the prompts around it.
            TermEvent::ProgramStatus(ev) => self.program_status_change(p, |s| s.apply(&ev)),
        }
    }

    /// D35: verify the OSC 7577 reports pane `p`'s output held; the hook
    /// fires when the resume state they leave differs. A report that is
    /// ignored looks up no process.
    fn program_resume_drain(&mut self, p: PaneId) {
        let Some(pane) = self.model.panes.get_mut(&p) else {
            return;
        };
        let bodies = pane.term.drain_program_resume();
        let Some(store) = pane.program_resume.as_mut().filter(|_| !bodies.is_empty()) else {
            return;
        };
        let now = u64::try_from(crate::model::now_epoch()).unwrap_or(0);
        let euid = sys::pty::euid();
        let mut changed = false;
        for body in &bodies {
            changed |= store
                .report(body, now, euid, &sys::pty::process_info)
                .changed();
        }
        if changed {
            self.model.fire_pane("vtmux-pane-program-resume", p);
        }
    }

    /// D34: change pane `p`'s program status records; the hook fires when
    /// the summary state changed, the pane's borders and status are drawn
    /// again when anything they show did.
    pub(crate) fn program_status_change(
        &mut self,
        p: PaneId,
        f: impl FnOnce(&mut crate::program_status::ProgramStatus) -> crate::program_status::Changed,
    ) {
        let Some(pane) = self.model.panes.get_mut(&p) else {
            return;
        };
        let window = pane.window;
        let changed = f(&mut pane.program_status);
        if changed.state {
            pane.program_status
                .stamp(u64::try_from(crate::model::now_epoch()).unwrap_or(0));
        }
        if changed.any {
            self.model
                .redraw(crate::model::Redraw::WindowBorders(window));
            self.model
                .redraw(crate::model::Redraw::WindowStatus(window));
        }
        if changed.state {
            self.model.fire_pane("vtmux-pane-program-status", p);
        }
    }

    /// D34: `done` and `error` are seen once their pane is focused: its
    /// window's active pane with a focused client looking at the window,
    /// whatever `focus-events` says, and a pane whose program is gone
    /// included. Acts on the gain only.
    pub(crate) fn program_status_focus_scan(&mut self) {
        #[cfg(test)]
        {
            self.focus_scans += 1;
        }
        for (p, on) in self.program_status_focus_now() {
            let Some(pane) = self.model.panes.get_mut(&p) else {
                continue;
            };
            if pane.program_status.focused == on {
                continue;
            }
            pane.program_status.focused = on;
            if on {
                self.program_status_change(p, crate::program_status::ProgramStatus::on_focus);
            }
        }
    }

    /// Each pane and whether it is focused now (see the scan).
    fn program_status_focus_now(&self) -> Vec<(PaneId, bool)> {
        self.model
            .panes
            .values()
            .map(|pane| {
                let w = pane.window;
                let window = self.model.windows.get(&w);
                let on = window.map(Window::active) == Some(pane.id)
                    && window.is_some_and(|x| x.menu.is_none())
                    && self.clients.values().any(|c| {
                        c.focused
                            && c.popup.is_none()
                            && c.control.is_none()
                            && c.attached
                                .and_then(|s| self.model.current_of(s))
                                .is_some_and(|(_, cw, _)| cw == w)
                    });
                (pane.id, on)
            })
            .collect()
    }

    /// After a snapshot import: what is focused already stays so, with no
    /// gain to act on.
    pub(crate) fn program_status_focus_baseline(&mut self) {
        for (p, on) in self.program_status_focus_now() {
            if let Some(pane) = self.model.panes.get_mut(&p) {
                pane.program_status.focused = on;
            }
        }
    }

    /// `input_fire_command_event` (input.c:3224-3262): the pane event
    /// with the session and window index it is found in, and what OSC 133
    /// said of the command.
    fn fire_command_event(&mut self, name: &str, p: PaneId, window: WindowId, now: i64) {
        let Some(c) = self.model.panes.get(&p).map(|x| x.shell_commands) else {
            return;
        };
        let fs = crate::target::Found::from_pane(&self.model, p);
        let mut ev = crate::events::Event::new(name).target(fs);
        if let Some(s) = fs.session {
            ev = ev.session(&self.model, "session", s);
        }
        if let Some(i) = fs.index {
            ev = ev.int("window_index", i);
        }
        ev = ev.window(&self.model, "window", window).pane("pane", p);
        if let Some(status) = c.status {
            ev = ev.int("command_status", status);
        }
        if let Some(t) = c.started {
            ev = ev.int("command_start_time", t);
        }
        if let Some(t) = c.ended {
            ev = ev.int("command_end_time", t);
        }
        if let Some(d) = c.duration(now) {
            ev = ev.int("command_duration", d);
        }
        self.model.push_event(ev);
    }

    /// Whether any pane currently has at least one mode on its stack.
    fn any_pane_in_mode(&self) -> bool {
        self.model.panes.values().any(|p| !p.modes.is_empty())
    }

    /// `server_client_check_pane_buffer`'s end (server-client.c:2113-2124),
    /// each loop turn: a pane is read unless only control clients that
    /// are behind would get its output, so its program blocks on its
    /// terminal instead of the server holding what it writes.
    fn pane_reads(&mut self) {
        if !self.any_pane_held && !self.clients.values().any(|c| c.control.is_some()) {
            return;
        }
        let mut any_held = false;
        let panes: Vec<(PaneId, WindowId)> = self
            .model
            .panes
            .iter()
            .filter(|(_, x)| x.io.is_some())
            .map(|(&p, x)| (p, x.window))
            .collect();
        for (p, w) in panes {
            let held = self.control_holds_pane(p, w);
            any_held |= held;
            let on = !held;
            let Some(io) = self.model.panes.get(&p).and_then(|x| x.io.as_ref()) else {
                continue;
            };
            if io.set_reading(on) {
                let _ = io.reregister(self.poll.registry(), Token(PANE_BASE + p.0 as usize));
                if on {
                    // What arrived while it was not read.
                    self.backlog.insert(p);
                }
            }
        }
        self.any_pane_held = any_held;
    }

    /// `input_exit_rename` (input.c:2825-2855): `ESC k name ST` from pane
    /// `p` names its window `w`, if the pane's `allow-rename` lets it and
    /// the name is valid UTF-8 (printable ASCII). A name turns
    /// `automatic-rename` off on the window; an empty one unsets it there
    /// and empties the name unless the option is still on. Either way the
    /// name is cleaned as a program's (`window_set_name(w, name, 1)`).
    fn pane_rename(&mut self, p: PaneId, w: WindowId, name: &[u8]) {
        if self.model.number_option(TreeId::Pane(p), "allow-rename") == 0 {
            return;
        }
        let name = vtmux_core::rawstr::from_bytes(name);
        if !crate::names::check_name(&name) {
            return;
        }
        let tree = TreeId::Window(w);
        if name.is_empty() {
            self.model.options.unset(tree, "automatic-rename", None);
            if self.model.number_option(tree, "automatic-rename") == 0 {
                self.model.set_window_name(w, "");
            }
        } else {
            self.model
                .options
                .set_table_value(tree, "automatic-rename", Value::Flag(false));
            self.model
                .set_window_name(w, &crate::names::clean_untrusted(&name));
        }
        // server_redraw_window_borders, server_status_window.
        self.model.redraw(crate::model::Redraw::Window(w));
        self.model.redraw(crate::model::Redraw::WindowStatus(w));
    }

    /// Read a bounded amount from pane `p` (tmux reads once per libevent
    /// callback), so a pane flooding output cannot starve clients.
    /// `flooding`: the pane was in the backlog, so what it wrote is more of
    /// a flood rather than the start of a burst.
    fn pane_readable(&mut self, p: PaneId, flooding: bool) {
        const READS_PER_TURN: usize = 1;
        // Not read while only control clients that are behind would get
        // its output ([`Self::pane_reads`]).
        if self
            .model
            .panes
            .get(&p)
            .and_then(|x| x.io.as_ref())
            .is_some_and(|io| !io.reading())
        {
            return;
        }
        let mut closed = false;
        for turn in 0.. {
            if turn == READS_PER_TURN {
                self.backlog.insert(p);
                break;
            }
            let Some(io) = self.model.panes.get_mut(&p).and_then(|x| x.io.as_mut()) else {
                return;
            };
            match io.read() {
                ReadResult::Data(bytes) => {
                    // input_parse_pane (input.c:1037): only the program's
                    // own output stamps it, not `display-message -I`.
                    if let Some(pane) = self.model.panes.get_mut(&p) {
                        pane.last_output_time = Some(crate::model::now_epoch());
                    }
                    self.pane_input(p, &bytes, flooding);
                    // A short burst (a key's echo, a prompt) with nothing
                    // more waiting is no flood: the next output raises the
                    // poll again, so the pane needs no turn of its own
                    // just to read WouldBlock. A pane already flooding, or
                    // a read that came near full, goes on in the backlog
                    // and its frames stay paced.
                    if !flooding
                        && bytes.len() < SHORT_READ
                        && self
                            .model
                            .panes
                            .get(&p)
                            .and_then(|x| x.io.as_ref())
                            .is_some_and(|io| io.readable_bytes() == 0)
                    {
                        break;
                    }
                }
                ReadResult::WouldBlock => break,
                ReadResult::Closed => {
                    closed = true;
                    break;
                }
            }
        }
        self.pane_output_queued(p);
        if closed {
            // window_pane_error_callback: the PTY is gone. The pane goes
            // once the exit status is in (server_destroy_pane returns
            // early without PANE_STATUSREADY, server-fn.c:382), so its
            // pane-exited carries the status; until then the PTY is closed.
            // A pipe still writing its output destroys it once drained.
            if self.model.panes.get(&p).is_some_and(|x| x.status.is_some()) {
                if self.pane_destroy_ready(p) {
                    self.pane_exited(p);
                }
            } else if let Some(io) = self.model.panes.get_mut(&p).and_then(|x| x.io.take()) {
                io.deregister(self.poll.registry());
            }
        }
    }

    /// `input_dcs_dispatch` and `screen_write_rawstring`: the payloads of
    /// `DCS tmux; ... ST` that pane `p` wrote go to the terminals, as the
    /// pane's `allow-passthrough` says (0 off drops them, 1 on, 2 all).
    /// `tty_write` offers each to the clients in order
    /// (`screen_write_set_client_cb`, screen-write.c:131-173):
    /// - `all`: every client whose session has the pane's window, whatever
    ///   it is drawing (`TTY_CTX_INVISIBLE_PANES`);
    /// - `on`: the clients that show the window, unless they are in a full
    ///   redraw or frozen under a message (skipped); a pane with a redraw
    ///   pending ends the walk for every client after it (state -1).
    ///
    /// A pane in a mode has no `wp` on its screen-write context, so nothing
    /// is written.
    fn pane_passthrough(
        &mut self,
        p: PaneId,
        payloads: Vec<vtmux_vt::Passthrough>,
        redraw_pending: bool,
    ) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        let mode = self
            .model
            .number_option(TreeId::Pane(p), "allow-passthrough");
        if mode == 0 || payloads.is_empty() || !pane.modes.is_empty() {
            return;
        }
        let window = pane.window;
        let visible = self
            .model
            .windows
            .get(&window)
            .is_some_and(|w| w.is_visible(p));
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for payload in payloads {
            for &id in &ids {
                let c = &self.clients[&id];
                let Some(s) = c.attached else { continue };
                if c.control.is_some() || c.caps.is_none() {
                    continue;
                }
                if mode == 2 {
                    let has = self
                        .model
                        .sessions
                        .get(&s)
                        .is_some_and(|x| x.windows.values().any(|w| *w == window));
                    if !has {
                        continue;
                    }
                } else {
                    if c.status.redraw_window_pending() || c.status.is_frozen() {
                        continue;
                    }
                    if self.model.current_of(s).is_none_or(|(_, w, _)| w != window) || !visible {
                        continue;
                    }
                    if payload.redraw || redraw_pending {
                        break;
                    }
                }
                self.clients
                    .get_mut(&id)
                    .expect("client")
                    .passthrough
                    .extend_from_slice(&payload.data);
            }
        }
    }

    fn on_signals(&mut self) {
        let pending: Vec<i32> = self.signals.pending().collect();
        if !pending.is_empty() {
            self.non_pane_work += 1;
        }
        for sig in pending {
            match sig {
                SIGCHLD => self.reap_children(),
                // server_signal: SIGTERM/SIGINT exit (server.c:442-446).
                SIGTERM | SIGINT => self.begin_shutdown(),
                SIGUSR1 => self.recreate_socket(),
                // SIGUSR2 toggles the debug log when one was configured
                // (GitHub issue #9). With no log, it is caught and
                // ignored like server_signal, so tests that spam SIGUSR2
                // (`crates/vtmux/tests/upgrade.rs`) see no behaviour
                // change and no stray file is created.
                SIGUSR2 => self.toggle_debug_log(),
                _ => {}
            }
        }
    }

    /// SIGUSR1 (server.c:450-458): create the socket again, for one that
    /// was removed by accident, and serve on the new one. On failure the
    /// old listener stays. Not for a server that is exiting or has stopped
    /// listening: the path may be a fresh server's by now
    /// ([`Self::close_listener`]), and `bind_socket` unlinks it first.
    fn recreate_socket(&mut self) {
        if self.shutdown || self.listener.is_none() {
            return;
        }
        let Ok(std_listener) = sys::daemon::bind_socket(&self.socket, self.config.default_socket)
        else {
            return;
        };
        let mut fresh = UnixListener::from_std(std_listener);
        let Some(old) = self.listener.as_mut() else {
            return;
        };
        let _ = self.poll.registry().deregister(old);
        if self
            .poll
            .registry()
            .register(&mut fresh, LISTENER, Interest::READABLE)
            .is_ok()
        {
            self.listener = Some(fresh);
        }
    }

    /// SIGUSR2 (GitHub issue #9): toggle the configured debug log. With
    /// no log, this is a no-op.
    fn toggle_debug_log(&mut self) {
        if let Some(log) = self.debug_log.as_mut() {
            log.toggle();
        }
    }

    /// `server_child_signal`: reap every exited child, and continue every
    /// stopped one; a pane whose process is gone and whose PTY is drained
    /// is destroyed.
    fn reap_children(&mut self) {
        loop {
            match self.reap_one() {
                Some((raw, Reaped::Stopped(sig))) => self.child_stopped(raw, sig),
                Some((raw, Reaped::Ended(status))) => self.child_exited(raw, status),
                None => return,
            }
        }
    }

    /// `server_child_exited` (server.c:491-515): the job, popup or panes
    /// whose process `raw` was gets `status`. Every pane with that pid is
    /// credited (tmux's loop breaks per window only) but a dead one: the
    /// pid of a `remain-on-exit` pane's process, reaped already, may be
    /// another process's now. tmux would give that pane the other's
    /// status, and destroy it under `remain-on-exit failed` if it exited
    /// 0 (server-fn.c `server_destroy_pane`; D-069).
    fn child_exited(&mut self, raw: i32, status: crate::jobs::JobStatus) {
        if self.job_died(raw, status) || self.popup_died(raw, status) {
            return;
        }
        let found: Vec<PaneId> = self
            .model
            .panes
            .values_mut()
            .filter(|p| p.pid == raw && !p.exited)
            .map(|p| {
                p.exited = true;
                p.status = Some(status);
                p.id
            })
            .collect();
        for p in found {
            // server_child_exited: window_pane_wait_finish,
            // spawn_editor_finish.
            if let Some(mut pane) = self.model.panes.remove(&p) {
                self.pane_wait_finish(&mut pane);
                self.model.panes.insert(p, pane);
            }
            if let Some(pane) = self.model.panes.get_mut(&p) {
                let status = pane.status;
                if let Some(editor) = pane.editor.take() {
                    self.editor_finish(editor, status);
                }
            }
            // Drain what is left, then the read side reports the close
            // (EIO) and destroys the pane; a pipe still writing its output
            // does once it is drained.
            let flooding = self.backlog.contains(&p);
            self.pane_readable(p, flooding);
            self.program_status_change(p, crate::program_status::ProgramStatus::on_process_exit);
            if self.pane_destroy_ready(p) {
                self.pane_exited(p);
            }
        }
    }

    /// `server_child_stopped` (server.c:519-536) and the stopped case of
    /// `job_check_died` (job.c:368-373): a pane's or popup's process
    /// stopped by any signal but SIGTTIN and SIGTTOU is continued, its
    /// process group (a pane's process alone if that fails). A job's stays
    /// stopped, as in tmux: its `killpg` fails there, a job without a PTY
    /// leading no process group (job.c `job_run` forks without `setsid`).
    fn child_stopped(&self, raw: i32, sig: i32) {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        if sig == Signal::TTIN.as_raw() || sig == Signal::TTOU.as_raw() {
            return;
        }
        let Some(pid) = Pid::from_raw(raw) else {
            return;
        };
        if self.model.panes.values().any(|p| p.pid == raw)
            && kill_process_group(pid, Signal::CONT).is_err()
        {
            let _ = kill_process(pid, Signal::CONT);
        }
        if self.is_popup(raw) {
            let _ = kill_process_group(pid, Signal::CONT);
        }
    }

    /// One child reaped (`waitpid(WNOHANG|WUNTRACED)`), any but an
    /// upgrade's dry run while it runs: that one is the dry run's to reap,
    /// once it has killed the process group the child leads
    /// (`sys::upgrade::DryRun`), so it is left a zombie here and the dry
    /// run told it has ended.
    fn reap_one(&mut self) -> Option<(i32, Reaped)> {
        use rustix::process::{Pid, WaitOptions, wait, waitpid};
        let opts = WaitOptions::NOHANG | WaitOptions::UNTRACED;
        let Some(dry) = self.upgrade_dry_run_pid() else {
            return wait(opts).ok().flatten().map(Reaped::of);
        };
        if let Some((pid, sig)) = sys::upgrade::next_stopped() {
            return Some((pid, Reaped::Stopped(sig)));
        }
        loop {
            let pid = sys::upgrade::next_exited()?;
            if pid == dry {
                self.upgrade_dry_run_ended();
                if self.upgrade_dry_run_pid().is_some() {
                    // Not reaped after all: leave the rest to the next turn.
                    return None;
                }
                return wait(opts).ok().flatten().map(Reaped::of);
            }
            let pid = Pid::from_raw(pid)?;
            if let Ok(Some(reaped)) = waitpid(Some(pid), opts) {
                return Some(Reaped::of(reaped));
            }
        }
    }

    /// `check_window_name` (names.c:54-104): for windows with
    /// `automatic-rename` on whose active pane changed, at most every
    /// `NAME_INTERVAL`, the expanded `automatic-rename-format` becomes the
    /// name (`window_set_name(w, name, 1)`).
    fn check_window_names(&mut self) {
        let now = Instant::now();
        let candidates: Vec<(WindowId, PaneId)> = self
            .model
            .windows
            .iter()
            .filter_map(|(&w, window)| {
                let active = window.active();
                let pane = self.model.panes.get(&active)?;
                if !pane.changed || pane.last_rename.is_some_and(|t| now - t < NAME_INTERVAL) {
                    return None;
                }
                Some((w, active))
            })
            .collect();
        for (w, active) in candidates {
            if self
                .model
                .number_option(TreeId::Window(w), "automatic-rename")
                == 0
            {
                continue;
            }
            // format_window_name: FORMAT_WINDOW with no session or winlink.
            let found = crate::target::Found {
                window: Some(w),
                pane: Some(active),
                ..Default::default()
            };
            let template = self
                .model
                .options
                .get(TreeId::Window(w), "automatic-rename-format")
                .map(|e| e.value.to_text(e.def, None, false))
                .unwrap_or_default();
            let ctx = self.format_ctx(found, None);
            let name =
                crate::names::clean_untrusted(&vtmux_core::format::expand_str(&template, &ctx));
            if let Some(pane) = self.model.panes.get_mut(&active) {
                pane.changed = false;
                pane.last_rename = Some(now);
            }
            // window_set_name only on a change (names.c:94-99), which
            // fires window-renamed.
            if self.model.windows.get(&w).is_some_and(|x| x.name != name) {
                self.model.set_window_name(w, &name);
                // names.c:100.
                self.model.redraw(crate::model::Redraw::WindowStatus(w));
            }
        }
    }
}

/// A terminal's size as the server takes it (tty.c `tty_resize`,
/// 130-143): a dimension the terminal reports as 0 (a PTY nobody sized)
/// is 80 columns or 24 rows.
fn tty_size(cols: u32, rows: u32) -> (u32, u32) {
    (
        if cols == 0 { 80 } else { cols },
        if rows == 0 { 24 } else { rows },
    )
}

fn cmd_error_bytes(e: &CmdError) -> Vec<u8> {
    match e {
        CmdError::Edge(edge) => edge.to_bytes(),
        other => other.to_bytes(),
    }
}

/// Start the server on a socket the caller already bound
/// ([`sys::daemon::bind_socket`]) and run it until it exits.
#[must_use]
/// Run a server on `listener`; `starter` is the connection of the client
/// that started it, which is its first client ([`Server::adopt_starter`]).
pub fn run_server(
    listener: StdListener,
    socket: PathBuf,
    config: ServerConfig,
    starter: std::os::unix::net::UnixStream,
) -> i32 {
    match Server::new(listener, socket, config) {
        Ok(mut server) => match server.adopt_starter(starter).and_then(|()| server.run()) {
            Ok(()) => 0,
            Err(_) => 1,
        },
        Err(_) => 1,
    }
}

/// `sig2name` (tmux.c:327-338): `sys_signame[signo]` where libc has it
/// (`HAVE_SYS_SIGNAME`: the BSDs and macOS, lower-case names), else the
/// number (glibc and musl have no `sys_signame`).
pub(crate) fn sig_name(sig: i32) -> String {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // The BSD signal numbering, which these systems share for 1-31.
        const NAMES: [&str; 32] = [
            "Signal 0", "hup", "int", "quit", "ill", "trap", "abrt", "emt", "fpe", "kill", "bus",
            "segv", "sys", "pipe", "alrm", "term", "urg", "stop", "tstp", "cont", "chld", "ttin",
            "ttou", "io", "xcpu", "xfsz", "vtalrm", "prof", "winch", "info", "usr1", "usr2",
        ];
        if let Some(name) = usize::try_from(sig)
            .ok()
            .filter(|&i| i > 0)
            .and_then(|i| NAMES.get(i))
        {
            return (*name).to_owned();
        }
    }
    sig.to_string()
}

/// Whether a pane no client shows keeps its screen view: it had output
/// (`output_at`, since it was last shown or released) less than
/// [`HIDDEN_VIEW_IDLE`] before `now`.
fn hidden_view_kept(output_at: Option<Instant>, now: Instant) -> bool {
    output_at.is_some_and(|t| now.saturating_duration_since(t) < HIDDEN_VIEW_IDLE)
}

fn int(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// The title the last OSC 0 or 2 in passthrough bytes `raw` sets (ended
/// by BEL or ST), if any.
fn osc_title(raw: &[u8]) -> Option<String> {
    let mut found = None;
    let mut at = 0;
    while let Some(i) = raw[at..].windows(2).position(|w| w == b"\x1b]") {
        let start = at + i + 2;
        at = start;
        let body = &raw[start..];
        let Some(text) = body
            .strip_prefix(b"0;")
            .or_else(|| body.strip_prefix(b"2;"))
        else {
            continue;
        };
        let end = text
            .iter()
            .enumerate()
            .find(|&(j, &b)| b == 0x07 || (b == 0x1b && text.get(j + 1) == Some(&b'\\')))
            .map(|(j, _)| j);
        if let Some(end) = end {
            found = Some(String::from_utf8_lossy(&text[..end]).into_owned());
        }
    }
    found
}

/// The command error for a terminal that cannot be opened: tmux's client
/// refuses a terminal its terminfo lacks before it connects
/// (`tty_term_read_list`, client.c:325-331), with no prefix; the server
/// refuses one without `clear` or `cup` (`tty_term_create`) as `open
/// terminal failed` (cmd-attach-session.c:141, cmd-new-session.c:208).
fn open_error(e: &vtmux_core::term_features::OpenError) -> EdgeError {
    match e {
        vtmux_core::term_features::OpenError::Missing(_)
        | vtmux_core::term_features::OpenError::Hardcopy(_) => EdgeError::Message(e.to_string()),
        vtmux_core::term_features::OpenError::Lacks(_) => {
            EdgeError::OpenTerminalFailed(e.to_string())
        }
    }
}

/// What [`Server::reap_one`] found a child had done.
enum Reaped {
    /// Stopped by this signal.
    Stopped(i32),
    /// Exited or killed.
    Ended(crate::jobs::JobStatus),
}

impl Reaped {
    fn of((pid, status): (rustix::process::Pid, rustix::process::WaitStatus)) -> (i32, Self) {
        let what = match (
            status.stopping_signal(),
            status.terminating_signal(),
            status.exit_status(),
        ) {
            (Some(sig), _, _) => Self::Stopped(sig),
            (None, Some(sig), _) => Self::Ended(crate::jobs::JobStatus::Signaled(sig)),
            (None, None, code) => Self::Ended(crate::jobs::JobStatus::Exited(code.unwrap_or(0))),
        };
        (pid.as_raw_nonzero().get(), what)
    }
}

/// A client's window drawing of one turn ([`Server::window_drawing`]).
struct WindowDrawing {
    shared: Rc<crate::render::share::SharedDraw>,
    /// A row was composed again since the client last drew.
    composed: bool,
    /// The window cursor ([`crate::render::window::cursor_of`]).
    cursor: (Option<(u16, u16)>, bool),
}

#[cfg(test)]
mod tests {
    use super::Server;
    use crate::mode::prompt::tests::setup;
    use std::time::{Duration, Instant};
    use vtmux_core::options::TreeId;

    /// A script's lines are read [`super::CLIENT_READ_BUDGET`] a turn
    /// like any client's input: the lines past it wait for the next turns,
    /// and every line runs, in order, its output batched per read.
    #[test]
    fn a_control_clients_lines_run_in_order_across_budgeted_reads() {
        use super::snapshot::tests as st;
        use std::io::Write as _;
        use vtmux_core::protocol::{ClientMsg, ControlMode, ServerMsg, encode};
        let dir = st::temp_dir("ctl-budget");
        let mut server = st::server(&dir);
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        let attach = st::hello(
            &["attach-session", "-t", "s"],
            &dir,
            None,
            ControlMode::Control,
        );
        let (id, mut peer) = st::connect(&mut server, attach);
        st::messages(&mut server, id, &mut peer);
        // 1 KB frames of lines, three budgets' worth; what the socket does
        // not take yet (8 KB on macOS) goes once the server has read.
        let lines = 3 * super::CLIENT_READ_BUDGET / 16;
        let mut wire = Vec::new();
        for start in (0..lines).step_by(64) {
            let chunk = (start..lines.min(start + 64))
                .map(|i| format!("display -p x{i:05}\n"))
                .collect::<Vec<_>>()
                .concat();
            wire.extend(encode(&ClientMsg::Stdin(chunk.into_bytes())).unwrap());
        }
        let mut said = Vec::new();
        let mut read_with_more_left = false;
        for _ in 0..1000 {
            if !wire.is_empty()
                && let Ok(n) = peer.write(&wire)
            {
                wire.drain(..n);
            }
            server.client_readable(id);
            read_with_more_left |= server.client_backlog.contains(&id);
            server.client_backlog.clear();
            for m in st::messages(&mut server, id, &mut peer) {
                if let ServerMsg::Stdout(b) = m {
                    let text = String::from_utf8_lossy(&b).into_owned();
                    said.extend(
                        text.lines()
                            .filter(|l| l.starts_with('x'))
                            .map(str::to_owned),
                    );
                }
            }
            if wire.is_empty() && said.len() == lines {
                break;
            }
        }
        assert!(read_with_more_left, "a read stopped at the budget");
        let want: Vec<String> = (0..lines).map(|i| format!("x{i:05}")).collect();
        assert_eq!(said, want);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A popup's token is `POPUP_BASE + client id`: client IDs wrap before
    /// it would reach `CLIENT_BASE`, where the popup's PTY events would go
    /// to another client's socket; an ID a client still has is skipped.
    #[test]
    fn client_ids_wrap_inside_the_popup_token_range() {
        use super::{CLIENT_BASE, CLIENT_ID_SPAN};
        let (mut server, _, _, _, dir) = setup();
        let held = server.clients.len();
        server.next_client = CLIENT_ID_SPAN - 1;
        let mut peers = Vec::new();
        for _ in 0..3 {
            let (ours, peer) = mio::net::UnixStream::pair().unwrap();
            server.add_client(ours);
            peers.push(peer);
        }
        let ids: Vec<usize> = server.clients.keys().map(|c| c.0).collect();
        assert_eq!(ids.len(), held + 3, "no ID was reused: {ids:?}");
        assert!(
            ids.contains(&(CLIENT_ID_SPAN - 1)) && ids.contains(&0),
            "{ids:?}"
        );
        assert!(
            ids.iter()
                .all(|&i| crate::popup::POPUP_BASE + i < CLIENT_BASE)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// D33: what a Ghostty client is sent of panes' kitty graphics.
    mod graphics;

    /// A client typing a flood is read [`super::CLIENT_READ_BUDGET`] at a
    /// time: the rest waits on its socket and the client is read again on
    /// the next turn (a zero poll timeout), since mio, edge-triggered,
    /// would not report the socket again.
    #[test]
    fn a_flooding_client_is_read_a_budget_a_turn() {
        use super::super::server::snapshot::tests as st;
        use std::io::Write as _;
        use vtmux_core::protocol::{self, ClientMsg};
        let dir = st::temp_dir("client-budget");
        let mut server = st::server(&dir);
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "a", "cat", "-"],
        );
        let (term, mut peer) = st::attach(&mut server, &dir, "a", &[]);
        // Frames until the socket is full (8 KB on macOS), each 64 keys.
        let frame = protocol::encode(&ClientMsg::Input(vec![b'q'; 64])).unwrap();
        let mut sent = 0;
        while sent < 64 * 1024 {
            match peer.write(&frame) {
                Ok(n) if n == frame.len() => sent += n,
                Ok(n) => {
                    sent += n;
                    break;
                }
                Err(_) => break,
            }
        }
        let budget = super::CLIENT_READ_BUDGET;
        // More than one budget: at least two reads drain it (macOS's 8 KB
        // socket holds just under two budgets, 8176 bytes).
        assert!(sent > budget, "{sent}");
        let mut turns = 0;
        loop {
            server.client_readable(term);
            turns += 1;
            if !server.client_backlog.contains(&term) {
                break;
            }
            assert_eq!(server.own_timeout(), Some(std::time::Duration::ZERO));
            server.client_backlog.clear();
        }
        assert!(turns > sent / budget, "{sent} bytes in {turns} reads");
        drop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An ESC held past `escape-time` and an `x` waiting on the client's
    /// socket, which no poll event reported (kqueue after the server was
    /// stopped in it): the key timers read the socket first, so the keys
    /// are M-x, as tmux's read callback comes before its expired key timer.
    /// Before, the timer fired the ESC alone, then `x` came on the next
    /// turn.
    #[test]
    fn key_timers_read_what_waits_before_firing_an_escape() {
        use super::super::server::snapshot::tests as st;
        use vtmux_core::protocol::{self, ClientMsg};
        let dir = st::temp_dir("key-timers");
        let mut server = st::server(&dir);
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "a", "cat", "-"],
        );
        st::ok(&mut server, &dir, &["set", "-s", "escape-time", "10"]);
        st::ok(&mut server, &dir, &["set", "-g", "@log", ""]);
        for (key, says) in [("Escape", "ESC,"), ("x", "x,"), ("M-x", "MX,")] {
            st::ok(
                &mut server,
                &dir,
                &["bind", "-n", key, "set", "-ga", "@log", says],
            );
        }
        let (term, mut peer) = st::attach(&mut server, &dir, "a", &[]);
        server.on_client_input(term, b"\x1b").unwrap();
        let deadline = server.clients[&term].decoder.deadline().unwrap();
        std::io::Write::write_all(
            &mut peer,
            &protocol::encode(&ClientMsg::Input(b"x".to_vec())).unwrap(),
        )
        .unwrap();
        while std::time::Instant::now() <= deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        server.key_timers(std::time::Instant::now());
        server.cmdq_process();
        assert_eq!(
            st::run(&mut server, &dir, &["show", "-gv", "@log"]),
            "$ show -gv @log\nMX,\n--stderr--\n--exit Some(0)--\n"
        );
        drop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn passthrough_titles_are_found() {
        use super::osc_title;
        assert_eq!(
            osc_title(b"X\x1b]52;c;aGk=\x07\x1b]2;INNER\x07\x1b[31m"),
            Some("INNER".into())
        );
        assert_eq!(osc_title(b"\x1b]0;a\x1b\\\x1b]2;b\x1b\\"), Some("b".into()));
        assert_eq!(osc_title(b"\x1b]2;cut"), None);
        assert_eq!(osc_title(b"\x1b]1;icon\x07"), None);
        assert_eq!(osc_title(b"plain"), None);
    }

    /// A dead `remain-on-exit` pane keeps the pid of its process, which
    /// the OS may give a new pane's process: when that one exits, the live
    /// pane is credited, not the dead one that sorts first
    /// (server.c `server_child_exited` credits every pane with the pid).
    #[test]
    fn a_reused_pid_credits_the_live_pane_not_a_dead_one() {
        use crate::jobs::JobStatus;
        use vtmux_core::ids::PaneId;
        let (mut server, p, _, _, dir) = setup();
        let ok = crate::server::snapshot::tests::ok;
        ok(&mut server, &dir, &["set", "-g", "remain-on-exit", "on"]);
        ok(&mut server, &dir, &["splitw", "-d", "cat"]);
        let q = PaneId(p.0 + 1);
        let reused = server.model.panes[&q].pid;
        let dead = server.model.panes.get_mut(&p).unwrap();
        dead.exited = true;
        dead.status = Some(JobStatus::Exited(7));
        dead.pid = reused;
        server.child_exited(reused, JobStatus::Exited(0));
        let live = &server.model.panes[&q];
        assert!(live.exited);
        assert_eq!(live.status, Some(JobStatus::Exited(0)));
        assert_eq!(server.model.panes[&p].status, Some(JobStatus::Exited(7)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two `wait-for -E -v` waiters on one event, the first one's socket
    /// closed before the event fires: printing its payload fails while the
    /// waiters are woken (`flush_client`), and the client is lost at the
    /// next turn. The second still gets the payload and its exit, and
    /// nothing of the first is left queued.
    #[test]
    fn an_event_waiter_dropped_while_woken_leaves_the_others_alone() {
        use crate::server::snapshot::tests::{connect, hello, messages, ok};
        use vtmux_core::protocol::{ControlMode, ServerMsg};
        let (mut server, _, _, _, dir) = setup();
        let wait = ["wait-for", "-E", "-v", "session-renamed"];
        let (gone, peer) = connect(&mut server, hello(&wait, &dir, None, ControlMode::None));
        drop(peer);
        let (stays, mut peer) = connect(&mut server, hello(&wait, &dir, None, ControlMode::None));
        ok(&mut server, &dir, &["rename-session", "b"]);
        for (c, code) in std::mem::take(&mut server.pending_exits) {
            server.finish_client(c, code);
        }
        let got = messages(&mut server, stays, &mut peer);
        let out: Vec<u8> = got
            .iter()
            .filter_map(|m| match m {
                ServerMsg::Stdout(b) => Some(b.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            String::from_utf8_lossy(&out).contains("new_name=b\n"),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|m| matches!(m, ServerMsg::Exit { code: 0, .. })),
            "{got:?}"
        );
        server.exit_timers(std::time::Instant::now());
        assert!(!server.clients.contains_key(&gone));
        assert_eq!(server.cmdq_batches_of(gone), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A terminal client gone before `attach-session` has written to it
    /// (its peer cut the connection as `Ready` came: a SIGTERM then, on a
    /// loaded host) is still the attached client the command made: lost at
    /// the next turn, it fires client-detached (server-client.c
    /// `server_client_lost`; tmux finds a peer's error only in its event
    /// loop, proc.c `proc_event_cb`). Before, the failed write dropped it
    /// inside the attach, before it counted as attached, and no
    /// client-detached fired.
    #[test]
    fn a_client_gone_during_its_attach_is_lost_as_attached() {
        use crate::server::snapshot::tests::{hello, ok, run, server, temp_dir};
        use vtmux_core::protocol::{ControlMode, TtyInfo};
        let dir = temp_dir("gone");
        let mut server = server(&dir);
        ok(&mut server, &dir, &["new-session", "-d", "-s", "s"]);
        ok(
            &mut server,
            &dir,
            &["set-hook", "-g", "client-detached", "set -g @gone yes"],
        );
        let (ours, peer) = mio::net::UnixStream::pair().unwrap();
        drop(peer);
        let id = super::ClientId(server.next_client);
        server.next_client += 1;
        server.clients.insert(id, super::Client::new(ours, 0));
        let tty = TtyInfo {
            name: "/dev/vtmux-test-tty".into(),
            term: "xterm-256color".into(),
            cols: 80,
            rows: 24,
            features: Vec::new(),
        };
        server.on_hello(
            id,
            hello(
                &["attach-session", "-t", "s"],
                &dir,
                Some(tty),
                ControlMode::None,
            ),
        );
        assert!(
            server
                .clients
                .get(&id)
                .is_some_and(|c| !c.dead && c.was_attached),
            "dropped inside the attach"
        );
        server.exit_timers(std::time::Instant::now());
        server.cmdq_process();
        assert!(server.clients.get(&id).is_none_or(|c| c.dead));
        assert_eq!(
            run(&mut server, &dir, &["show", "-gv", "@gone"]),
            "$ show -gv @gone\nyes\n--stderr--\n--exit Some(0)--\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `#{client_uid}` and `#{client_user}` are the connecting process's
    /// uid and its passwd name (format.c `format_cb_client_uid`,
    /// `format_cb_client_user`: `proc_get_peer_uid(c->peer)`), nothing when
    /// unknown; so `list-clients` names a client of another user
    /// (cmd-list-clients.c `LIST_CLIENTS_TEMPLATE`). A second user can't connect on CI, so the peer's ids
    /// are set by hand.
    #[test]
    fn client_uid_and_user_are_the_peers() {
        use crate::server::snapshot::tests::run;
        let (mut server, _, s, _, dir) = setup();
        let (id, _peer) = attach_test_client(&mut server, s, &dir);
        let probe = |server: &super::Server| {
            let found = crate::target::Found::from_session(&server.model, s);
            let ctx = server.format_ctx(found, Some(id));
            vtmux_core::format::expand_str("#{client_uid}:#{client_user}", &ctx)
        };
        let own = rustix::process::getuid().as_raw();
        let name = crate::sys::user::current_user().unwrap().name;
        assert_eq!(probe(&server), format!("{own}:{name}"));
        let listed = |server: &mut super::Server| {
            let out = run(server, &dir, &["list-clients"]);
            // The first line echoes the command.
            out.lines().nth(1).unwrap().to_owned()
        };
        let mine = listed(&mut server);
        assert!(mine.starts_with("/dev/null: a [40x10 "), "{mine}");
        assert!(!mine.contains("[user "), "{mine}");

        let set_peer = |server: &mut super::Server, uid| {
            server.clients.get_mut(&id).unwrap().peer = uid;
        };
        if own != 0 {
            set_peer(&mut server, Some((0, 0)));
            assert_eq!(probe(&server), "0:root");
            assert!(listed(&mut server).contains(" [user root] "));
        }
        let nobody = 3_999_999_999;
        assert!(crate::sys::user::user_by_uid(nobody).is_none());
        set_peer(&mut server, Some((nobody, nobody)));
        assert_eq!(probe(&server), format!("{nobody}:"));
        // The template's `#{?client_user,#{client_user},#{client_uid},}`
        // is two conditions and no else: an unnamed uid shows nothing
        // (the reference prints `[user ]` too).
        assert!(listed(&mut server).contains(" [user ] "));
        set_peer(&mut server, None);
        assert_eq!(probe(&server), ":");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A client of another protocol version (`Speaks::Frozen`) is sent the
    /// frozen frames and nothing else (protocol module docs).
    #[test]
    fn a_frozen_client_is_sent_frozen_frames_only() {
        use vtmux_core::protocol::{ServerMsg, Speaks};
        let (mut server, _, _, _, dir) = setup();
        let (ours, mut peer) = mio::net::UnixStream::pair().unwrap();
        let id = super::ClientId(server.next_client);
        server.next_client += 1;
        let mut client = super::Client::new(ours, 0);
        client.speaks = Speaks::Frozen;
        server.clients.insert(id, client);
        let sent = [
            ServerMsg::Ready,
            ServerMsg::Frame(b"frame".to_vec()),
            ServerMsg::Stdout(b"out".to_vec()),
            ServerMsg::WriteClose,
            ServerMsg::Suspend,
            ServerMsg::Flags { wait_exit: true },
            ServerMsg::Stderr(b"err".to_vec()),
        ];
        for m in &sent {
            server.send(id, m);
        }
        let got = crate::server::snapshot::tests::messages(&mut server, id, &mut peer);
        let frozen: Vec<ServerMsg> = sent.into_iter().filter(ServerMsg::is_frozen).collect();
        assert_eq!(got, frozen);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An `UpgradeRequest` would run a binary as the server's owner, so a
    /// peer the access list denies or makes read-only is refused
    /// (server-acl.c `server_acl_check`, as `server_accept` does for any
    /// client); a writer with a relative binary is refused too, and one
    /// that can't run gets why.
    #[test]
    fn an_upgrade_request_needs_write_access_and_an_absolute_binary() {
        use crate::acl::Subject;
        use std::io::Read as _;
        use vtmux_core::protocol::{ClientMsg, ServerMsg, decode};
        let (mut server, _, _, _, dir) = setup();
        let uid = rustix::process::getuid().as_raw();
        let answer = |server: &mut super::Server, binary: &str| {
            let (ours, mut peer) = mio::net::UnixStream::pair().unwrap();
            let id = super::ClientId(server.next_client);
            server.next_client += 1;
            server.clients.insert(id, super::Client::new(ours, 0));
            let binary = std::path::PathBuf::from(binary);
            server.on_message(id, ClientMsg::UpgradeRequest { binary });
            let mut wire = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = peer.read(&mut buf) {
                wire.extend_from_slice(&buf[..n]);
            }
            match decode::<ServerMsg>(&wire).unwrap() {
                (ServerMsg::UpgradeResult { ok: false, message }, n) if n == wire.len() => message,
                other => panic!("{other:?}"),
            }
        };
        let missing = dir.join("missing");
        let missing = missing.to_str().unwrap();
        assert_eq!(
            answer(&mut server, missing),
            format!("{missing}: No such file or directory")
        );
        assert_eq!(
            answer(&mut server, "vtmux"),
            "binary must be an absolute path"
        );
        server.acl.set_read_only(Subject::User(uid), true);
        assert_eq!(answer(&mut server, missing), "access denied");
        server.acl.deny(Subject::User(uid));
        assert_eq!(answer(&mut server, missing), "access denied");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What a pane's output sets off, in tmux's order (input.c
    /// `input_parse_buffer`): `pane-activity` first and once a loop turn,
    /// then each title, BEL and OSC 133 event as the bytes come, the
    /// command events with tmux's payload; the OSC 133 state follows.
    #[test]
    fn pane_output_fires_its_events_in_order() {
        use crate::events::{Queued, Value};
        let (mut server, p, s, _, dir) = setup();
        crate::server::snapshot::tests::ok(
            &mut server,
            &dir,
            &["set-hook", "-g", "pane-activity", "set -g @a 1"],
        );
        server.model.events.clear();
        server.render_and_exit();
        server.pane_input(
            p,
            b"\x1b]2;t\x07\x1b]133;A\x07$ \x1b]133;C\x07\x07\x07\x1b]133;D;3\x07",
            false,
        );
        server.pane_input(p, b"\x1b]133;C\x1b\\", false);
        let events: Vec<_> = std::mem::take(&mut server.model.events)
            .into_iter()
            .filter_map(|q| match q {
                Queued::Event(ev) => Some(ev),
                _ => None,
            })
            .collect();
        let names: Vec<&str> = events.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "pane-activity",
                "pane-title-changed",
                "pane-shell-prompt",
                "pane-command-started",
                "pane-bell",
                "pane-bell",
                "pane-command-finished",
                "pane-command-started",
            ]
        );
        let finished = &events[6];
        assert_eq!(finished.items.get("command_status"), Some(&Value::Int(3)));
        assert_eq!(finished.get_pane("pane"), Some(p));
        assert_eq!(finished.get_session("session").map(|x| x.0), Some(s));
        assert_eq!(finished.items.get("window_index"), Some(&Value::Int(0)));
        for key in ["command_start_time", "command_end_time", "command_duration"] {
            assert!(finished.items.contains_key(key), "{key}");
        }
        let started = &events[7];
        assert!(!started.items.contains_key("command_status"));
        assert!(!started.items.contains_key("command_end_time"));
        assert!(started.items.contains_key("command_duration"));
        let pane = &server.model.panes[&p];
        assert_eq!(pane.output_generation, 2);
        let c = pane.shell_commands;
        assert!(c.running && c.status.is_none() && c.ended.is_none());
        assert!(c.last_prompt.is_some() && c.started.is_some());
        // The next loop turn's output fires pane-activity again.
        server.render_and_exit();
        server.pane_input(p, b"x", false);
        assert!(
            server
                .model
                .events
                .iter()
                .any(|q| matches!(q, Queued::Event(ev) if ev.name == "pane-activity"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A read with a flood of BELs and titles fires `pane-bell` and
    /// `pane-title-changed` for every one, as tmux does while it parses
    /// (input.c `input_c0_dispatch`, `input_exit_osc`): none is dropped
    /// however many one read holds.
    #[test]
    fn a_flooding_read_fires_every_bell_and_title() {
        use crate::events::Queued;
        let (mut server, p, _, _, dir) = setup();
        server.model.events.clear();
        server.render_and_exit();
        server.pane_input(p, &b"\x1b]2;t\x07x\x07".repeat(8000), false);
        let count = |name: &str| {
            server
                .model
                .events
                .iter()
                .filter(|q| matches!(q, Queued::Event(ev) if ev.name == name))
                .count()
        };
        assert_eq!(
            (count("pane-bell"), count("pane-title-changed")),
            (8000, 8000)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A `pane-activity` nothing would run commands for is only counted
    /// (`options_hook_fired`), without an event; a hook command makes it
    /// an event again.
    #[test]
    fn pane_activity_with_no_hook_commands_is_only_counted() {
        use crate::events::Queued;
        use vtmux_core::options::TreeId;
        let (mut server, p, _, _, dir) = setup();
        let activity = |server: &Server| {
            server
                .model
                .events
                .iter()
                .filter(|q| matches!(q, Queued::Event(ev) if ev.name == "pane-activity"))
                .count()
        };
        server.model.events.clear();
        server.render_and_exit();
        server.pane_input(p, b"x", false);
        assert_eq!(activity(&server), 0);
        let fires = |server: &Server| {
            server
                .model
                .options
                .hook_fire_stats(TreeId::GlobalWindow, "pane-activity")
                .0
        };
        assert_eq!(fires(&server), 1);
        server.render_and_exit();
        server.pane_input(p, b"x", false);
        assert_eq!((activity(&server), fires(&server)), (0, 2));
        crate::server::snapshot::tests::ok(
            &mut server,
            &dir,
            &["set-hook", "-g", "pane-activity", "set -g @a 1"],
        );
        server.render_and_exit();
        server.model.events.clear();
        server.pane_input(p, b"x", false);
        assert_eq!(activity(&server), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Only a change a flood did not make lifts the pacing: a pane that
    /// started a burst (not in the backlog when read) or one to redraw
    /// whole, in the window shown; flood output alone does not.
    #[test]
    fn only_non_flood_changes_lift_the_pacing() {
        let (mut server, p, s, _, dir) = setup();
        let w = server.model.current_of(s).unwrap().1;
        server.model.redraw_panes.clear();
        server.backlog.insert(p);
        assert!(!server.unpaced_change_in(w), "a flood alone is paced");
        server.burst_started.insert(p);
        assert!(server.unpaced_change_in(w), "a burst (a key's echo)");
        server.burst_started.clear();
        server.model.redraw_panes.insert(p);
        assert!(server.unpaced_change_in(w), "a whole-pane redraw");
        server.model.redraw_panes.clear();
        let other = vtmux_core::ids::WindowId(w.0 + 1);
        server.burst_started.insert(p);
        assert!(!server.unpaced_change_in(other), "another window's pane");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// High-rate non-interactive PTY output coalesces redraws to
    /// `FRAME_INTERVAL` and schedules `compositor.due()` so the final frame
    /// flushes once the interval elapses.
    #[test]
    fn high_rate_pty_output_coalesces_and_flushes_via_timer() {
        use vtmux_core::protocol::ServerMsg;

        let (mut server, p, s, dir) = share_server("pace-coalesce");
        let (cid, mut peer) = attach_test_client(&mut server, s, &dir);
        let drain_frames = |server: &mut super::Server, peer: &mut mio::net::UnixStream| {
            let msgs = crate::server::snapshot::tests::messages(server, cid, peer);
            // Acknowledge any sent frames so queued bytes return to 0.
            server.clients.get_mut(&cid).unwrap().unacked.bytes = 0;
            msgs.into_iter()
                .filter_map(|m| match m {
                    ServerMsg::Frame(b) => Some(b),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // Drain startup messages, then send and acknowledge the initial attach frame.
        let _ = drain_frames(&mut server, &mut peer);
        server.render_and_exit();
        assert_eq!(
            drain_frames(&mut server, &mut peer).len(),
            1,
            "initial attach frame"
        );

        // Multiple rapid non-typed PTY writes within FRAME_INTERVAL coalesce:
        // the compositor defers them and arms `due()` so the timer wakes the loop.
        for i in 0..10 {
            let line = format!("line-{i}\r\n");
            server.pane_input(p, line.as_bytes(), false);
            server.render_and_exit();
        }
        let deferred = drain_frames(&mut server, &mut peer);
        assert!(
            deferred.is_empty(),
            "rapid non-typed PTY output within FRAME_INTERVAL should coalesce, got {} frame(s)",
            deferred.len()
        );
        assert!(
            server.clients[&cid].compositor.due().is_some(),
            "deferred frame must arm compositor.due() for timer flush"
        );
        assert!(
            server.timers_timeout().is_some(),
            "deferred frame must appear in timers_timeout()"
        );

        // Once FRAME_INTERVAL elapses, the timer fires and flushes the final frame.
        std::thread::sleep(crate::render::FRAME_INTERVAL + std::time::Duration::from_millis(2));
        assert!(
            server.timers_due(),
            "timer should be due after FRAME_INTERVAL"
        );
        server.render_and_exit();
        let flushed = drain_frames(&mut server, &mut peer);
        assert_eq!(
            flushed.len(),
            1,
            "final coalesced frame must flush on timer"
        );
        assert!(
            String::from_utf8_lossy(&flushed[0]).contains("line-9"),
            "flushed frame must contain the final output"
        );
        assert_eq!(server.clients[&cid].compositor.due(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Output arriving in a pane that recently received input (echo) and
    /// command/status redraws bypass `FRAME_INTERVAL` pacing immediately.
    #[test]
    fn typed_pane_echo_and_status_redraw_bypass_pacing() {
        use vtmux_core::protocol::ServerMsg;

        let (mut server, p, s, dir) = share_server("pace-echo");
        let (cid, mut peer) = attach_test_client(&mut server, s, &dir);
        let drain_frames = |server: &mut super::Server, peer: &mut mio::net::UnixStream| {
            let msgs = crate::server::snapshot::tests::messages(server, cid, peer);
            server.clients.get_mut(&cid).unwrap().unacked.bytes = 0;
            msgs.into_iter()
                .filter_map(|m| match m {
                    ServerMsg::Frame(b) => Some(b),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let _ = drain_frames(&mut server, &mut peer);
        server.render_and_exit();
        assert_eq!(
            drain_frames(&mut server, &mut peer).len(),
            1,
            "initial attach frame"
        );

        // Simulate recent keyboard input to pane `p`: echo must render immediately.
        server.model.panes.get_mut(&p).unwrap().last_input_at = Some(std::time::Instant::now());
        server.pane_input(p, b"echo-char", false);
        server.render_and_exit();
        let echo_frames = drain_frames(&mut server, &mut peer);
        assert_eq!(
            echo_frames.len(),
            1,
            "typed-in pane echo must bypass pacing"
        );
        assert!(
            String::from_utf8_lossy(&echo_frames[0]).contains("echo-char"),
            "echo frame must contain typed output"
        );

        // Expire the echo window, defer a non-typed burst, then trigger a
        // status/command redraw: the status redraw must bypass pacing at once.
        server.model.panes.get_mut(&p).unwrap().last_input_at = None;
        server.pane_input(p, b"stream-1", false);
        server.render_and_exit();
        assert_eq!(
            drain_frames(&mut server, &mut peer).len(),
            0,
            "non-typed stream within FRAME_INTERVAL should defer"
        );

        server
            .clients
            .get_mut(&cid)
            .unwrap()
            .status
            .request_window_redraw();
        server.render_and_exit();
        let cmd_frames = drain_frames(&mut server, &mut peer);
        assert_eq!(
            cmd_frames.len(),
            1,
            "command/window redraw must bypass pacing"
        );
        assert!(
            String::from_utf8_lossy(&cmd_frames[0]).contains("stream-1"),
            "command redraw frame must include pending pane output"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A hidden pane keeps its view for `HIDDEN_VIEW_IDLE` after its last
    /// output, not a moment longer; with no output, not at all.
    #[test]
    fn hidden_view_kept_until_idle() {
        use super::{HIDDEN_VIEW_IDLE, hidden_view_kept};
        let t = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        assert!(!hidden_view_kept(None, t), "no output since shown");
        assert!(hidden_view_kept(Some(t), t));
        assert!(hidden_view_kept(
            Some(t),
            t + HIDDEN_VIEW_IDLE.saturating_sub(ms(1))
        ));
        assert!(!hidden_view_kept(Some(t), t + HIDDEN_VIEW_IDLE));
        assert!(hidden_view_kept(Some(t + ms(5)), t), "output after now");
    }

    /// A pane no client shows (no client is attached here) drops its
    /// screen view at the end of a turn with no output since it was last
    /// shown. Synchronized updates of a hidden pane do not read its screen,
    /// while a view that has been read is kept while output flows and
    /// released once the output stops.
    #[test]
    fn hidden_pane_keeps_its_view_while_output_flows() {
        let (mut server, p, _, _, dir) = setup();
        let held = |server: &super::Server| server.model.panes[&p].term.holds_screen();
        let _ = server.model.panes[&p].term.screen();
        server.release_hidden_screens(std::time::Instant::now());
        assert!(!held(&server), "idle and hidden: released");
        assert_eq!(server.hidden_view_deadline(), None);

        server.pane_input(p, b"\x1b[?2026hone\x1b[?2026l", false);
        assert!(!held(&server), "an update of a hidden pane reads nothing");
        let _ = server.model.panes[&p].term.screen();
        let out = server.model.panes[&p].output_at.unwrap();
        server.release_hidden_screens(out);
        assert!(held(&server), "output flows: kept");
        let due = out + super::HIDDEN_VIEW_IDLE;
        assert_eq!(server.hidden_view_deadline(), Some(due));

        server.release_hidden_screens(due);
        assert!(!held(&server), "idle for HIDDEN_VIEW_IDLE: released");
        assert_eq!(server.hidden_view_deadline(), None, "no more wakeups");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The frame bytes the server wrote to the client end `peer` since the
    /// last call; every frame is acked, so the client never blocks.
    fn frames(
        server: &mut super::Server,
        id: super::ClientId,
        peer: &mut mio::net::UnixStream,
    ) -> Vec<u8> {
        use std::io::Read as _;
        use vtmux_core::protocol::{ServerMsg, decode};
        let mut wire = Vec::new();
        let mut buf = vec![0u8; 65536];
        while let Ok(n @ 1..) = peer.read(&mut buf) {
            wire.extend_from_slice(&buf[..n]);
        }
        let mut out = Vec::new();
        let mut at = 0;
        while at < wire.len() {
            let (msg, len) = decode::<ServerMsg>(&wire[at..]).unwrap();
            if let ServerMsg::Frame(b) = msg {
                out.extend(b);
            }
            at += len;
        }
        server.clients.get_mut(&id).unwrap().unacked.ack(u64::MAX);
        out
    }

    /// The characters a frame draws, without its control sequences.
    fn queue_input_commands(server: &mut super::Server, id: super::ClientId, commands: &str) {
        let calls = vtmux_core::cmd::parse_string(commands, &mut vtmux_core::cmd::NoEnv).unwrap();
        server.client_append(Some(id), calls.calls);
        server.cmdq_process();
    }

    #[test]
    fn queued_input_reaches_prompt_after_run_shell() {
        for (command, input) in [
            ("command-prompt", &b"abc\r"[..]),
            ("confirm-before", &b"y"[..]),
        ] {
            let (mut server, _, s, _, dir) = setup();
            let (id, _peer) = attach_test_client(&mut server, s, &dir);
            queue_input_commands(
                &mut server,
                id,
                &format!("run-shell -d 1; {command} 'set -g @chosen yes'"),
            );
            server.on_client_input(id, input).unwrap();
            assert!(server.clients[&id].status.prompt().is_none());
            server.jobs_timers(Instant::now() + Duration::from_secs(2));
            server.cmdq_process();
            assert!(
                server.clients[&id].status.prompt().is_none(),
                "{command} is still waiting"
            );
            assert!(
                server
                    .model
                    .options
                    .get(TreeId::Session(s), "@chosen")
                    .is_some()
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn queued_input_reaches_menu_after_run_shell() {
        for (flags, input) in [("", &b"y"[..]), ("-M", &b"\x1b[<0;2;2M\x1b[<0;2;2m"[..])] {
            let (mut server, _, s, _, dir) = setup();
            let (id, _peer) = attach_test_client(&mut server, s, &dir);
            let (_, w, _) = server.model.current_of(s).unwrap();
            queue_input_commands(
                &mut server,
                id,
                &format!(
                    "run-shell -d 1; display-menu {flags} -x 0 -y 3 'Choose me' y 'set -g @chosen yes'"
                ),
            );
            assert!(server.window_menu(w).is_none());
            server.on_client_input(id, input).unwrap();
            server.jobs_timers(Instant::now() + Duration::from_secs(2));
            server.cmdq_process();
            assert!(
                server.window_menu(w).is_none(),
                "the queued input did not select the item ({flags})"
            );
            assert!(
                server
                    .model
                    .options
                    .get(TreeId::Session(s), "@chosen")
                    .is_some()
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn same_batch_input_stops_after_lock_or_suspend() {
        for command in ["lock-client", "suspend-client"] {
            for delay in ["", "run-shell -d 1; "] {
                let (mut server, _, s, _, dir) = setup();
                let (id, _peer) = attach_test_client(&mut server, s, &dir);
                queue_input_commands(
                    &mut server,
                    id,
                    &format!(
                        "bind -n x {{ {delay}{command} }}; bind -n z {{ set -g @leaked yes }}"
                    ),
                );
                server.on_client_input(id, b"xz").unwrap();
                server.jobs_timers(Instant::now() + Duration::from_secs(2));
                server.cmdq_process();
                assert!(server.clients[&id].suspended, "{command}");
                assert!(
                    server
                        .model
                        .options
                        .get(TreeId::Session(s), "@leaked")
                        .is_none(),
                    "{delay}{command} let another key through"
                );
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    fn drawn_text(frame: &str) -> String {
        let mut text = String::new();
        let mut chars = frame.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                chars.next();
                chars.find(|c| ('@'..='~').contains(c));
            } else {
                text.push(c);
            }
        }
        text
    }

    /// D26: with a pane blend on, the plain-frame skip still sends nothing
    /// for a turn with no change, and a focus change (two panes' roles
    /// swapped) is not skipped; the colours' arrival recomposes.
    #[test]
    fn pane_blend_keeps_the_frame_skip() {
        use vtmux_core::options::{TreeId, Value};
        let (mut server, p, s, _, dir) = setup();
        server.reset_mode(p);
        server
            .model
            .options
            .set_table_value(TreeId::GlobalSession, "status", Value::Choice(0));
        let run = |server: &mut super::Server, words: &[&str]| {
            let argv: Vec<Vec<u8>> = words.iter().map(|w| w.as_bytes().to_vec()).collect();
            let calls = vtmux_core::cmd::parse_argv_bytes(&argv).unwrap();
            let item = crate::commands::Item::new(None, dir.clone());
            let end = crate::cmdq::End::Quiet;
            server.cmdq_append(None, crate::cmdq::NewBatch::new(item, calls, end));
            server.cmdq_process();
        };
        run(
            &mut server,
            &[
                "set",
                "-g",
                "vtmux-pane-inactive-blend",
                "fg=bg/50,bg=#400000/50",
            ],
        );
        let (id, mut peer) = attach_test_client(&mut server, s, &dir);
        for _ in 0..3 {
            server.render_clients();
            frames(&mut server, id, &mut peer);
        }
        let (_, w, _) = server.model.current_of(s).unwrap();
        run(&mut server, &["split-window", "-h", "-t", "a", "cat"]);
        let q = *server.model.windows[&w]
            .panes
            .panes
            .iter()
            .find(|&&x| x != p)
            .unwrap();
        server.render_clients();
        let plain = frames(&mut server, id, &mut peer);
        assert!(!plain.is_empty(), "the split draws");
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"", "settled");
        // The colours arrive: the inactive pane is recomposed, blended.
        server
            .on_client_input(id, b"\x1b]10;#ffffff\x07\x1b]11;#000000\x07")
            .unwrap();
        server.render_clients();
        let blended = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert_eq!(server.model.windows[&w].panes.panes.len(), 2);
        assert!(blended.contains("48;2;32;0;0m"), "blended: {blended:?}");
        let skipped = |server: &super::Server| server.clients[&id].window_cache.skipped.get();
        let before = skipped(&server);
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"");
        assert_eq!(skipped(&server), before + 1, "a repeat is still skipped");
        let other = if server.model.windows[&w].active() == p {
            q
        } else {
            p
        };
        assert!(server.model.set_active(w, other));
        server.render_clients();
        let swapped = frames(&mut server, id, &mut peer);
        assert!(!swapped.is_empty(), "a focus change is not skipped");
        assert_eq!(skipped(&server), before + 1);
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"", "nothing after it");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// D-033: the replies to the OSC 4 queries vtmux sends at attach for
    /// the pane blend are kept but answer no pane's OSC 4 request
    /// (`input_request_reply` would answer or drop it); the terminal's
    /// next reply for that entry answers the pane.
    #[test]
    fn blend_palette_replies_leave_a_pane_request_alone() {
        let (mut server, p, s, _, dir) = setup();
        let (id, _peer) = attach_test_client(&mut server, s, &dir);
        server.pane_answers(
            p,
            vec![vtmux_vt::Reply::Palette {
                index: 3,
                end: vtmux_vt::OscEnd::Bel,
            }],
        );
        let out = |server: &super::Server| server.model.panes[&p].requests.deadline();
        assert!(out(&server).is_some(), "the pane's request went out");
        let mut ours = Vec::new();
        for i in 0..16 {
            ours.extend_from_slice(
                format!("\x1b]4;{i};rgb:0{i:x}0{i:x}/0000/0000\x1b\\").as_bytes(),
            );
        }
        server.on_client_input(id, &ours).unwrap();
        assert!(out(&server).is_some(), "still waiting for its own reply");
        assert_eq!(
            server.clients[&id].reported.palette[15],
            Some((0x0f, 0, 0)),
            "kept for the blend"
        );
        server
            .on_client_input(id, b"\x1b]4;3;rgb:0303/0000/0000\x1b\\")
            .unwrap();
        assert_eq!(out(&server), None, "answered");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The per-client counts of requests out stay what the panes' queues
    /// hold, and the decoders' `requests_out` with them, over every way a
    /// request leaves: answered, dropped by a later reply, timed out, a
    /// respawn, its pane killed, its client gone.
    #[test]
    fn request_counts_follow_every_way_a_request_leaves() {
        use crate::server::snapshot::tests::ok;
        use vtmux_vt::{OscEnd, Reply};
        let (mut server, p, s, dir) = share_server("reqs");
        let (id, _peer) = attach_test_client(&mut server, s, &dir);
        // The replies to vtmux's own palette queries at attach.
        let mut ours = Vec::new();
        for i in 0..16 {
            ours.extend_from_slice(format!("\x1b]4;{i};rgb:0000/0000/0000\x1b\\").as_bytes());
        }
        server.on_client_input(id, &ours).unwrap();
        let ask = |server: &mut super::Server, p, index| {
            server.pane_answers(
                p,
                vec![Reply::Palette {
                    index,
                    end: OscEnd::Bel,
                }],
            );
        };
        let check = |server: &super::Server, n: usize, what: &str| {
            let count = server.client_requests.get(&id).copied().unwrap_or(0);
            assert_eq!(count, n, "{what}");
            if let Some(c) = server.clients.get(&id) {
                assert_eq!(c.decoder.requests_out, n > 0, "{what}");
            }
            assert!(server.requests_out_exact(), "{what}");
        };
        check(&server, 0, "none yet");
        ask(&mut server, p, 3);
        server.pane_answers(p, vec![Reply::Bytes(b"behind".to_vec())]);
        ask(&mut server, p, 5);
        check(&server, 2, "two out, a reply queued between");
        server
            .on_client_input(id, b"\x1b]4;5;rgb:0505/0000/0000\x1b\\")
            .unwrap();
        check(&server, 0, "5 answered, 3 dropped before it");

        ask(&mut server, p, 3);
        check(&server, 1, "out again");
        server.request_timers(Instant::now() + crate::term_queries::REQUEST_TIMEOUT * 2);
        check(&server, 0, "timed out");

        ask(&mut server, p, 3);
        check(&server, 1, "out before the respawn");
        let target = format!("%{}", p.0);
        ok(
            &mut server,
            &dir,
            &["respawn-pane", "-k", "-t", &target, "cat", "-"],
        );
        check(&server, 0, "respawned");

        ok(
            &mut server,
            &dir,
            &["split-window", "-d", "-t", &target, "cat", "-"],
        );
        let w = server.model.panes[&p].window;
        let q = *server.model.windows[&w]
            .panes
            .panes
            .iter()
            .find(|x| **x != p)
            .unwrap();
        ask(&mut server, q, 1);
        ask(&mut server, p, 2);
        check(&server, 2, "one in each pane");
        ok(
            &mut server,
            &dir,
            &["kill-pane", "-t", &format!("%{}", q.0)],
        );
        check(&server, 1, "q's went with it");

        ask(&mut server, p, 4);
        check(&server, 2, "two in p");
        server.drop_client(id);
        assert!(
            server.client_requests.is_empty(),
            "the client's went with it"
        );
        assert!(server.requests_out_exact());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// With `focus-events` on, a command's focus update over every window
    /// runs the D34 focus scan once, not once per window and pane; a direct
    /// window or pane focus update still runs it.
    #[test]
    fn the_focus_scan_runs_once_per_focus_update_over_every_window() {
        use crate::server::snapshot::tests::ok;
        let (mut server, p, s, dir) = share_server("fscan");
        let (id, _peer) = attach_test_client(&mut server, s, &dir);
        server.clients.get_mut(&id).unwrap().focused = true;
        ok(&mut server, &dir, &["set", "-s", "focus-events", "on"]);
        for _ in 0..3 {
            ok(&mut server, &dir, &["new-window", "-d", "cat", "-"]);
        }
        assert_eq!(server.model.windows.len(), 4);
        server.focus_scans = 0;
        server.update_focus_all();
        assert_eq!(server.focus_scans, 1);
        assert!(
            server.model.panes[&p].focused,
            "the client's pane is focused"
        );
        assert!(server.model.panes[&p].program_status.focused);
        let w = server.model.panes[&p].window;
        server.update_focus(Some(w));
        assert_eq!(server.focus_scans, 2);
        let _ = server.pane_focus(p);
        assert_eq!(server.focus_scans, 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The window a lost client was looking at stops being skipped once it
    /// is gone, by `kill_window` or with its session: `focus_stale` keeps no
    /// window that is not there.
    #[test]
    fn focus_stale_forgets_windows_that_are_gone() {
        use crate::server::snapshot::tests::ok;
        let (mut server, _, s, dir) = share_server("fstale");
        ok(&mut server, &dir, &["new-window", "-d", "cat", "-"]);
        let (id, _peer) = attach_test_client(&mut server, s, &dir);
        let w = server.client_window(id).unwrap();
        server.drop_client(id);
        assert!(server.focus_stale.contains(&w));
        server.kill_window(w, false);
        assert!(server.focus_stale.is_empty(), "killed");

        ok(&mut server, &dir, &["new", "-d", "-s", "b", "cat", "-"]);
        let b = server
            .model
            .sessions
            .iter()
            .find(|(_, x)| x.name == "b")
            .map(|(id, _)| *id)
            .unwrap();
        let (id, _peer) = attach_test_client(&mut server, b, &dir);
        let w = server.client_window(id).unwrap();
        server.drop_client(id);
        assert!(server.focus_stale.contains(&w));
        ok(&mut server, &dir, &["kill-session", "-t", "b"]);
        assert!(!server.model.windows.contains_key(&w));
        assert!(server.focus_stale.is_empty(), "gone with its session");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A 40x10 xterm-256color client attached to session `s`, and the peer
    /// end its frames arrive at.
    fn attach_test_client(
        server: &mut super::Server,
        s: vtmux_core::ids::SessionId,
        dir: &std::path::Path,
    ) -> (super::ClientId, mio::net::UnixStream) {
        attach_as(server, s, dir, "xterm-256color", (40, 10))
    }

    /// [`attach_test_client`] of terminal `term`, `cols` x `rows`.
    fn attach_as(
        server: &mut super::Server,
        s: vtmux_core::ids::SessionId,
        dir: &std::path::Path,
        term: &str,
        size: (u32, u32),
    ) -> (super::ClientId, mio::net::UnixStream) {
        let env = [("COLORTERM".into(), "truecolor".into())];
        attach_with(server, s, dir, term, size, &env)
    }

    /// [`attach_as`] with the client environment `env`.
    fn attach_with(
        server: &mut super::Server,
        s: vtmux_core::ids::SessionId,
        dir: &std::path::Path,
        term: &str,
        (cols, rows): (u32, u32),
        env: &[(String, String)],
    ) -> (super::ClientId, mio::net::UnixStream) {
        use vtmux_core::protocol::{ClientFlags, Hello, TtyInfo};
        let (ours, peer) = mio::net::UnixStream::pair().unwrap();
        let id = super::ClientId(server.next_client);
        server.next_client += 1;
        let mut client = super::Client::new(ours, 0);
        client.environ = env.into();
        client.hello = Some(Hello {
            version: vtmux_core::protocol::PROTOCOL_VERSION,
            invocation: vtmux_core::socket::Invocation::Vtmux,
            pid: 1,
            argv: Vec::new(),
            cwd: dir.to_path_buf(),
            env: env.to_vec(),
            tty: Some(TtyInfo {
                name: "/dev/null".into(),
                term: term.into(),
                cols,
                rows,
                features: Vec::new(),
            }),
            flags: ClientFlags::default(),
            ext: vtmux_core::protocol::HelloExt::default(),
        });
        server.clients.insert(id, client);
        server.attach_client(id, s).unwrap();
        (id, peer)
    }

    /// D30: with `vtmux-notifications` on, a pane's notification goes to
    /// every attached Ghostty client whose session holds the pane's window,
    /// current or not (a linked window counts), in the pane's form, once per
    /// Ghostty's limits. Not to a client of another terminal, a session
    /// without the window, a suspended client or a control client. Off,
    /// nothing goes.
    #[test]
    fn notifications_go_to_ghostty_clients_of_the_window() {
        use crate::server::snapshot::tests::{connect, hello, ok};
        use vtmux_core::protocol::ControlMode;
        const XTVERSION: &[u8] = b"\x1bP>|ghostty 1.2.3\x1b\\";
        let (mut server, p, s, dir) = share_server("notify");
        for words in [
            &["new", "-d", "-s", "b", "-n", "bw", "cat", "-"][..],
            &["link-window", "-d", "-s", "a:0", "-t", "b:5"],
            &["new", "-d", "-s", "c", "-n", "cw", "cat", "-"],
        ] {
            ok(&mut server, &dir, words);
        }
        let session = |server: &super::Server, name: &str| {
            server
                .model
                .sessions
                .iter()
                .find(|(_, x)| x.name == name)
                .map(|(id, _)| *id)
                .unwrap()
        };
        let (b, c) = (session(&server, "b"), session(&server, "c"));
        let mut clients = Vec::new();
        for (session, ghostty) in [(s, true), (s, false), (b, true), (c, true), (s, true)] {
            let (id, peer) = attach_test_client(&mut server, session, &dir);
            if ghostty {
                server.on_client_input(id, XTVERSION).unwrap();
            }
            clients.push((id, peer));
        }
        // The last is suspended (`suspend-client`): its terminal is not ours.
        server.clients.get_mut(&clients[4].0).unwrap().suspended = true;
        let (control, _control_peer) = connect(
            &mut server,
            hello(&["attach", "-t", "a"], &dir, None, ControlMode::Control),
        );
        // One turn: render, then whether each client was sent `osc` (the
        // control client has no frames: it must hold nothing queued).
        let turn = |server: &mut super::Server,
                    clients: &mut Vec<(super::ClientId, mio::net::UnixStream)>,
                    osc: &[u8]|
         -> Vec<bool> {
            server.render_clients();
            let mut got: Vec<bool> = clients
                .iter_mut()
                .map(|(id, peer)| {
                    let sent = frames(server, *id, peer);
                    sent.windows(osc.len()).any(|w| w == osc)
                })
                .collect();
            assert_eq!(server.clients[&control].notifications.len(), 0);
            got.push(false);
            got
        };
        let osc = b"\x1b]777;notify;T;body\x1b\\";
        turn(&mut server, &mut clients, osc);
        server.pane_input(p, b"\x1b]777;notify;T;body\x1b\\", false);
        assert_eq!(
            turn(&mut server, &mut clients, osc),
            [false; 6],
            "off: dropped"
        );
        ok(
            &mut server,
            &dir,
            &["set", "-s", "vtmux-notifications", "on"],
        );
        server.pane_input(p, b"\x1b]777;notify;T;body\x1b\\", false);
        assert_eq!(
            turn(&mut server, &mut clients, osc),
            [true, false, true, false, false, false],
        );
        // Within the second: cut, for every client.
        server.pane_input(p, b"\x1b]9;again\x07", false);
        assert_eq!(
            turn(&mut server, &mut clients, b"again"),
            [false; 6],
            "limited"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A ready server for the D30 limit tests: a Ghostty client attached
    /// to its pane `p`, `vtmux-notifications` on, the first frame read.
    fn notify_server(
        name: &str,
    ) -> (
        super::Server,
        super::PaneId,
        (super::ClientId, mio::net::UnixStream),
        std::path::PathBuf,
    ) {
        use crate::server::snapshot::tests::ok;
        let (mut server, p, s, dir) = share_server(name);
        let (id, mut peer) = attach_test_client(&mut server, s, &dir);
        server
            .on_client_input(id, b"\x1bP>|ghostty 1.2.3\x1b\\")
            .unwrap();
        ok(
            &mut server,
            &dir,
            &["set", "-s", "vtmux-notifications", "on"],
        );
        server.render_clients();
        frames(&mut server, id, &mut peer);
        (server, p, (id, peer), dir)
    }

    /// D30: a notification dropped for a client whose terminal is blocked
    /// (as passthrough is, `tty_add`) did not reach it, so it uses none of
    /// its limit: the next one, right after the client catches up, goes.
    #[test]
    fn a_dropped_notification_uses_no_limit_slot() {
        let (mut server, p, (id, mut peer), dir) = notify_server("notify-drop");
        let has = |sent: &[u8], text: &[u8]| sent.windows(text.len()).any(|w| w == text);
        // Blocked: 40x10 cells, so more than 8 screens unwritten.
        server.clients.get_mut(&id).unwrap().unacked.sent(1 << 20);
        server.pane_input(p, b"\x1b]9;lost\x07", false);
        server.render_clients();
        assert!(server.clients[&id].notifications.is_empty(), "dropped");
        assert_eq!(frames(&mut server, id, &mut peer), b"", "nothing sent");
        // Caught up, within the second of the dropped one.
        server.pane_input(p, b"\x1b]9;kept\x07", false);
        server.render_clients();
        let sent = frames(&mut server, id, &mut peer);
        assert!(has(&sent, b"\x1b]9;kept\x1b\\"), "{sent:?}");
        assert!(!has(&sent, b"lost"), "{sent:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// D30: a notification keeps its place among the passthrough payloads
    /// of the same turn: after those of earlier reads, before those of its
    /// own (events go ahead of a read's passthrough).
    #[test]
    fn a_notification_keeps_its_place_among_passthrough() {
        let (mut server, p, (id, mut peer), dir) = notify_server("notify-order");
        let ok = crate::server::snapshot::tests::ok;
        ok(
            &mut server,
            &dir,
            &["set", "-g", "allow-passthrough", "all"],
        );
        let wrap = |name: &str| format!("\x1bPtmux;\x1b\x1b]1337;{name}\x07\x1b\\");
        server.pane_input(p, wrap("a").as_bytes(), false);
        let both = format!("\x1b]9;n\x07{}", wrap("b"));
        server.pane_input(p, both.as_bytes(), false);
        server.render_clients();
        let sent = String::from_utf8_lossy(&frames(&mut server, id, &mut peer)).into_owned();
        let at = |t: &str| sent.find(t).unwrap_or_else(|| panic!("{t:?} in {sent:?}"));
        assert!(
            at("1337;a") < at("]9;n") && at("]9;n") < at("1337;b"),
            "{sent:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// D30: a notification whose offset is past its client's passthrough
    /// (cleared under it) costs the frame nothing: it goes after what
    /// passthrough there is, and the server serves on.
    #[test]
    fn a_stale_notification_offset_does_not_break_the_frame() {
        let (mut server, p, (id, mut peer), dir) = notify_server("notify-stale");
        crate::server::snapshot::tests::ok(
            &mut server,
            &dir,
            &["set", "-g", "allow-passthrough", "all"],
        );
        server.pane_input(p, b"\x1bPtmux;\x1b\x1b]1337;a\x07\x1b\\", false);
        server.pane_input(p, b"\x1b]9;n\x07", false);
        let client = server.clients.get_mut(&id).unwrap();
        assert!(matches!(client.notifications.as_slice(), [(at, _)] if *at > 0));
        client.passthrough.clear();
        server.render_clients();
        let sent = frames(&mut server, id, &mut peer);
        let osc = b"\x1b]9;n\x1b\\";
        assert!(
            sent.windows(osc.len()).any(|w| w == osc),
            "{:?}",
            String::from_utf8_lossy(&sent)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A server for [`shared_frames_are_each_clients_own`] in its own
    /// directory, its one pane running `cat -`.
    fn share_server(
        name: &str,
    ) -> (
        super::Server,
        super::PaneId,
        super::SessionId,
        std::path::PathBuf,
    ) {
        let dir = crate::server::snapshot::tests::temp_dir(&format!("sh-{name}"));
        let (listener, socket) = crate::server::snapshot::tests::listener(&dir, "s");
        let mut server =
            super::Server::new(listener, socket, super::ServerConfig::default()).unwrap();
        let s = server
            .create_session(super::NewSession {
                name: Some("a".into()),
                window_name: Some("w".into()),
                argv: vec!["cat".into(), "-".into()],
                cwd: dir.clone(),
                cols: 40,
                rows: 9,
                client_env: Vec::new(),
                extra_env: Vec::new(),
                update_env: false,
                default_size: None,
                cell_pixels: (0, 0),
                group: None,
                control_chars: None,
            })
            .unwrap();
        let p = server.model.current_of(s).unwrap().2;
        (server, p, s, dir)
    }

    /// A session's destruction moves its clients on one by one, and moving
    /// one can drop another: here the terminal client's switch ends in
    /// `server_check_unattached`, which destroys `c`, and the notification
    /// flushes the control client listed after it (closing, its queue just
    /// drained), which drops it. The loop skips it, not panics.
    #[test]
    fn session_destroyed_skips_a_client_dropped_by_an_earlier_one() {
        use crate::server::snapshot::tests::{connect, hello, ok};
        use vtmux_core::protocol::ControlMode;
        let (mut server, _p, s, dir) = share_server("sdrop");
        ok(&mut server, &dir, &["new", "-d", "-s", "c", "cat", "-"]);
        ok(&mut server, &dir, &["new", "-d", "-s", "b", "cat", "-"]);
        ok(
            &mut server,
            &dir,
            &["set", "-g", "detach-on-destroy", "off"],
        );
        let (term, _term_peer) = attach_test_client(&mut server, s, &dir);
        let (control, mut control_peer) = connect(
            &mut server,
            hello(&["attach", "-t", "a"], &dir, None, ControlMode::Control),
        );
        assert_eq!(server.clients[&control].attached, Some(s));
        // Backpressured: its socket takes no more, a little is left queued.
        while server.clients[&control].out.is_empty() {
            server.send(control, &super::ServerMsg::Stdout(vec![b'x'; 512]));
        }
        // finish_client_with (the ACL refusal's path): the exit is queued,
        // the client marked closing while still attached.
        server.finish_client(control, 0);
        assert!(server.clients[&control].closing);
        // Its terminal catches up: the next flush empties the queue.
        let mut buf = vec![0u8; 65536];
        while let Ok(1..) = std::io::Read::read(&mut control_peer, &mut buf) {}
        // The terminal client's switch ends with server_check_unattached,
        // which destroys `c`; its notifications flush the control client.
        let c = server
            .model
            .sessions
            .iter()
            .find(|(_, x)| x.name == "c")
            .map(|(id, _)| *id)
            .unwrap();
        server.model.options.set_table_value(
            vtmux_core::options::TreeId::Session(c),
            "destroy-unattached",
            vtmux_core::options::Value::Choice(1),
        );
        ok(&mut server, &dir, &["kill-session", "-t", "a"]);
        assert!(!server.clients.contains_key(&control), "dropped mid-loop");
        assert!(server.clients[&term].attached.is_some());
    }

    /// A client moved to another session while an earlier client of the
    /// turn is let go is drawn on its new session, not told its old one is
    /// gone: A on `a` is detached when `a` is killed, which leaves the
    /// suspended B the only one on `b` (destroy-unattached on), so `b` goes
    /// and B (detach-on-destroy off) moves to `c`, as with tmux 3.8.
    #[test]
    fn render_draws_a_client_on_the_session_it_moved_to_mid_loop() {
        use crate::server::snapshot::tests::{connect, hello, ok};
        use vtmux_core::options::{TreeId, Value};
        use vtmux_core::protocol::ControlMode;
        let (mut server, _p, a, dir) = share_server("rmove");
        ok(&mut server, &dir, &["new", "-d", "-s", "c", "cat", "-"]);
        ok(&mut server, &dir, &["new", "-d", "-s", "b", "cat", "-"]);
        let find = |server: &super::Server, name: &str| {
            server
                .model
                .sessions
                .iter()
                .find(|(_, x)| x.name == name)
                .map(|(id, _)| *id)
                .unwrap()
        };
        let (b, c) = (find(&server, "b"), find(&server, "c"));
        let (client_a, _peer_a) = attach_test_client(&mut server, a, &dir);
        let (client_b, _peer_b) = attach_test_client(&mut server, b, &dir);
        ok(
            &mut server,
            &dir,
            &["set", "-t", "b", "detach-on-destroy", "off"],
        );
        server.model.options.set_table_value(
            TreeId::Session(b),
            "destroy-unattached",
            Value::Choice(1),
        );
        server.render_clients();
        server.suspend_client(client_b);
        // As the server's turn has it: the command client that ran
        // kill-session is let go after the render (render_and_exit).
        let (_cmd, _cmd_peer) = connect(
            &mut server,
            hello(&["kill-session", "-t", "a"], &dir, None, ControlMode::None),
        );
        server.render_and_exit();
        assert!(
            server
                .clients
                .get(&client_a)
                .is_none_or(|x| x.attached.is_none()),
            "A let go with `a`"
        );
        let client = server.clients.get(&client_b).expect("B kept");
        assert_eq!(client.attached, Some(c));
        assert!(!client.closing, "B not told to exit");
    }

    /// A plain frame's status row is tagged like a composed row, by its
    /// cells: two clients whose status lines are alike tag them alike, a
    /// status redrawn to the same cells keeps its tag, and a status that
    /// changes takes a new one. (A frame that redraws the status is not
    /// plain: its rows are compared cell by cell.)
    #[test]
    fn status_rows_are_tagged_by_their_cells() {
        use vtmux_core::options::{TreeId, Value};
        let (mut server, p, s, dir) = share_server("tags");
        let right = |server: &mut super::Server, text: &str| {
            server.model.options.set_table_value(
                TreeId::GlobalSession,
                "status-right",
                Value::String(text.into()),
            );
        };
        right(&mut server, "R");
        let mut clients: Vec<_> = (0..2)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        let mut turn = |server: &mut super::Server, output: &[u8]| {
            server.model.panes.get_mut(&p).unwrap().term.feed(output);
            server.render_clients();
            clients
                .iter_mut()
                .map(|(id, peer)| frames(server, *id, peer))
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            turn(&mut server, b"");
        }
        let status_tag = |server: &super::Server, id| {
            let (last, tags) = server.clients[&id].compositor.last().unwrap();
            assert_eq!(last.rows, 10);
            tags[9]
        };
        // A plain frame: pane output alone.
        assert_ne!(turn(&mut server, b"a")[0], b"", "a frame");
        let tag = status_tag(&server, ids[0]);
        assert!(tag != 0, "tagged");
        assert_eq!(status_tag(&server, ids[1]), tag, "alike for both clients");
        server.status_redraw_client(ids[0]);
        assert_eq!(
            turn(&mut server, b"")[0],
            b"",
            "the same status sends nothing"
        );
        assert_ne!(turn(&mut server, b"b")[0], b"", "a frame");
        assert_eq!(
            status_tag(&server, ids[0]),
            tag,
            "the same cells, the same tag"
        );
        right(&mut server, "S");
        server.status_redraw_client(ids[0]);
        let sent = turn(&mut server, b"");
        assert!(
            String::from_utf8_lossy(&sent[0]).contains('S'),
            "{:?}",
            sent[0]
        );
        assert_ne!(turn(&mut server, b"c")[0], b"", "a frame");
        let new = status_tag(&server, ids[0]);
        assert!(new != 0 && new != tag, "a new status, a new tag");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Clients that show one window alike take one client's drawing and
    /// frame (`render::share`), and each is still sent exactly the bytes
    /// it is sent with every client drawing alone: the same script runs on
    /// two servers, sharing on and off, with five clients (three alike, one
    /// of another terminal, one of another size), one of them behind (its
    /// frames deferred), one with a message up, one with its terminal's
    /// colours for a pane blend, through splits, pane status lines, a
    /// border style format, synchronized output and copy mode.
    #[test]
    #[expect(clippy::too_many_lines, reason = "one script, run twice")]
    fn shared_frames_are_each_clients_own() {
        let mut sent: Vec<Vec<Vec<u8>>> = Vec::new();
        let mut shared = Vec::new();
        for unshared in [true, false] {
            let name = if unshared { "off" } else { "on" };
            let (mut server, p, s, dir) = share_server(name);
            if unshared {
                server.sharing = crate::render::share::Sharing::Off;
            }
            let run = |server: &mut super::Server, words: &[&str]| {
                let argv: Vec<Vec<u8>> = words.iter().map(|w| w.as_bytes().to_vec()).collect();
                let calls = vtmux_core::cmd::parse_argv_bytes(&argv).unwrap();
                let item = crate::commands::Item::new(None, dir.clone());
                let end = crate::cmdq::End::Quiet;
                server.cmdq_append(None, crate::cmdq::NewBatch::new(item, calls, end));
                server.cmdq_process();
            };
            run(
                &mut server,
                &["set", "-g", "status-right", "#{?client_prefix,P,R}"],
            );
            run(&mut server, &["set", "-g", "window-size", "manual"]);
            run(&mut server, &["select-pane", "-T", "t"]);
            let sizes = [(40, 10), (40, 10), (40, 10), (40, 10), (30, 8), (40, 10)];
            let xterm = "xterm-256color";
            let terms = [xterm, xterm, xterm, "screen", xterm, xterm];
            let mut clients: Vec<_> = sizes
                .iter()
                .zip(terms)
                .map(|(&size, term)| attach_as(&mut server, s, &dir, term, size))
                .collect();
            let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
            let mut out = vec![Vec::new(); clients.len()];
            let mut turn = |server: &mut super::Server, behind: &[usize]| {
                server.render_clients();
                for (i, (id, peer)) in clients.iter_mut().enumerate() {
                    if !behind.contains(&i) {
                        out[i].push(frames(server, *id, peer));
                    }
                }
            };
            let feed = |server: &mut super::Server, p: super::PaneId, bytes: &[u8]| {
                server.model.panes.get_mut(&p).unwrap().term.feed(bytes);
            };
            for _ in 0..3 {
                turn(&mut server, &[]);
            }
            feed(&mut server, p, b"hello\r\nworld");
            turn(&mut server, &[]);
            run(&mut server, &["split-window", "-h", "-t", "a", "cat", "-"]);
            run(&mut server, &["select-pane", "-T", "t"]);
            let (_, w, _) = server.model.current_of(s).unwrap();
            let q = *server.model.windows[&w]
                .panes
                .panes
                .iter()
                .find(|&&x| x != p)
                .unwrap();
            turn(&mut server, &[]);
            feed(&mut server, p, b"\x1b[31mred\x1b[m");
            feed(&mut server, q, b"in q");
            // Client 1 is behind: it gets no frame until it catches up.
            turn(&mut server, &[1]);
            feed(&mut server, q, b"\r\nmore");
            turn(&mut server, &[1]);
            turn(&mut server, &[]);
            // Caught up, its terminal shows an older frame than the others'.
            feed(&mut server, p, b"+");
            turn(&mut server, &[]);
            run(&mut server, &["set", "-g", "pane-border-status", "top"]);
            run(
                &mut server,
                &[
                    "set",
                    "-g",
                    "pane-border-format",
                    " #{pane_index}:#{pane_active} ",
                ],
            );
            run(
                &mut server,
                &[
                    "set",
                    "-g",
                    "pane-active-border-style",
                    "#{?pane_active,fg=red,fg=blue}",
                ],
            );
            turn(&mut server, &[]);
            feed(&mut server, p, b"x");
            turn(&mut server, &[]);
            // A message on client 2 alone, then pane output under it: one
            // that freezes the panes, and before it one that does not
            // (`display-message -C`), which comes with pane output.
            let flags = crate::render::status::MessageFlags {
                no_freeze: true,
                ..Default::default()
            };
            server.status_message(ids[2], "unfrozen".into(), Some(0), flags);
            feed(&mut server, p, b"v");
            turn(&mut server, &[]);
            feed(&mut server, p, b"u");
            turn(&mut server, &[]);
            server.status_message_set(ids[2], "a message".into());
            turn(&mut server, &[]);
            feed(&mut server, q, b"y");
            turn(&mut server, &[]);
            feed(&mut server, p, b"w");
            turn(&mut server, &[]);
            // Its end redraws client 2 whole, which ends a pane's
            // synchronized output: the clients after it draw the pane's
            // screen, the ones before it the held one.
            feed(&mut server, q, b"\x1b[?2026h\x1b[1;1Hheld in q");
            turn(&mut server, &[]);
            server
                .clients
                .get_mut(&ids[2])
                .unwrap()
                .status
                .clear_message();
            turn(&mut server, &[]);
            run(
                &mut server,
                &[
                    "set",
                    "-g",
                    "vtmux-pane-inactive-blend",
                    "fg=bg/50,bg=#400000/50",
                ],
            );
            server
                .on_client_input(ids[0], b"\x1b]10;#ffffff\x07\x1b]11;#000000\x07")
                .unwrap();
            turn(&mut server, &[]);
            feed(&mut server, p, b"\x1b[?2026h\x1b[2;1Hheld");
            turn(&mut server, &[]);
            feed(&mut server, q, b"z");
            turn(&mut server, &[]);
            feed(&mut server, p, b"\x1b[?2026l");
            turn(&mut server, &[]);
            run(&mut server, &["select-pane", "-t", "{left}"]);
            turn(&mut server, &[]);
            run(&mut server, &["copy-mode", "-t", "{right}"]);
            turn(&mut server, &[]);
            run(
                &mut server,
                &["send-keys", "-X", "-t", "{right}", "cursor-up"],
            );
            turn(&mut server, &[]);
            run(&mut server, &["kill-pane", "-t", "{right}"]);
            turn(&mut server, &[]);
            feed(&mut server, p, b"\r\nlast");
            turn(&mut server, &[]);
            // Client 2's status line alone changes, with pane output.
            server.on_client_input(ids[2], b"\x02").unwrap();
            feed(&mut server, p, b"!");
            turn(&mut server, &[]);
            feed(&mut server, p, b"?");
            turn(&mut server, &[]);
            turn(&mut server, &[]);
            shared.push(
                ids.iter()
                    .map(|id| server.clients[id].window_cache.shared.get())
                    .collect::<Vec<_>>(),
            );
            sent.push(out.into_iter().flatten().collect());
            std::fs::remove_dir_all(dir).unwrap();
        }
        assert_eq!(sent[0].len(), sent[1].len());
        for (i, (alone, with)) in sent[0].iter().zip(&sent[1]).enumerate() {
            assert_eq!(
                String::from_utf8_lossy(alone),
                String::from_utf8_lossy(with),
                "frame {i}"
            );
        }
        assert!(
            shared[0].iter().all(|&n| n == (0, 0, 0)),
            "nothing shared when off: {:?}",
            shared[0]
        );
        // Clients 1 and 2 (3 and 4 are another terminal and size; 0 is
        // the first) took drawings and frames, plain ones (including
        // status-only redraws) without drawing them.
        let took = |i: usize| shared[1][i];
        assert!(
            took(1).0 > 0 && took(1).2 > 0 && took(2).0 > 0 && took(2).2 > 0,
            "{:?}",
            shared[1]
        );
        assert_eq!(shared[1][4], (0, 0, 0), "another size draws alone");
        assert!(shared[1][5].0 > 0, "{:?}", shared[1]);
    }

    /// Row `y` of what client `id`'s terminal shows, as text.
    fn shown_row(server: &super::Server, id: super::ClientId, y: usize) -> String {
        let Some((last, _)) = server.clients[&id].compositor.last() else {
            return String::new();
        };
        let width = usize::from(last.cols);
        last.cells[y * width..(y + 1) * width]
            .iter()
            .map(|c| c.text.as_str())
            .collect()
    }

    /// `words` as a command line, run with no client.
    fn run_words(server: &mut super::Server, dir: &std::path::Path, words: &[&str]) {
        let argv: Vec<Vec<u8>> = words.iter().map(|w| w.as_bytes().to_vec()).collect();
        let calls = vtmux_core::cmd::parse_argv_bytes(&argv).unwrap();
        let item = crate::commands::Item::new(None, dir.to_path_buf());
        let end = crate::cmdq::End::Quiet;
        server.cmdq_append(None, crate::cmdq::NewBatch::new(item, calls, end));
        server.cmdq_process();
    }

    /// A pane's foreground process is read once per render turn
    /// (`crate::live`): with every read naming another process, as a
    /// shell running one command after another does, three clients alike
    /// share one drawing of a pane status line that shows it
    /// (`#{pane_current_command}`), each shows the turn's name, and the
    /// next turn reads it again. Before, a client that took the drawing
    /// read a newer name than its drawing's (debug builds draw it to check,
    /// and panicked).
    #[test]
    fn a_turn_reads_each_pane_process_once() {
        let (mut server, p, s, dir) = share_server("live");
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = std::rc::Rc::clone(&reads);
        crate::live::fake::set(move |_| {
            counted.set(counted.get() + 1);
            Some(format!("c{}", counted.get()))
        });
        for words in [
            &["set", "-g", "status-right", "R"][..],
            &["set", "-g", "pane-border-status", "top"],
            &[
                "set",
                "-g",
                "pane-border-format",
                "<#{pane_index}_#{pane_current_command}>",
            ],
        ] {
            run_words(&mut server, &dir, words);
        }
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        let mut turn = |server: &mut super::Server, output: &[u8]| {
            server.model.panes.get_mut(&p).unwrap().term.feed(output);
            let before = reads.get();
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(server, *id, peer);
            }
            let rows: Vec<_> = ids.iter().map(|&id| shown_row(server, id, 0)).collect();
            (reads.get() - before, rows)
        };
        // The first turns start the terminals.
        for _ in 0..3 {
            turn(&mut server, b"");
        }
        let (n, texts) = turn(&mut server, b"y");
        assert_eq!(n, 1, "one read in the turn");
        let name = format!("<0_c{}>", reads.get());
        assert!(texts.iter().all(|t| t.contains(&name)), "{name}: {texts:?}");
        let (n, texts) = turn(&mut server, b"x");
        assert_eq!(n, 1, "one read in the next turn");
        let name = format!("<0_c{}>", reads.get());
        assert!(texts.iter().all(|t| t.contains(&name)), "{name}: {texts:?}");
        let taken = |i: usize| server.clients[&ids[i]].window_cache.shared.get().0;
        assert!(taken(1) > 0 && taken(2) > 0, "the drawing was shared");
        crate::live::fake::clear();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A pane status line that reads the client it is drawn for
    /// (`#{client_prefix}`, window-border.c:199-200) is that client's own:
    /// no other client takes its drawing, and the client in the prefix
    /// table alone shows it.
    #[test]
    fn a_drawing_that_reads_its_client_is_its_own() {
        let (mut server, p, s, dir) = share_server("own");
        for words in [
            &["set", "-g", "status-right", "R"][..],
            &["set", "-g", "pane-border-status", "top"],
            &[
                "set",
                "-g",
                "pane-border-format",
                "<#{?client_prefix,PREFIX,none}>",
            ],
        ] {
            run_words(&mut server, &dir, words);
        }
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        let mut turn = |server: &mut super::Server, output: &[u8]| {
            server.model.panes.get_mut(&p).unwrap().term.feed(output);
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(server, *id, peer);
            }
            ids.iter()
                .map(|&id| shown_row(server, id, 0))
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            turn(&mut server, b"");
        }
        let texts = turn(&mut server, b"");
        assert!(texts.iter().all(|t| t.contains("<none>")), "{texts:?}");
        server.on_client_input(ids[1], b"\x02").unwrap();
        let texts = turn(&mut server, b"x");
        assert!(texts[1].contains("<PREFIX>"), "{texts:?}");
        assert!(!texts[0].contains("PREFIX") && !texts[2].contains("PREFIX"));
        let taken: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].window_cache.shared.get().0)
            .collect();
        assert_eq!(taken, [0, 0, 0], "no drawing taken");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A pane's `dim=` mixes towards the colours the client's terminal
    /// reported, or its theme's when it reported none
    /// (`tty_dim_default_colour`): clients alike but for the theme a
    /// terminal reports (dark and unknown draw the same otherwise) do not
    /// share a drawing, and each shows its own mix.
    #[test]
    fn clients_of_another_dim_default_do_not_share_a_drawing() {
        let (mut server, p, s, dir) = share_server("dim");
        for words in [
            &["set", "-g", "status", "off"][..],
            &["set", "-g", "window-active-style", "dim=50"],
        ] {
            run_words(&mut server, &dir, words);
        }
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        server.clients.get_mut(&ids[1]).unwrap().reported.theme =
            Some(vtmux_core::colour::Theme::Dark);
        server.model.panes.get_mut(&p).unwrap().term.feed(b"x");
        for _ in 0..3 {
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(&mut server, *id, peer);
            }
        }
        let fg = |i: usize| {
            let (last, _) = server.clients[&ids[i]].compositor.last().unwrap();
            last.cells[0].style.fg
        };
        assert_ne!(
            fg(0),
            fg(1),
            "dark and unknown theme dim from other colours"
        );
        assert_eq!(fg(0), fg(2), "alike clients show alike");
        let taken: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].window_cache.shared.get().0)
            .collect();
        assert_eq!(taken[1], 0, "the dark client took no drawing: {taken:?}");
        assert!(taken[2] > 0, "the alike client did: {taken:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two or more clients on the same session and width with client-independent
    /// status formats compute `status_rows` once per turn and share the result.
    #[test]
    fn status_rows_are_shared_across_alike_clients() {
        let (mut server, _p, s, dir) = share_server("status-share");
        for words in [
            &["set", "-g", "status-left", "[#S] "][..],
            &["set", "-g", "status-right", "STATIC"],
        ] {
            run_words(&mut server, &dir, words);
        }
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        let mut turn = |server: &mut super::Server| {
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(server, *id, peer);
            }
            ids.iter()
                .map(|&id| shown_row(server, id, 9))
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            turn(&mut server);
        }
        let before: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].status.shared_hits())
            .collect();
        for &id in &ids {
            server.status_redraw_client(id);
        }
        let rows = turn(&mut server);
        assert!(rows[0].contains("STATIC"), "{rows:?}");
        assert_eq!(rows[0], rows[1], "identical status rows");
        assert_eq!(rows[0], rows[2], "identical status rows");
        let delta: Vec<_> = ids
            .iter()
            .zip(before)
            .map(|(id, b)| server.clients[id].status.shared_hits() - b)
            .collect();
        assert_eq!(delta, [0, 1, 1], "leader draws once, followers reuse");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Status formats that read per-client variables (`#{client_name}`,
    /// `#{client_prefix}`) are never shared across clients.
    #[test]
    fn client_dependent_status_is_never_shared() {
        let (mut server, _p, s, dir) = share_server("status-client-dep");
        for words in [
            &["set", "-g", "status-left", "#{client_name} "][..],
            &[
                "set",
                "-g",
                "status-right",
                "<#{?client_prefix,PREFIX,none}>",
            ],
        ] {
            run_words(&mut server, &dir, words);
        }
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        for (i, &id) in ids.iter().enumerate() {
            server
                .clients
                .get_mut(&id)
                .unwrap()
                .hello
                .as_mut()
                .unwrap()
                .tty
                .as_mut()
                .unwrap()
                .name = format!("tty-{i}");
        }
        let mut turn = |server: &mut super::Server| {
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(server, *id, peer);
            }
            ids.iter()
                .map(|&id| shown_row(server, id, 9))
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            turn(&mut server);
        }
        server.on_client_input(ids[1], b"\x02").unwrap();
        for &id in &ids {
            server.status_redraw_client(id);
        }
        let rows = turn(&mut server);
        assert!(
            rows[0].contains("tty-0") && rows[0].contains("<none>"),
            "{rows:?}"
        );
        assert!(
            rows[1].contains("tty-1") && rows[1].contains("<PREFIX>"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("tty-2") && rows[2].contains("<none>"),
            "{rows:?}"
        );
        let hits: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].status.shared_hits())
            .collect();
        assert_eq!(hits, [0, 0, 0], "client-dependent status is never shared");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A client showing a status message or command prompt renders its own
    /// status without polluting the shared status cache for other clients.
    #[test]
    fn status_message_and_prompt_do_not_pollute_shared_status() {
        let (mut server, _p, s, dir) = share_server("status-msg-prompt");
        run_words(&mut server, &dir, &["set", "-g", "status-right", "NORMAL"]);
        let mut clients: Vec<_> = (0..3)
            .map(|_| attach_test_client(&mut server, s, &dir))
            .collect();
        let ids: Vec<_> = clients.iter().map(|(id, _)| *id).collect();
        let mut turn = |server: &mut super::Server| {
            server.render_clients();
            for (id, peer) in &mut clients {
                frames(server, *id, peer);
            }
            ids.iter()
                .map(|&id| shown_row(server, id, 9))
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            turn(&mut server);
        }
        // Client 0 shows a status message; clients 1 and 2 still share normal status.
        let before: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].status.shared_hits())
            .collect();
        server.status_message_set(ids[0], "SECRET_MSG".into());
        server.status_redraw_client(ids[1]);
        server.status_redraw_client(ids[2]);
        let rows = turn(&mut server);
        assert!(rows[0].contains("SECRET_MSG"), "{rows:?}");
        assert!(
            rows[1].contains("NORMAL") && !rows[1].contains("SECRET_MSG"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("NORMAL") && !rows[2].contains("SECRET_MSG"),
            "{rows:?}"
        );
        let delta: Vec<_> = ids
            .iter()
            .zip(before)
            .map(|(id, b)| server.clients[id].status.shared_hits() - b)
            .collect();
        assert_eq!(
            delta,
            [0, 0, 1],
            "client 1 leads, client 2 shares, client 0 is private"
        );

        // Clear the message, then open a command prompt on client 0.
        server
            .clients
            .get_mut(&ids[0])
            .unwrap()
            .status
            .clear_message();
        turn(&mut server);
        let before: Vec<_> = ids
            .iter()
            .map(|id| server.clients[id].status.shared_hits())
            .collect();
        let argv: Vec<Vec<u8>> = ["command-prompt", "-p", "MYPROMPT"]
            .iter()
            .map(|w| w.as_bytes().to_vec())
            .collect();
        let calls = vtmux_core::cmd::parse_argv_bytes(&argv).unwrap();
        let item = crate::commands::Item::new(Some(ids[0]), dir.clone());
        server.cmdq_append(
            Some(ids[0]),
            crate::cmdq::NewBatch::new(item, calls, crate::cmdq::End::Quiet),
        );
        server.cmdq_process();
        server.status_redraw_client(ids[1]);
        server.status_redraw_client(ids[2]);
        let rows = turn(&mut server);
        assert!(rows[0].contains("MYPROMPT"), "{rows:?}");
        assert!(
            rows[1].contains("NORMAL") && !rows[1].contains("MYPROMPT"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("NORMAL") && !rows[2].contains("MYPROMPT"),
            "{rows:?}"
        );
        let delta: Vec<_> = ids
            .iter()
            .zip(before)
            .map(|(id, b)| server.clients[id].status.shared_hits() - b)
            .collect();
        assert_eq!(delta, [0, 0, 1], "prompt does not pollute shared status");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The plain-frame skip (a turn where no composed row or the cursor
    /// changed sends nothing) does not swallow a change: a turn that only
    /// moves the pane's cursor still sends a frame, and it is a cursor
    /// move alone.
    #[test]
    fn plain_frame_skip_sends_nothing_unless_something_changed() {
        use vtmux_core::options::{TreeId, Value};
        let (mut server, p, s, _, dir) = setup();
        server.reset_mode(p);
        // No status line: its clock and host name would change the frame.
        server
            .model
            .options
            .set_table_value(TreeId::GlobalSession, "status", Value::Choice(0));
        let (id, mut peer) = attach_with(&mut server, s, &dir, "xterm-256color", (40, 10), &[]);
        // The attach frames: startup, the first drawing, the modes.
        let sent: Vec<usize> = (0..4)
            .map(|_| {
                server.render_clients();
                frames(&mut server, id, &mut peer).len()
            })
            .collect();
        assert_eq!(sent.last(), Some(&0), "a turn with no change: {sent:?}");
        let skipped = |server: &super::Server| server.clients[&id].window_cache.skipped.get();
        // The no-change turn was skipped by draw_window itself, not just
        // diffed to nothing by the compositor.
        let before = skipped(&server);
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"");
        assert_eq!(skipped(&server), before + 1, "draw_window skips a repeat");
        let pane = server.model.panes.get_mut(&p).unwrap();
        pane.term.feed(b"\x1b[3;5H");
        server.render_clients();
        let frame = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert!(frame.contains("\x1b[3;5H"), "the cursor moves: {frame:?}");
        // Nothing but control sequences: no cell is drawn again.
        let text = drawn_text(&frame);
        assert_eq!(text, "", "a cursor move only: {frame:?}");
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"", "nothing after it");
        // A cell changes and the cursor ends where it was: a composed row
        // changed, so the frame is not skipped and carries the text.
        let before = skipped(&server);
        let pane = server.model.panes.get_mut(&p).unwrap();
        pane.term.feed(b"\x1b[1;1HZQ\x1b[3;5H");
        server.render_clients();
        let frame = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert_eq!(drawn_text(&frame), "ZQ", "the changed cells: {frame:?}");
        assert_eq!(skipped(&server), before, "a changed row is not skipped");
        server.render_clients();
        assert_eq!(frames(&mut server, id, &mut peer), b"", "nothing after it");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A plain frame's buffer is the frame before last: its window rows
    /// are copied again only where the composed row changed since, and the
    /// diff skips rows tagged alike. Rows changed one and two frames back
    /// must still reach the screen, and each frame draws only its change.
    /// A turn that only takes `FrameAck`s renders nothing new, so it is
    /// quiet (the loop skips the rest of it); one with another message, or
    /// whose acknowledgement lets out a frame held back, is not.
    #[test]
    fn an_acknowledgement_alone_is_a_quiet_turn() {
        use vtmux_core::protocol::ClientMsg;
        let (mut server, p, s, _, dir) = setup();
        server.reset_mode(p);
        let (id, mut peer) = attach_with(&mut server, s, &dir, "xterm-256color", (40, 10), &[]);
        for _ in 0..4 {
            server.render_and_exit();
            frames(&mut server, id, &mut peer);
        }
        server.on_message(id, ClientMsg::FrameAck { seq: 1 });
        assert!(server.ack_turn_is_quiet(), "an ack alone");

        server.on_message(
            id,
            ClientMsg::Resize {
                cols: 40,
                rows: 10,
                xpixel: 0,
                ypixel: 0,
            },
        );
        assert!(!server.ack_turn_is_quiet(), "another message");

        // A frame held back while one is unacknowledged is owed: its ack
        // must bring a render.
        server.render_and_exit();
        frames(&mut server, id, &mut peer);
        server.clients.get_mut(&id).unwrap().unacked.sent(1 << 20);
        server.model.panes.get_mut(&p).unwrap().term.feed(b"new");
        server.render_and_exit();
        server.on_message(id, ClientMsg::FrameAck { seq: u64::MAX });
        assert!(!server.ack_turn_is_quiet(), "a frame owed");
        server.render_and_exit();
        assert!(
            drawn_text(&String::from_utf8(frames(&mut server, id, &mut peer)).unwrap())
                .contains("new")
        );
        server.on_message(id, ClientMsg::FrameAck { seq: u64::MAX });
        assert!(server.ack_turn_is_quiet(), "drawn: nothing owed");

        // What changed after the render, without a message: pane output,
        // a redraw asked for.
        server.pane_input(p, b"more", false);
        assert!(!server.ack_turn_is_quiet(), "pane output since");
        server.render_and_exit();
        frames(&mut server, id, &mut peer);
        server
            .clients
            .get_mut(&id)
            .unwrap()
            .status
            .request_full_redraw();
        assert!(!server.ack_turn_is_quiet(), "a redraw asked for");
        server.render_and_exit();
        frames(&mut server, id, &mut peer);
        assert!(server.ack_turn_is_quiet());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plain_frames_copy_and_diff_only_changed_rows() {
        use vtmux_core::options::{TreeId, Value};
        let (mut server, p, s, _, dir) = setup();
        server.reset_mode(p);
        server
            .model
            .options
            .set_table_value(TreeId::GlobalSession, "status", Value::Choice(0));
        let (id, mut peer) = attach_with(&mut server, s, &dir, "xterm-256color", (40, 10), &[]);
        for _ in 0..4 {
            server.render_clients();
            frames(&mut server, id, &mut peer);
        }
        let row_text = |server: &super::Server, y: usize| -> String {
            let (screen, _) = server.clients[&id].compositor.last().unwrap();
            let cols = usize::from(screen.cols);
            screen.cells[y * cols..(y + 1) * cols]
                .iter()
                .map(|c| c.text.as_str())
                .collect::<String>()
        };
        let mut want = [String::new(), String::new(), String::new()];
        for (i, letter) in ('A'..='H').enumerate() {
            let row = i % 3;
            want[row] = format!("{letter}{letter}");
            let pane = server.model.panes.get_mut(&p).unwrap();
            pane.term
                .feed(format!("\x1b[{};1H{letter}{letter}\x1b[9;1H", row + 1).as_bytes());
            server.render_clients();
            let frame = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
            assert_eq!(
                drawn_text(&frame),
                format!("{letter}{letter}"),
                "frame {i}: {frame:?}"
            );
            for (y, want) in want.iter().enumerate() {
                let text = row_text(&server, y);
                assert!(
                    text.starts_with(want.as_str()),
                    "frame {i}, row {y}: {text:?}"
                );
            }
            let (_, tags) = server.clients[&id].compositor.last().unwrap();
            assert!(
                tags.iter().all(|&t| t != 0),
                "plain frames tag every row: {tags:?}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A terminal of more than [`crate::resize::FRAME_CELLS`] cells (`stty
    /// rows 65535 cols 65535`, or a crafted Hello or Resize) is drawn in
    /// frames of at most 2048 cells a side (D-077): a 65535x65535 one
    /// would be 4.3e9 cells a frame. A smaller terminal is drawn whole, as
    /// tmux draws it, however wide. The formats and `client-resized` keep
    /// the reported size, tmux's `tty.sx`/`tty.sy` (tty.c `tty_set_size`).
    #[test]
    fn huge_terminal_frames_are_capped() {
        use crate::resize::{TEST_FRAME_CELLS, drawn_size};
        use vtmux_core::options::{TreeId, Value};
        assert_eq!(drawn_size(65535, 65535), (2048, 2048));
        assert_eq!(drawn_size(10_000, 1000), (2048, 1000));
        assert_eq!(drawn_size(2048, 2048), (2048, 2048));
        assert_eq!(drawn_size(20_000, 5), (20_000, 5));
        assert_eq!(drawn_size(65535, 64), (65535, 64));
        assert_eq!(drawn_size(0, 0), (1, 1));
        assert_eq!(drawn_size(u32::MAX, 1), (2048, 1));
        // The render path, with a cap of 100 cells (10 a side), so the
        // test stays small.
        TEST_FRAME_CELLS.set(100);
        let (mut server, _, s, _, dir) = setup();
        server.model.options.set_table_value(
            TreeId::GlobalSession,
            "status-right",
            Value::String(String::new()),
        );
        let (id, mut peer) = attach_as(&mut server, s, &dir, "xterm-256color", (65535, 3));
        // Frames this wide fill the socket: drop what it holds and ack.
        let render = |server: &mut super::Server, peer: &mut mio::net::UnixStream| {
            use std::io::Read as _;
            for _ in 0..4 {
                server.render_clients();
                let mut buf = vec![0u8; 1 << 16];
                while let Ok(1..) = peer.read(&mut buf) {}
                server.clients.get_mut(&id).unwrap().unacked.ack(u64::MAX);
            }
        };
        render(&mut server, &mut peer);
        let shown = |server: &super::Server| {
            let (last, _) = server.clients[&id].compositor.last().unwrap();
            (last.cols, last.rows, last.cells.len())
        };
        assert_eq!(shown(&server), (10, 3, 30));
        let size = |server: &super::Server| {
            let found = crate::target::Found::from_session(&server.model, s);
            let ctx = server.format_ctx(found, Some(id));
            vtmux_core::format::expand_str("#{client_width}x#{client_height}", &ctx)
        };
        assert_eq!(size(&server), "65535x3");
        server.resize_client(id, 4, 65535);
        render(&mut server, &mut peer);
        assert_eq!(shown(&server), (4, 10, 40));
        assert_eq!(size(&server), "4x65535");
        // The bottom status line is the frame's last row.
        let (last, _) = server.clients[&id].compositor.last().unwrap();
        let row = |y: usize| -> String {
            last.cells[y * 4..(y + 1) * 4]
                .iter()
                .map(|c| c.text.as_str())
                .collect()
        };
        assert!(row(9).starts_with('['), "{:?}", row(9));
        // Within the cap, the terminal's size.
        server.resize_client(id, 20, 5);
        render(&mut server, &mut peer);
        assert_eq!(shown(&server), (20, 5, 100));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A server that waited for a job (`kill-server` with one running)
    /// stops listening only as it exits, and a client refused from then on
    /// starts a fresh server on the same socket at once. That server's
    /// `tmux` shim must outlive this one: the shim goes before the socket
    /// stops listening, never with the rest of the teardown.
    /// The starting client is the server's first client (proc.c
    /// `proc_fork_and_daemon`, server.c `server_start`): a client that
    /// connects before the starter has said anything, and leaves, does not
    /// leave the fresh server with no sessions and no clients, so it does
    /// not exit (`exit-empty`) under the starter. Without the starter it
    /// would: that was the race when the starter connected after the fork.
    #[test]
    fn a_client_that_comes_and_goes_first_leaves_the_starter_a_server() {
        use super::{ClientId, Server, ServerConfig};
        use crate::server::snapshot::tests::{listener, temp_dir};
        use std::os::unix::net::UnixStream;
        let dir = temp_dir("starter");
        let early_poller = |server: &mut Server, socket: &std::path::Path| {
            let early = UnixStream::connect(socket).unwrap();
            let id = ClientId(server.next_client);
            server.accept();
            assert!(server.clients.contains_key(&id));
            drop(early);
            server.client_readable(id);
        };
        for starter in [true, false] {
            let (l, socket) = listener(&dir, "s");
            l.set_nonblocking(true).unwrap();
            let mut server = Server::new(l, socket.clone(), ServerConfig::default()).unwrap();
            let (ours, _theirs) = UnixStream::pair().unwrap();
            if starter {
                server.adopt_starter(ours).unwrap();
            }
            early_poller(&mut server, &socket);
            assert_eq!(server.should_exit(), !starter, "starter {starter}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fresh_server_keeps_its_shim_when_the_old_one_exits() {
        use super::{Server, ServerConfig};
        use crate::server::snapshot::tests::{listener, temp_dir};
        let dir = temp_dir("shim-exit");
        let (l, socket) = listener(&dir, "s");
        let mut old = Server::new(l, socket.clone(), ServerConfig::default()).unwrap();
        let link = dir.join(".s.bin").join("tmux");
        assert!(link.exists(), "{}", link.display());
        old.shutdown = true;
        old.exit_clients();
        assert!(old.listener.is_none());
        // Refused now: the next client starts a server.
        let (l, socket) = listener(&dir, "s");
        let fresh = Server::new(l, socket, ServerConfig::default()).unwrap();
        assert!(link.exists());
        drop(old);
        assert!(link.exists(), "the old server removed the fresh one's shim");
        drop(fresh);
        assert!(!link.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// SIGUSR1 makes the socket again for a server that serves on it, but
    /// one that is exiting leaves the path alone: a fresh server may be
    /// listening there already.
    #[test]
    fn an_exiting_server_does_not_take_its_socket_back() {
        use super::{Server, ServerConfig};
        use crate::server::snapshot::tests::{listener, temp_dir};
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::UnixStream;
        let dir = temp_dir("usr1-exit");
        let (l, socket) = listener(&dir, "s");
        let mut old = Server::new(l, socket.clone(), ServerConfig::default()).unwrap();
        std::fs::remove_file(&socket).unwrap();
        old.recreate_socket();
        assert!(UnixStream::connect(&socket).is_ok(), "serving: made again");

        old.begin_shutdown();
        assert!(old.listener.is_none());
        let (fresh, _) = listener(&dir, "s");
        fresh.set_nonblocking(true).unwrap();
        let inode = std::fs::metadata(&socket).unwrap().ino();
        old.recreate_socket();
        assert!(old.listener.is_none());
        assert_eq!(std::fs::metadata(&socket).unwrap().ino(), inode);
        let _client = UnixStream::connect(&socket).unwrap();
        assert!(fresh.accept().is_ok(), "the fresh server is reached");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// xorshift64: the same steps for a seed on every host.
    struct Steps(u64);

    impl Steps {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % u64::try_from(n.max(1)).unwrap()).unwrap()
        }
    }

    /// One client of [`every_client_shows_what_a_full_redraw_shows`]: its
    /// socket, the terminal that reads its frames and how many more turns
    /// it leaves them unread.
    struct Watched {
        id: super::ClientId,
        peer: mio::net::UnixStream,
        term: vtmux_vt::PaneTerm,
        lag: usize,
    }

    /// One loop turn's drawing part ([`super::Server::run`]).
    fn draw_turn(server: &mut super::Server) {
        server.check_window_resizes();
        server.drain_events();
        server.cmdq_process();
        server.apply_redraws();
        server.switch_resizes();
        server.render_and_exit();
        server.send_pane_resizes();
    }

    /// What an agent TUI (`scripts/agent_tui.py`, pi's renderer) writes to
    /// a `cols` x `rows` pane: changed rows rewritten under synchronized
    /// output (`?2026h` ... `?2026l`, now and then never ended), and now
    /// and then the whole screen after `ESC[2J` outside it, as after a
    /// SIGWINCH.
    fn agent_frame(steps: &mut Steps, n: &mut usize, (cols, rows): (u16, u16)) -> Vec<u8> {
        use std::fmt::Write as _;
        let mut b = String::new();
        let full = steps.below(6) == 0;
        if full {
            b.push_str("\x1b[?1049h\x1b[?7l\x1b[2J\x1b[H\x1b[?25l");
        }
        let sync = steps.below(5) != 0;
        if sync {
            b.push_str("\x1b[?2026h");
        }
        let lines: Vec<usize> = if full {
            (1..=usize::from(rows)).collect()
        } else {
            (0..=steps.below(3))
                .map(|_| 1 + steps.below(usize::from(rows)))
                .collect()
        };
        for y in lines {
            *n += 1;
            let text = format!("r{y} n{n} {}", "x".repeat(steps.below(usize::from(cols))));
            let text: String = text.chars().take(usize::from(cols) - 1).collect();
            let _ = write!(
                b,
                "\x1b[{y};1H\x1b[2K\x1b[38;2;205;214;220m{text}\x1b[0m\x1b]8;;\x07"
            );
        }
        if sync && steps.below(6) != 0 {
            let _ = write!(b, "\x1b[{};3H\x1b[?25l\x1b[?2026l", rows.max(2) - 1);
        }
        b.into_bytes()
    }

    /// Two or three clients (alike, of other sizes, attached late, some
    /// leaving) on busy agent TUIs in four panes, on sessions that show
    /// one window through a group and a link, with window switches,
    /// resizes, zoom, copy mode, messages, terminal replies, option
    /// changes, synchronized output that ends, times out or is cut across
    /// reads, hidden panes' views released, and clients that fall behind
    /// (their frames unread for turns, so deferred and blocked): every
    /// client's terminal, which takes only diffs and frames shared with
    /// other clients ([`crate::render::share`]), ends up showing what a full
    /// redraw of it (`refresh-client`) shows. The status row is left out:
    /// tmux too leaves another window's flags there stale until the next
    /// status redraw (`server_redraw_window`, server-fn.c:119-129, redraws
    /// only the clients whose current window it is).
    #[test]
    #[expect(clippy::too_many_lines, reason = "one random script")]
    fn every_client_shows_what_a_full_redraw_shows() {
        use std::time::{Duration, Instant};
        let sizes = [(40, 12), (40, 12), (40, 12), (30, 9), (50, 14)];
        let sessions = ["a", "a", "a", "b", "g"];
        // More for a deeper look: VTMUX_FULL_REDRAW_SEEDS=3000 (release).
        let seeds: u64 = std::env::var("VTMUX_FULL_REDRAW_SEEDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(32);
        for seed in 0..seeds {
            let mut steps = Steps(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let (mut server, _, s, dir) = share_server(&format!("full{seed}"));
            let top = seed % 2 == 1;
            let mut setup: Vec<&[&str]> = vec![
                &["set", "-g", "status-right", "R"],
                &["splitw", "-t", "a:w", "cat", "-"],
                &["splitw", "-t", "a:w", "cat", "-"],
                &["splitw", "-t", "a:w", "cat", "-"],
                &["select-layout", "-t", "a:w", "tiled"],
                &["neww", "-d", "-t", "a:", "-n", "two", "cat", "-"],
                &["splitw", "-t", "a:two", "cat", "-"],
                &["new", "-d", "-s", "b", "-n", "bw", "cat", "-"],
                &["link-window", "-s", "a:two", "-t", "b:"],
                &["new", "-d", "-t", "a", "-s", "g"],
                &["bind", "-n", "F12", "select-pane"],
            ];
            if top {
                setup.extend([
                    &["set", "-g", "status-position", "top"][..],
                    &["set", "-g", "pane-border-status", "top"],
                    &["setw", "-g", "aggressive-resize", "on"],
                ]);
            }
            for words in setup {
                run_words(&mut server, &dir, words);
            }
            let attach = |server: &mut super::Server, (cols, rows): (u16, u16), name: &str| {
                let target = server
                    .model
                    .sessions
                    .iter()
                    .find(|(_, x)| x.name == name)
                    .map_or(s, |(id, _)| *id);
                let size = (u32::from(cols), u32::from(rows));
                let (id, peer) = attach_as(server, target, &dir, "xterm-256color", size);
                Watched {
                    id,
                    peer,
                    term: vtmux_vt::PaneTerm::new(cols, rows, 0),
                    lag: 0,
                }
            };
            let mut clients = vec![attach(&mut server, (40, 12), "a")];
            let mut answered: Vec<&[u8]> = Vec::new();
            let mut written = 0;
            // The rest of a frame a pane read cut in two.
            let mut unread: Vec<(super::PaneId, Vec<u8>)> = Vec::new();
            for _ in 0..150 {
                if steps.below(2) == 0 {
                    for (p, rest) in std::mem::take(&mut unread) {
                        server.pane_input(p, &rest, false);
                    }
                }
                let panes: Vec<super::PaneId> = server.model.panes.keys().copied().collect();
                let c = steps.below(clients.len());
                let id = clients[c].id;
                let session = sessions[steps.below(sessions.len())];
                match steps.below(24) {
                    0..=5 => {
                        let p = panes[steps.below(panes.len())];
                        let t = &server.model.panes[&p].term;
                        let bytes = agent_frame(&mut steps, &mut written, (t.cols(), t.rows()));
                        let flood = steps.below(3) == 0;
                        if steps.below(2) == 0 {
                            let cut = steps.below(bytes.len());
                            unread.push((p, bytes[cut..].to_vec()));
                            server.pane_input(p, &bytes[..cut], flood);
                        } else {
                            server.pane_input(p, &bytes, flood);
                        }
                    }
                    6 => run_words(&mut server, &dir, &["next-window", "-t", session]),
                    7 if clients.len() < 3 => {
                        let size = sizes[steps.below(sizes.len())];
                        clients.push(attach(&mut server, size, session));
                        let id = clients[clients.len() - 1].id;
                        for reply in &answered {
                            let _ = server.on_client_input(id, reply);
                        }
                    }
                    8 => {
                        let (cols, rows) = sizes[steps.below(sizes.len())];
                        server.resize_client(id, u32::from(cols), u32::from(rows));
                        clients[c].term.resize(cols, rows);
                    }
                    9 if c > 0 => {
                        server.detach_client(id, false);
                        clients.remove(c);
                    }
                    10 => run_words(&mut server, &dir, &["select-pane", "-t", "a:.+"]),
                    11 => run_words(&mut server, &dir, &["resize-pane", "-Z", "-t", session]),
                    12 => server.sync_timers(Instant::now() + Duration::from_secs(2)),
                    13 => server.release_hidden_screens(Instant::now() + Duration::from_secs(2)),
                    14 => {
                        let replies: [&[u8]; 7] = [
                            b"\x1b[?2026;2$y",
                            b"\x1b[?62;22c",
                            b"\x1b[>1;10;0c",
                            b"\x1bP>|ghostty 1.2.0\x1b\\",
                            b"\x1b]11;rgb:0000/0000/0000\x1b\\",
                            b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
                            b"\x1b[?997;1n",
                        ];
                        // Every client's terminal is of one kind: each answers
                        // alike, a client attached later as soon as it can.
                        let reply = replies[steps.below(replies.len())];
                        answered.push(reply);
                        for w in &clients {
                            let _ = server.on_client_input(w.id, reply);
                        }
                    }
                    15 => {
                        let _ = server.on_client_input(id, b"\x1b[24~");
                    }
                    16 => {
                        let value = steps.below(1000).to_string();
                        run_words(&mut server, &dir, &["set", "-g", "@x", &value]);
                    }
                    17 => server.status_redraw_client(id),
                    18 => {
                        let flags = crate::render::status::MessageFlags::default();
                        server.status_message(id, "m".into(), Some(0), flags);
                    }
                    19 => server.clients.get_mut(&id).unwrap().status.clear_message(),
                    // Copy mode's position indicator is drawn for its
                    // client: a window in it shares no drawing.
                    20 if steps.below(4) == 0 => {
                        run_words(&mut server, &dir, &["copy-mode", "-t", session]);
                    }
                    20 | 21 => {
                        run_words(&mut server, &dir, &["send", "-X", "-t", session, "cancel"]);
                    }
                    _ => {}
                }
                draw_turn(&mut server);
                for w in &mut clients {
                    if w.lag > 0 {
                        w.lag -= 1;
                    } else if steps.below(20) == 0 {
                        w.lag = steps.below(12);
                    } else {
                        w.term.feed(&frames(&mut server, w.id, &mut w.peer));
                    }
                }
            }
            // Every pane's output read and its update ended, every message
            // gone, every client caught up.
            for (p, rest) in std::mem::take(&mut unread) {
                server.pane_input(p, &rest, false);
            }
            for p in server.model.panes.keys().copied().collect::<Vec<_>>() {
                server.pane_input(p, b"\x1b[?2026l", false);
            }
            for w in &clients {
                server
                    .clients
                    .get_mut(&w.id)
                    .unwrap()
                    .status
                    .clear_message();
            }
            for _ in 0..3 {
                if let Some(due) = clients
                    .iter()
                    .filter_map(|w| server.clients.get(&w.id)?.compositor.due())
                    .max()
                {
                    let wait = due.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
                draw_turn(&mut server);
                for w in &mut clients {
                    w.term.feed(&frames(&mut server, w.id, &mut w.peer));
                }
            }
            let rows = |t: &vtmux_vt::PaneTerm| {
                let s = vtmux_vt::snapshot(t);
                let mut rows: Vec<String> = s
                    .cells
                    .chunks(usize::from(s.cols))
                    // An erased cell looks as a space does.
                    .map(|r| {
                        r.iter()
                            .map(|c| {
                                if c.text.is_empty() {
                                    " "
                                } else {
                                    c.text.as_str()
                                }
                            })
                            .collect()
                    })
                    .collect();
                if top {
                    rows.remove(0);
                } else {
                    rows.pop();
                }
                rows
            };
            for (i, w) in clients.iter_mut().enumerate() {
                let shown = rows(&w.term);
                // refresh-client (commands/refresh_client.rs): the terminal
                // is drawn whole, from nothing.
                server
                    .clients
                    .get_mut(&w.id)
                    .unwrap()
                    .compositor
                    .invalidate();
                server.redraw_client(w.id);
                draw_turn(&mut server);
                let (cols, height) = (w.term.cols(), w.term.rows());
                let mut fresh = vtmux_vt::PaneTerm::new(cols, height, 0);
                // On the alternate screen, as attach left it (`smcup`).
                fresh.feed(b"\x1b[?1049h");
                let full = frames(&mut server, w.id, &mut w.peer);
                fresh.feed(&full);
                w.term.feed(&full);
                assert_eq!(shown, rows(&fresh), "seed {seed}, client {i}");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn set_option_diffs_instead_of_redrawing_unchanged_pane_rows() {
        use crate::server::snapshot::tests::run;
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
        };
        let (mut server, p, s, _, dir) = setup();
        // Leave the copy-mode `setup()` starts in so `pane_input` renders.
        server.model.panes.get_mut(&p).unwrap().modes.clear();
        let (id, mut peer) = attach_test_client(&mut server, s, &dir);
        server.pane_input(p, b"hello-pane-body\r\nsecond-line", false);
        ok(
            run(&mut server, &dir, &["set-option", "-gq", "@tag", "initial"]),
            "set @tag initial",
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "status-right", "#{@tag}"],
            ),
            "set status-right",
        );
        let mut warmup = String::new();
        for _ in 0..3 {
            server.render_clients();
            warmup.push_str(&String::from_utf8(frames(&mut server, id, &mut peer)).unwrap());
        }
        assert!(
            warmup.contains("hello-pane-body") && warmup.contains("second-line"),
            "pane body must be drawn before diff check: {warmup:?}"
        );

        // Updating a user option shown in the status line must update the
        // status line without re-emitting unchanged pane rows.
        ok(
            run(&mut server, &dir, &["set-option", "-gq", "@tag", "updated"]),
            "set @tag updated",
        );
        server.render_clients();
        let diff = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert!(diff.contains("updated"), "status update emitted: {diff:?}");
        assert!(
            !diff.contains("hello-pane-body") && !diff.contains("second-line"),
            "unchanged pane rows must not be redrawn: {diff:?}"
        );

        // Updating an unused user option must emit nothing at all.
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-gq", "@unused", "value"],
            ),
            "set @unused",
        );
        server.render_clients();
        assert_eq!(
            frames(&mut server, id, &mut peer),
            b"",
            "no visible change should emit an empty frame"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn set_option_format_and_if_read_intact_options() {
        use crate::server::snapshot::tests::run;
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
            out
        };
        let (mut server, _p, _s, _, dir) = setup();

        // 1. `pane-base-index` must be visible to `set -gF` via `Model::pane_index`.
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-base-index", "5"],
            ),
            "set pane-base-index 5",
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-gF", "@i", "#{pane_index}"],
            ),
            "set -gF @i",
        );
        let out = ok(
            run(&mut server, &dir, &["show-options", "-gv", "@i"]),
            "show @i",
        );
        assert!(out.contains("5\n"), "expected @i == 5, got: {out:?}");

        // 2. `synchronize-panes` must be visible to `set -gF` via `Model::pane_synchronized`.
        ok(
            run(
                &mut server,
                &dir,
                &["set-window-option", "synchronize-panes", "on"],
            ),
            "setw synchronize-panes on",
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-gF", "@s", "#{pane_synchronized}"],
            ),
            "set -gF @s",
        );
        let out = ok(
            run(&mut server, &dir, &["show-options", "-gv", "@s"]),
            "show @s",
        );
        assert!(out.contains("1\n"), "expected @s == 1, got: {out:?}");

        // 3. `#{P:#{pane_index},}` iterates panes through `ctx.panes()` and must
        //    read the real `pane-base-index` (5) rather than 0: with `-d`,
        //    pane 5 stays active (empty branch) and pane 6 is inactive -> "6".
        ok(
            run(&mut server, &dir, &["split-window", "-d", "-v", "-E"]),
            "split-window -d -v -E",
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-gF", "@p", "#{P:#{pane_index},}"],
            ),
            "set -gF @p",
        );
        let out = ok(
            run(&mut server, &dir, &["show-options", "-gv", "@p"]),
            "show @p",
        );
        assert!(out.contains("6\n"), "expected @p == 6, got: {out:?}");

        // 4. `%if` inside a hook/command value expands through `GlobalEnv::expand`
        //    and must see the real options store (not a swapped-in dummy).
        ok(
            run(&mut server, &dir, &["set-option", "-g", "@flag", "1"]),
            "set @flag 1",
        );
        ok(
            run(
                &mut server,
                &dir,
                &[
                    "set-hook",
                    "-g",
                    "after-new-session",
                    "%if '#{@flag}'\nset-option -g @from_hook yes\n%else\nset-option -g @from_hook no\n%endif",
                ],
            ),
            "set-hook with %if",
        );
        let out = ok(
            run(&mut server, &dir, &["show-hooks", "-g"]),
            "show-hooks -g",
        );
        assert!(
            out.contains("@from_hook yes") && !out.contains("@from_hook no"),
            "hook %if should take the true branch: {out:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn customize_mode_prompt_if_sees_intact_options_default_and_non_default() {
        use crate::server::snapshot::tests::run;
        use vtmux_core::options::{ArrayKey, TreeId};
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
            out
        };
        let (mut server, p, s, _, dir) = setup();
        let w = server.model.panes[&p].window;
        let found = crate::target::Found {
            session: Some(s),
            window: Some(w),
            pane: Some(p),
            ..Default::default()
        };

        // 1. Default option value: `status-position` defaults to `bottom`.
        //    `prepare_from_prompt` via `commit_with_option_host` must see the
        //    real options store (not an empty swapped-in store).
        let default_hook = "%if #{==:#{status-position},bottom}\nset-option -g @cust_def yes\n%else\nset-option -g @cust_def no\n%endif";
        crate::commands::set_option::commit_with_option_host(&mut server, found, |o, h| {
            o.prepare_from_prompt(
                TreeId::GlobalSession,
                "after-new-session",
                Some(&ArrayKey::Index(0)),
                default_hook,
                h,
            )
        })
        .expect("customize set_from_prompt with default status-position");
        let out = ok(
            run(&mut server, &dir, &["show-hooks", "-g"]),
            "show-hooks -g (default)",
        );
        assert!(
            out.contains("@cust_def yes") && !out.contains("@cust_def no"),
            "customize %if should see default status-position=bottom: {out:?}"
        );

        // 2. Non-default option value: change `status-position` to `top` and
        //    set a user option `@cust_flag`, then verify customize mode sees both.
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "status-position", "top"],
            ),
            "set status-position top",
        );
        ok(
            run(&mut server, &dir, &["set-option", "-g", "@cust_flag", "1"]),
            "set @cust_flag 1",
        );
        let non_default_hook = "%if #{&&:#{==:#{status-position},top},#{@cust_flag}}\nset-option -g @cust_nondef yes\n%else\nset-option -g @cust_nondef no\n%endif";
        crate::commands::set_option::commit_with_option_host(&mut server, found, |o, h| {
            o.prepare_from_prompt(
                TreeId::GlobalSession,
                "after-new-session",
                Some(&ArrayKey::Index(1)),
                non_default_hook,
                h,
            )
        })
        .expect("customize set_from_prompt with non-default options");
        let out = ok(
            run(&mut server, &dir, &["show-hooks", "-g"]),
            "show-hooks -g (non-default)",
        );
        assert!(
            out.contains("@cust_nondef yes") && !out.contains("@cust_nondef no"),
            "customize %if should see non-default status-position=top and @cust_flag=1: {out:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn user_option_in_status_left_triggers_full_redraw() {
        use crate::server::snapshot::tests::run;
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
        };
        let (mut server, p, s, _, dir) = setup();
        server.model.panes.get_mut(&p).unwrap().modes.clear();
        let (id, mut peer) = attach_test_client(&mut server, s, &dir);
        ok(
            run(&mut server, &dir, &["set-option", "-g", "@left", "first"]),
            "set @left first",
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "status-left", "#{@left}"],
            ),
            "set status-left",
        );
        for _ in 0..3 {
            server.render_clients();
            let _ = frames(&mut server, id, &mut peer);
        }

        ok(
            run(&mut server, &dir, &["set-option", "-g", "@left", "second"]),
            "set @left second",
        );
        server.render_clients();
        let diff = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert!(
            diff.contains("second"),
            "updating @left referenced in status-left must redraw: {diff:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resize_options_recalculate_sizes_with_two_clients() {
        use crate::server::snapshot::tests::run;
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
        };
        let (mut server, p, s, _, dir) = setup();
        let w = server.model.panes[&p].window;
        let (c1, _p1) = attach_as(&mut server, s, &dir, "xterm-256color", (40, 12));
        let (_c2, _p2) = attach_as(&mut server, s, &dir, "xterm-256color", (80, 24));

        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "window-size", "smallest"],
            ),
            "window-size smallest",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (40, 11)
        );

        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "window-size", "largest"],
            ),
            "window-size largest",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (80, 23)
        );

        // `status off` reclaims the status row.
        ok(
            run(&mut server, &dir, &["set-option", "-g", "status", "off"]),
            "status off",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (80, 24)
        );

        ok(
            run(&mut server, &dir, &["set-option", "-g", "status", "on"]),
            "status on",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (80, 23)
        );

        // Add a second session linked to `w` plus a second window, move c1
        // (40x12) onto that second window while c2 (80x24) stays on `w`: under
        // `window-size smallest` + `aggressive-resize on`, `w` sizes to c2
        // (80x23) because only c2 has `w` as its current window.
        let sess_name = server.model.sessions[&s].name.clone();
        ok(
            run(
                &mut server,
                &dir,
                &["new-session", "-d", "-s", "s2", "-t", &sess_name],
            ),
            "new-session -t",
        );
        ok(
            run(&mut server, &dir, &["new-window", "-t", "s2", "cat"]),
            "new-window -t s2",
        );
        let s2 = server.model.by_name["s2"];
        server.clients.get_mut(&c1).unwrap().attached = Some(s2);

        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "window-size", "smallest"],
            ),
            "window-size smallest again",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (40, 11)
        );

        ok(
            run(
                &mut server,
                &dir,
                &["set-window-option", "-g", "aggressive-resize", "on"],
            ),
            "aggressive-resize on",
        );
        server.check_window_resizes();
        assert_eq!(
            (server.model.windows[&w].sx(), server.model.windows[&w].sy()),
            (80, 23)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fix_panes_options_update_pane_geometry_and_borderless() {
        use crate::server::snapshot::tests::run;
        let ok = |out: String, what: &str| {
            assert!(out.contains("--exit Some(0)--"), "{what} failed: {out:?}");
        };
        let (mut server, p, _s, _, dir) = setup();
        let w = server.model.panes[&p].window;
        let base_width = server.model.panes[&p].rect.sx;
        let base_height = server.model.panes[&p].rect.sy;

        // `pane-border-status top` reserves one row for the border.
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-border-status", "top"],
            ),
            "pane-border-status top",
        );
        assert_eq!(server.model.panes[&p].rect.sy, base_height - 1);
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-border-status", "off"],
            ),
            "pane-border-status off",
        );
        assert_eq!(server.model.panes[&p].rect.sy, base_height);

        // `pane-scrollbars on` reserves columns for the scrollbar.
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-scrollbars", "on"],
            ),
            "pane-scrollbars on",
        );
        assert!(
            server.model.panes[&p].rect.sx < base_width,
            "scrollbar should narrow pane: {} vs {base_width}",
            server.model.panes[&p].rect.sx
        );
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-scrollbars-position", "left"],
            ),
            "pane-scrollbars-position left",
        );
        assert!(server.model.panes[&p].rect.sx < base_width);
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-scrollbars", "off"],
            ),
            "pane-scrollbars off",
        );
        assert_eq!(server.model.panes[&p].rect.sx, base_width);

        // `pane-border-lines none` updates `sync_borderless` for floating panes.
        ok(run(&mut server, &dir, &["new-pane", "-E"]), "new-pane -E");
        let fp = server.model.windows[&w].active();
        assert_ne!(fp, p);
        assert!(!server.model.windows[&w].layout.borderless.contains(&fp));
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-border-lines", "none"],
            ),
            "pane-border-lines none",
        );
        assert!(server.model.windows[&w].layout.borderless.contains(&fp));
        ok(
            run(
                &mut server,
                &dir,
                &["set-option", "-g", "pane-border-lines", "single"],
            ),
            "pane-border-lines single",
        );
        assert!(!server.model.windows[&w].layout.borderless.contains(&fp));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn default_terminal_option_reencodes_italics_on_attached_clients() {
        use crate::server::snapshot::tests::run;
        let (mut server, p, s, _, dir) = setup();
        server.model.panes.get_mut(&p).unwrap().modes.clear();
        let (id, mut peer) = attach_test_client(&mut server, s, &dir);
        server.pane_input(p, b"\x1b[3mitalic-word\x1b[0m", false);
        let mut initial = String::new();
        for _ in 0..3 {
            server.render_clients();
            initial.push_str(&String::from_utf8(frames(&mut server, id, &mut peer)).unwrap());
        }
        assert!(
            initial.contains("italic-word") && initial.contains("\x1b[3m"),
            "initial frame should emit SGR 3 italics: {initial:?}"
        );

        let out = run(
            &mut server,
            &dir,
            &["set-option", "-g", "default-terminal", "screen-256color"],
        );
        assert!(
            out.contains("--exit Some(0)--"),
            "set-option failed: {out:?}"
        );
        server.render_clients();
        let redrawn = String::from_utf8(frames(&mut server, id, &mut peer)).unwrap();
        assert!(
            redrawn.contains("italic-word") && redrawn.contains("\x1b[7m"),
            "changing default-terminal to screen-256color must re-emit italics as standout: {redrawn:?}"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A configured debug log records the key, the binding match and the
    /// command dispatch for one keystroke (GitHub issue #9).
    #[test]
    fn debug_log_records_key_binding_and_dispatch() {
        use super::snapshot::tests as st;
        use super::*;
        let dir = st::temp_dir("dlog-keys");
        let log_path = dir.join("debug.log");
        let (l, socket) = st::listener(&dir, "a");
        let config = ServerConfig {
            debug_log: Some(log_path.clone()),
            ..ServerConfig::default()
        };
        let mut server = Server::new(l, socket, config).unwrap();
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        // Rebind F5 to a readonly command that is safe to dispatch.
        st::ok(
            &mut server,
            &dir,
            &[
                "bind",
                "-n",
                "F5",
                "display-message",
                "hi",
                "\\;",
                "refresh-client",
            ],
        );
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);
        let key = crate::keys::Key {
            base: crate::keys::Base::Named(crate::keys::Named::F(5)),
            ctrl: false,
            meta: false,
            shift: false,
            esc_prefix: false,
        };
        server.handle_key0(
            term,
            crate::key_dispatch::KeyKind::Key(key, b"\x1b[15~".to_vec()),
            None,
        );
        server.cmdq_process();
        // The prefix key returns before any binding is looked up.
        let prefix = crate::keys::Key {
            base: crate::keys::Base::Char('b'),
            ctrl: true,
            meta: false,
            shift: false,
            esc_prefix: false,
        };
        server.handle_key0(
            term,
            crate::key_dispatch::KeyKind::Key(prefix, b"\x02".to_vec()),
            None,
        );
        server.cmdq_process();
        // Flush: drop the log so BufWriter writes out.
        drop(server.debug_log.take());
        let body = std::fs::read_to_string(&log_path).unwrap();
        assert!(body.contains("key "), "no key entry: {body}");
        assert!(body.contains("bind "), "no bind entry: {body}");
        let dispatch = body.lines().find(|l| l.contains(" dispatch "));
        assert!(
            dispatch.is_some_and(|l| l.ends_with("commands=display-message,refresh-client")),
            "no dispatch entry with the command names: {body}"
        );
        assert!(
            body.lines()
                .any(|l| l.contains(" prefix client=") && l.ends_with("table=root -> prefix")),
            "no prefix switch entry: {body}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// SIGUSR2 toggles the debug log: after a toggle-off, further key
    /// events leave no new lines; after a toggle-on, they do again.
    #[test]
    fn debug_log_toggle_silences_and_resumes() {
        use super::snapshot::tests as st;
        use super::*;
        let dir = st::temp_dir("dlog-toggle");
        let log_path = dir.join("debug.log");
        let (l, socket) = st::listener(&dir, "a");
        let config = ServerConfig {
            debug_log: Some(log_path.clone()),
            ..ServerConfig::default()
        };
        let mut server = Server::new(l, socket, config).unwrap();
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);
        let send = |server: &mut Server| {
            let key = crate::keys::Key {
                base: crate::keys::Base::Char('q'),
                ctrl: false,
                meta: false,
                shift: false,
                esc_prefix: false,
            };
            server.handle_key0(
                term,
                crate::key_dispatch::KeyKind::Key(key, b"q".to_vec()),
                None,
            );
            server.cmdq_process();
        };
        send(&mut server);
        // SIGUSR2: disable.
        server.toggle_debug_log();
        assert!(!server.debug_log.as_ref().unwrap().enabled());
        send(&mut server);
        // SIGUSR2: enable.
        server.toggle_debug_log();
        send(&mut server);
        drop(server.debug_log.take());
        let body = std::fs::read_to_string(&log_path).unwrap();
        let key_lines = body.lines().filter(|l| l.contains("key ")).count();
        assert_eq!(
            key_lines, 2,
            "expected 2 key lines (toggle hid the middle one): {body}"
        );
        assert!(body.contains("debug-log disabled"), "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Default: no debug log configured, no file written, SIGUSR2 is a
    /// no-op (matches the pre-existing behaviour the `cli.rs`,
    /// `attach.rs`, `control.rs` and `upgrade.rs` tests depend on).
    #[test]
    fn debug_log_off_by_default_creates_no_file() {
        use super::snapshot::tests as st;
        let dir = st::temp_dir("dlog-off");
        let mut server = st::server(&dir);
        assert!(server.debug_log.is_none());
        server.toggle_debug_log();
        assert!(server.debug_log.is_none());
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);
        let key = crate::keys::Key {
            base: crate::keys::Base::Char('q'),
            ctrl: false,
            meta: false,
            shift: false,
            esc_prefix: false,
        };
        server.handle_key0(
            term,
            crate::key_dispatch::KeyKind::Key(key, b"q".to_vec()),
            None,
        );
        // Nothing like vtmux-server-*.log appears in dir.
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.ends_with(".log"),
                "unexpected log file: {}",
                entry.path().display()
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn wait_file_bytes(path: &std::path::Path, pred: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let bytes = std::fs::read(path).unwrap_or_default();
            if pred(&bytes) {
                return bytes;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting on {}; got {:?}",
                path.display(),
                String::from_utf8_lossy(&bytes)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_path_exists(path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A later read during bracketed paste containing `tail ESC[201~` plus a
    /// bound key must paste `tail`, end paste at `ESC[201~`, and execute the
    /// binding for the trailing key rather than pasting it. Also verifies
    /// `cmd_number` advances by the number of merged keys.
    #[test]
    fn merged_paste_tail_end_marker_then_bound_key_runs_binding() {
        use super::snapshot::tests as st;
        let dir = st::temp_dir("paste-tail-bind");
        let ready = dir.join("ready");
        let out = dir.join("out");
        let script = format!(
            "stty raw -echo; : > '{}'; exec cat > '{}'",
            ready.display(),
            out.display()
        );
        let mut server = st::server(&dir);
        let path_env = std::env::var("PATH").unwrap_or_default();
        st::ok(
            &mut server,
            &dir,
            &["set-environment", "-g", "PATH", &path_env],
        );
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "sh", "-c", &script],
        );
        st::ok(
            &mut server,
            &dir,
            &["bind-key", "-n", "x", "set-option", "-g", "@bound", "ran"],
        );
        wait_path_exists(&ready);
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);

        // Read 1: paste start + head.
        server.on_client_input(term, b"\x1b[200~head").unwrap();
        assert!(server.clients[&term].pasting);
        assert!(server.cmdq.queue_empty(Some(term)));

        // Read 2: pure paste body (merged fast path).
        let before_cmd_num = server.cmd_number;
        server.on_client_input(term, b"body1234").unwrap();
        assert_eq!(server.cmd_number, before_cmd_num.wrapping_add(8));
        assert!(server.clients[&term].pasting);

        // Read 3: tail + paste end + bound key `x` + sentinel `.` in one read.
        server.on_client_input(term, b"tail\x1b[201~x.").unwrap();
        assert!(!server.clients[&term].pasting);

        let shown = st::run(&mut server, &dir, &["show-options", "-gv", "@bound"]);
        assert!(shown.contains("\nran\n"), "binding did not run: {shown}");

        let got = wait_file_bytes(&out, |b| b.ends_with(b"."));
        assert_eq!(got, b"headbody1234tail.");

        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A mouse report sitting mid-paste in the same read must preserve exact
    /// byte ordering: prefix keys, then the mouse report, then suffix keys.
    #[test]
    fn merged_paste_mid_paste_mouse_report_preserves_order() {
        use super::snapshot::tests as st;
        let dir = st::temp_dir("paste-mid-mouse");
        let ready = dir.join("ready");
        let out = dir.join("out");
        let script = format!(
            "stty raw -echo; : > '{}'; exec cat > '{}'",
            ready.display(),
            out.display()
        );
        let mut server = st::server(&dir);
        let path_env = std::env::var("PATH").unwrap_or_default();
        st::ok(
            &mut server,
            &dir,
            &["set-environment", "-g", "PATH", &path_env],
        );
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "sh", "-c", &script],
        );
        st::ok(&mut server, &dir, &["set-option", "-g", "mouse", "on"]);
        wait_path_exists(&ready);
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);

        // Read 1: enter paste mode.
        server.on_client_input(term, b"\x1b[200~AA").unwrap();
        assert!(server.clients[&term].pasting);
        assert!(server.cmdq.queue_empty(Some(term)));

        // Read 2: prefix keys + SGR mouse report + suffix keys + end + sentinel.
        server
            .on_client_input(term, b"BB\x1b[<0;1;1MCC\x1b[201~!")
            .unwrap();
        assert!(!server.clients[&term].pasting);

        let got = wait_file_bytes(&out, |b| b.ends_with(b"!"));
        assert_eq!(got, b"AABB\x1b[<0;1;1MCC!");

        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Merged paste still respects `synchronize-panes`, per-pane mode 2004
    /// (bracketed paste markers), and copy-mode discard.
    #[test]
    fn merged_paste_respects_sync_panes_mode_2004_and_copy_mode() {
        use super::snapshot::tests as st;
        let dir = st::temp_dir("paste-sync-2004-copy");
        let ready1 = dir.join("ready1");
        let ready2 = dir.join("ready2");
        let out1 = dir.join("out1");
        let out2 = dir.join("out2");
        let script1 = format!(
            "stty raw -echo; : > '{}'; exec cat > '{}'",
            ready1.display(),
            out1.display()
        );
        let script2 = format!(
            "stty raw -echo; : > '{}'; exec cat > '{}'",
            ready2.display(),
            out2.display()
        );
        let mut server = st::server(&dir);
        let path_env = std::env::var("PATH").unwrap_or_default();
        st::ok(
            &mut server,
            &dir,
            &["set-environment", "-g", "PATH", &path_env],
        );
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "sh", "-c", &script1],
        );
        st::ok(
            &mut server,
            &dir,
            &["split-window", "-t", "s", "sh", "-c", &script2],
        );
        st::ok(
            &mut server,
            &dir,
            &["set-window-option", "-t", "s", "synchronize-panes", "on"],
        );
        wait_path_exists(&ready1);
        wait_path_exists(&ready2);

        // Enable mode 2004 only on the active pane (pane 2); leave pane 1 without it.
        let (term, _peer) = st::attach(&mut server, &dir, "s", &[]);
        let active_pane = server.client_pane(term).unwrap();
        server.pane_input(active_pane, b"\x1b[?2004h", false);
        assert!(server.model.panes[&active_pane].term.bracketed_paste());

        server.on_client_input(term, b"\x1b[200~one").unwrap();
        server.on_client_input(term, b"two").unwrap();
        server.on_client_input(term, b"three\x1b[201~.").unwrap();

        let got2 = wait_file_bytes(&out2, |b| b.ends_with(b"."));
        let got1 = wait_file_bytes(&out1, |b| b.ends_with(b"."));
        assert_eq!(got2, b"\x1b[200~onetwothree\x1b[201~.");
        assert_eq!(got1, b"onetwothree.");

        // Enter copy-mode on the active pane: pasted `q` must be discarded
        // and leave copy-mode active, then unpasted `q` exits copy-mode.
        st::ok(&mut server, &dir, &["copy-mode", "-t", "s"]);
        assert!(!server.model.panes[&active_pane].modes.is_empty());
        server.on_client_input(term, b"\x1b[200~").unwrap();
        server.on_client_input(term, b"qqq").unwrap();
        server.on_client_input(term, b"\x1b[201~").unwrap();
        assert!(
            !server.model.panes[&active_pane].modes.is_empty(),
            "pasted q must not exit copy-mode"
        );
        server.on_client_input(term, b"q,").unwrap();
        assert!(server.model.panes[&active_pane].modes.is_empty());

        let got2 = wait_file_bytes(&out2, |b| b.ends_with(b","));
        let got1 = wait_file_bytes(&out1, |b| b.ends_with(b","));
        assert_eq!(got2, b"\x1b[200~onetwothree\x1b[201~.,");
        assert_eq!(got1, b"onetwothree.,");

        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A bystander client viewing a different window/session is skipped
    /// before drawing on a pane-output-only turn, while a client viewing
    /// the dirty window still receives the new output.
    #[test]
    fn bystander_render_skips_client_on_other_window() {
        let (mut server, p0, s0, dir) = share_server("bystander-skip");
        run_words(&mut server, &dir, &["set", "-g", "status", "off"]);
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "other"]);
        let s1 = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "other")
            .unwrap()
            .id;
        let (c_active, mut peer_active) = attach_test_client(&mut server, s0, &dir);
        let (c_bystander, mut peer_bystander) = attach_test_client(&mut server, s1, &dir);
        for _ in 0..4 {
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c_active, &mut peer_active);
            frames(&mut server, c_bystander, &mut peer_bystander);
        }
        let skipped_active_before = server.clients[&c_active]
            .window_cache
            .bystander_skipped
            .get();
        let skipped_bystander_before = server.clients[&c_bystander]
            .window_cache
            .bystander_skipped
            .get();

        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p0, b"HELLO", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();

        let active_frame =
            String::from_utf8(frames(&mut server, c_active, &mut peer_active)).unwrap();
        let bystander_frame = frames(&mut server, c_bystander, &mut peer_bystander);
        assert!(
            drawn_text(&active_frame).contains("HELLO"),
            "active client receives output: {active_frame:?}"
        );
        assert!(
            bystander_frame.is_empty(),
            "bystander client receives no frame"
        );
        assert_eq!(
            server.clients[&c_active]
                .window_cache
                .bystander_skipped
                .get(),
            skipped_active_before,
            "active client was not skipped"
        );
        assert_eq!(
            server.clients[&c_bystander]
                .window_cache
                .bystander_skipped
                .get(),
            skipped_bystander_before + 1,
            "bystander client took the O(1) skip path"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A window linked into another session is still rendered for every
    /// client whose active window is that linked window, while an unrelated
    /// bystander session is skipped.
    #[test]
    fn bystander_render_draws_linked_window_in_other_session() {
        let (mut server, p0, s0, dir) = share_server("bystander-linked");
        run_words(&mut server, &dir, &["set", "-g", "status", "off"]);
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "linked"]);
        run_words(
            &mut server,
            &dir,
            &["link-window", "-k", "-s", "a:0", "-t", "linked:0"],
        );
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "idle"]);
        let s_linked = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "linked")
            .unwrap()
            .id;
        let s_idle = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "idle")
            .unwrap()
            .id;

        let (c0, mut peer0) = attach_test_client(&mut server, s0, &dir);
        let (c_linked, mut peer_linked) = attach_test_client(&mut server, s_linked, &dir);
        let (c_idle, mut peer_idle) = attach_test_client(&mut server, s_idle, &dir);
        for _ in 0..4 {
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c0, &mut peer0);
            frames(&mut server, c_linked, &mut peer_linked);
            frames(&mut server, c_idle, &mut peer_idle);
        }
        let idle_before = server.clients[&c_idle].window_cache.bystander_skipped.get();

        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p0, b"LINKED", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();

        let f0 = String::from_utf8(frames(&mut server, c0, &mut peer0)).unwrap();
        let f_linked = String::from_utf8(frames(&mut server, c_linked, &mut peer_linked)).unwrap();
        let f_idle = frames(&mut server, c_idle, &mut peer_idle);
        assert!(drawn_text(&f0).contains("LINKED"), "primary client: {f0:?}");
        assert!(
            drawn_text(&f_linked).contains("LINKED"),
            "linked-window client: {f_linked:?}"
        );
        assert!(f_idle.is_empty(), "unrelated bystander gets no frame");
        assert_eq!(
            server.clients[&c_idle].window_cache.bystander_skipped.get(),
            idle_before + 1,
            "unrelated bystander was skipped"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Background-window `monitor-activity` and `monitor-bell` alerts still
    /// trigger a status redraw on bystander clients in the same session, and
    /// once the alert flag is already set, subsequent output skips the
    /// bystander again.
    #[test]
    fn bystander_render_redraws_status_on_background_monitor_activity_and_bell() {
        let (mut server, p0, s0, dir) = share_server("bystander-alerts");
        run_words(&mut server, &dir, &["set", "-g", "status", "on"]);
        run_words(&mut server, &dir, &["set", "-g", "status-left", ""]);
        run_words(&mut server, &dir, &["set", "-g", "status-right", ""]);
        run_words(&mut server, &dir, &["setw", "-g", "monitor-activity", "on"]);
        run_words(&mut server, &dir, &["setw", "-g", "monitor-bell", "on"]);
        run_words(&mut server, &dir, &["set", "-g", "activity-action", "none"]);
        run_words(&mut server, &dir, &["set", "-g", "bell-action", "none"]);
        // Create and select window 1 so window 0 (p0) is in the background.
        run_words(&mut server, &dir, &["new-window", "-t", "a", "cat -"]);
        assert_eq!(server.model.sessions[&s0].windows.len(), 2);
        assert_eq!(server.model.sessions[&s0].current, 1);
        let (c_bystander, mut peer_bystander) = attach_test_client(&mut server, s0, &dir);
        server.model.alerts_clear_session(s0);
        for _ in 0..4 {
            server.run_alerts();
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c_bystander, &mut peer_bystander);
        }
        assert!(
            !shown_row(&server, c_bystander, 9).contains('#'),
            "clean slate before background output: {:?}",
            shown_row(&server, c_bystander, 9)
        );
        let skipped_before = server.clients[&c_bystander]
            .window_cache
            .bystander_skipped
            .get();

        // 1. First output on background window 0 raises the activity flag (#).
        server.pane_input(p0, b"bg activity", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        let activity_frame =
            String::from_utf8(frames(&mut server, c_bystander, &mut peer_bystander)).unwrap();
        assert!(
            !activity_frame.is_empty(),
            "monitor-activity must redraw bystander status bar"
        );
        assert!(
            shown_row(&server, c_bystander, 9).contains('#'),
            "status bar shows activity flag: {:?}",
            shown_row(&server, c_bystander, 9)
        );
        assert_eq!(
            server.clients[&c_bystander]
                .window_cache
                .bystander_skipped
                .get(),
            skipped_before,
            "bystander was rendered for monitor-activity"
        );

        // 2. Subsequent output while activity flag is already set skips the bystander.
        server.pane_input(p0, b"more bg", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        let steady_frame = frames(&mut server, c_bystander, &mut peer_bystander);
        assert!(steady_frame.is_empty(), "steady bg output sends no frame");
        assert_eq!(
            server.clients[&c_bystander]
                .window_cache
                .bystander_skipped
                .get(),
            skipped_before + 1,
            "steady bg output skips bystander"
        );

        // 3. BEL on background window 0 raises the bell flag (!) and redraws status.
        server.pane_input(p0, b"\x07", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        let bell_frame =
            String::from_utf8(frames(&mut server, c_bystander, &mut peer_bystander)).unwrap();
        assert!(
            !bell_frame.is_empty(),
            "monitor-bell must redraw bystander status bar"
        );
        assert_eq!(
            server.clients[&c_bystander]
                .window_cache
                .bystander_skipped
                .get(),
            skipped_before + 1,
            "bystander was rendered for monitor-bell"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// B1: When two clients A and B view the same window under `?2026h`
    /// synchronized output and B's window redraw ends the hold after A
    /// already rendered the held screen, `redraw_stops_sync` marks the
    /// window dirty so a subsequent pane-output-only turn on another window
    /// still updates A to the post-sync screen.
    #[test]
    fn bystander_render_updates_sibling_after_redraw_stops_sync() {
        let (mut server, p0, s0, dir) = share_server("bystander-b1-sync-sibling");
        run_words(&mut server, &dir, &["set", "-g", "status", "off"]);
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "other"]);
        let s1 = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "other")
            .unwrap()
            .id;
        let (_, _, p1) = server.model.current_of(s1).unwrap();
        let (c_a, mut peer_a) = attach_test_client(&mut server, s0, &dir);
        let (c_b, mut peer_b) = attach_test_client(&mut server, s0, &dir);
        assert!(c_a < c_b, "client A renders before client B");
        for _ in 0..4 {
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c_a, &mut peer_a);
            frames(&mut server, c_b, &mut peer_b);
        }

        // Hold p0 under synchronized output (?2026h) with "SYNCED".
        server.pane_input(p0, b"\x1b[?2026hSYNCED", false);
        server.apply_redraws();
        server.render_and_exit();
        frames(&mut server, c_a, &mut peer_a);
        frames(&mut server, c_b, &mut peer_b);
        assert!(
            !shown_row(&server, c_a, 0).contains("SYNCED"),
            "A sees held screen before sync ends"
        );
        assert!(
            !shown_row(&server, c_b, 0).contains("SYNCED"),
            "B sees held screen before sync ends"
        );

        // Request a window redraw on B alone: A renders first (still held),
        // then B's redraw_stops_sync ends the hold and draws "SYNCED".
        server
            .clients
            .get_mut(&c_b)
            .unwrap()
            .status
            .request_window_redraw();
        server.apply_redraws();
        server.render_and_exit();
        frames(&mut server, c_a, &mut peer_a);
        frames(&mut server, c_b, &mut peer_b);
        assert!(
            !shown_row(&server, c_a, 0).contains("SYNCED"),
            "A rendered before B stopped sync"
        );
        assert!(
            shown_row(&server, c_b, 0).contains("SYNCED"),
            "B stopped sync and rendered SYNCED"
        );

        // Subsequent output in another window is a pane-output-only turn;
        // A must NOT be skipped as an idle bystander and must receive "SYNCED".
        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p1, b"OTHER", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        let frame_a = String::from_utf8(frames(&mut server, c_a, &mut peer_a)).unwrap();
        assert!(
            drawn_text(&frame_a).contains("SYNCED"),
            "A receives post-sync screen on next turn: {frame_a:?}"
        );
        assert!(
            shown_row(&server, c_a, 0).contains("SYNCED"),
            "A now displays SYNCED: {:?}",
            shown_row(&server, c_a, 0)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// B2: A deferred frame waiting for `FrameAck` must not lose its
    /// whole-row `sync_flush` rewrite when `render_clients` runs before the
    /// ack arrives.
    #[test]
    fn bystander_render_preserves_sync_flush_on_deferred_frame() {
        use vtmux_core::protocol::ClientMsg;
        let (mut server, p0, s0, dir) = share_server("bystander-b2-sync-defer");
        run_words(&mut server, &dir, &["set", "-g", "status", "off"]);
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "other"]);
        let s1 = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "other")
            .unwrap()
            .id;
        let (c0, mut peer0) = attach_test_client(&mut server, s0, &dir);
        let (c_other, mut peer_other) = attach_test_client(&mut server, s1, &dir);
        for _ in 0..4 {
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c0, &mut peer0);
            frames(&mut server, c_other, &mut peer_other);
        }

        // Draw initial row 0 ("FRAME_0_ROW") and row 1 ("other").
        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p0, b"FRAME_0_ROW\r\nother", false);
        server.apply_redraws();
        server.render_and_exit();
        frames(&mut server, c0, &mut peer0);
        frames(&mut server, c_other, &mut peer_other);
        assert!(shown_row(&server, c0, 0).contains("FRAME_0_ROW"));

        // Mark c0 as having unacked output so its next frame is deferred.
        server.clients.get_mut(&c0).unwrap().unacked.sent(1);
        // Modify a single cell on row 0 inside ?2026h ... ?2026l so
        // sync_flush requires rewriting the entire row ("FRAME_1_ROW").
        server.pane_input(p0, b"\x1b[?2026h\x1b[1;7H1\x1b[?2026l", false);
        server.apply_redraws();
        server.render_and_exit();
        assert!(server.clients[&c0].frame_owed, "c0 frame was deferred");
        assert!(
            server.model.panes[&p0].term.has_sync_flush(),
            "deferred c0 did not drop p0's pending sync_flush"
        );

        // Once c0 acks, its frame renders and must carry the whole-row
        // sync_flush rewrite, not just the single changed cell "1".
        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.on_message(c0, ClientMsg::FrameAck { seq: u64::MAX });
        server.apply_redraws();
        server.render_and_exit();
        let frame = String::from_utf8(frames(&mut server, c0, &mut peer0)).unwrap();
        assert!(
            drawn_text(&frame).contains("FRAME_1_ROW"),
            "whole-row sync_flush preserved after FrameAck: {frame:?}"
        );
        assert!(
            !drawn_text(&frame).contains("other"),
            "unmodified row 1 was not forced: {frame:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// S1: Bystander clients whose window expanded a format-valued style
    /// (e.g. `window-style '#{?#{==:#{pane_current_command},ssh},bg=red,default}'`)
    /// must not be skipped on pane-output-only turns, including clients that
    /// took a shared drawing; resetting to a plain style re-enables skipping.
    #[test]
    fn bystander_render_does_not_skip_format_valued_window_style() {
        let (mut server, p0, s0, dir) = share_server("bystander-s1-format-style");
        run_words(&mut server, &dir, &["set", "-g", "status", "off"]);
        run_words(&mut server, &dir, &["new-session", "-d", "-s", "other"]);
        run_words(
            &mut server,
            &dir,
            &[
                "setw",
                "-t",
                "other:0",
                "window-style",
                "#{?#{==:#{pane_current_command},ssh},bg=red,default}",
            ],
        );
        let s1 = server
            .model
            .sessions
            .values()
            .find(|s| s.name == "other")
            .unwrap()
            .id;
        let (c_active, mut peer_active) = attach_test_client(&mut server, s0, &dir);
        let (c_b1, mut peer_b1) = attach_test_client(&mut server, s1, &dir);
        let (c_b2, mut peer_b2) = attach_test_client(&mut server, s1, &dir);
        for _ in 0..4 {
            server.apply_redraws();
            server.render_and_exit();
            frames(&mut server, c_active, &mut peer_active);
            frames(&mut server, c_b1, &mut peer_b1);
            frames(&mut server, c_b2, &mut peer_b2);
        }
        assert!(
            !server.clients[&c_active].window_cache.format_style.get(),
            "plain window-style does not set format_style"
        );
        assert!(
            server.clients[&c_b1].window_cache.format_style.get(),
            "format-valued window-style sets format_style on drawer"
        );
        assert!(
            server.clients[&c_b2].window_cache.format_style.get(),
            "format-valued window-style propagates via SharedDraw"
        );

        let b1_before = server.clients[&c_b1].window_cache.bystander_skipped.get();
        let b2_before = server.clients[&c_b2].window_cache.bystander_skipped.get();
        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p0, b"PING", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        let active_frame =
            String::from_utf8(frames(&mut server, c_active, &mut peer_active)).unwrap();
        frames(&mut server, c_b1, &mut peer_b1);
        frames(&mut server, c_b2, &mut peer_b2);
        assert!(drawn_text(&active_frame).contains("PING"));
        assert_eq!(
            server.clients[&c_b1].window_cache.bystander_skipped.get(),
            b1_before,
            "bystander 1 with format-valued window-style was not skipped"
        );
        assert_eq!(
            server.clients[&c_b2].window_cache.bystander_skipped.get(),
            b2_before,
            "bystander 2 sharing format-valued window-style was not skipped"
        );

        // Resetting window-style to a plain value re-enables bystander skipping.
        run_words(
            &mut server,
            &dir,
            &["setw", "-t", "other:0", "window-style", "default"],
        );
        server.apply_redraws();
        server.render_and_exit();
        frames(&mut server, c_active, &mut peer_active);
        frames(&mut server, c_b1, &mut peer_b1);
        frames(&mut server, c_b2, &mut peer_b2);
        assert!(!server.clients[&c_b1].window_cache.format_style.get());
        assert!(!server.clients[&c_b2].window_cache.format_style.get());

        std::thread::sleep(crate::render::FRAME_INTERVAL + Duration::from_millis(2));
        server.pane_input(p0, b"PONG", false);
        server.run_alerts();
        server.apply_redraws();
        server.render_and_exit();
        frames(&mut server, c_active, &mut peer_active);
        frames(&mut server, c_b1, &mut peer_b1);
        frames(&mut server, c_b2, &mut peer_b2);
        assert_eq!(
            server.clients[&c_b1].window_cache.bystander_skipped.get(),
            b1_before + 1,
            "bystander 1 skipped once window-style is plain"
        );
        assert_eq!(
            server.clients[&c_b2].window_cache.bystander_skipped.get(),
            b2_before + 1,
            "bystander 2 skipped once window-style is plain"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A pane held by a stalled control client must resume reading
    /// immediately on the next `pane_reads` sweep after that control client
    /// is dropped, even though no control clients remain.
    #[test]
    fn pane_reads_resumes_after_stalled_control_client_drops() {
        use super::snapshot::tests as st;
        use vtmux_core::protocol::ControlMode;

        let dir = st::temp_dir("pane-reads-resume");
        let mut server = st::server(&dir);
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        let attach = st::hello(
            &["attach-session", "-t", "s"],
            &dir,
            None,
            ControlMode::Control,
        );
        let (cid, mut peer) = st::connect(&mut server, attach);
        st::messages(&mut server, cid, &mut peer);

        let p = *server.model.panes.keys().next().expect("pane");
        assert!(server.model.panes[&p].io.as_ref().unwrap().reading());
        assert!(!server.any_pane_held);

        // Stall the control client past BUFFER_LOW so `control_holds_pane`
        // holds the pane.
        server.clients.get_mut(&cid).unwrap().out.bytes = crate::control_queue::BUFFER_LOW;
        server.pane_reads();
        assert!(
            !server.model.panes[&p].io.as_ref().unwrap().reading(),
            "pane should be held while the sole control client is stalled"
        );
        assert!(server.any_pane_held);

        // Drop the stalled control client; no control clients remain.
        server.drop_client(cid);
        server.close_dropped();
        assert!(!server.clients.values().any(|c| c.control.is_some()));

        // `pane_reads` must still sweep once to unhold the pane and queue it
        // in `backlog`, then clear `any_pane_held`.
        server.pane_reads();
        assert!(
            server.model.panes[&p].io.as_ref().unwrap().reading(),
            "pane must resume reading immediately after stalled control client drops"
        );
        assert!(server.backlog.contains(&p));
        assert!(!server.any_pane_held);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Turning `automatic-rename` off must not clear the active pane's
    /// `changed` flag, so turning it back on still performs the pending
    /// rename.
    #[test]
    fn check_window_names_preserves_changed_when_automatic_rename_off() {
        use super::snapshot::tests as st;

        let dir = st::temp_dir("auto-rename-off");
        let mut server = st::server(&dir);
        st::ok(
            &mut server,
            &dir,
            &["new-session", "-d", "-s", "s", "cat", "-"],
        );
        let w = *server.model.windows.keys().next().expect("window");
        let active = server.model.windows[&w].active();

        st::ok(
            &mut server,
            &dir,
            &["set-window-option", "-t", "s:0", "automatic-rename", "off"],
        );
        st::ok(
            &mut server,
            &dir,
            &[
                "set-window-option",
                "-t",
                "s:0",
                "automatic-rename-format",
                "renamed-now",
            ],
        );
        server.model.set_window_name(w, "manual");
        if let Some(pane) = server.model.panes.get_mut(&active) {
            pane.changed = true;
            pane.last_rename = None;
        }

        // With automatic-rename off: window name stays "manual" and
        // `changed` remains true.
        server.check_window_names();
        assert_eq!(server.model.windows[&w].name, "manual");
        assert!(server.model.panes[&active].changed);

        // Turn automatic-rename back on: the preserved `changed` flag
        // triggers the rename immediately.
        st::ok(
            &mut server,
            &dir,
            &["set-window-option", "-t", "s:0", "automatic-rename", "on"],
        );
        server.check_window_names();
        assert_eq!(server.model.windows[&w].name, "renamed-now");
        assert!(!server.model.panes[&active].changed);

        let _ = std::fs::remove_dir_all(dir);
    }
}
