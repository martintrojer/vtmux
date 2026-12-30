//! Window sizes from the clients that see them (resize.c), and the client
//! that last used each window (`w->latest`, server-client.c).
//!
//! `window-size` picks how: the largest or smallest client, a fixed size
//! (`manual`, set by resize-window), or the latest client when several
//! see the window. `aggressive-resize` counts only clients whose current
//! window it is. A new size waits (`WINDOW_RESIZE`) until the window is
//! current in an attached session ([`Server::check_window_resizes`]);
//! a manual one applies at once.
//!
//! A size comes with a cell size in pixels: that of the first client
//! counted whose cell is wider and taller than any before (resize.c:
//! 212-215), 0 for none (and so tmux's 16x32) under `manual`. A window
//! takes it only when it is resized.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use vtmux_core::ids::{SessionId, WindowId};
use vtmux_core::options::TreeId;

use crate::server::{Client, ClientId, Server};

/// `WINDOW_MINIMUM` and `WINDOW_MAXIMUM` (tmux.h:115-116).
pub const WINDOW_MINIMUM: u32 = 1;
pub const WINDOW_MAXIMUM: u32 = 10_000;

/// The most cells a client's frame has: a 2048x2048 terminal, more than
/// an 8K display shows at a 4-pixel font. A frame costs about 190 bytes a
/// cell (its buffers, the scene, the panes' drawings; a debug build): 800
/// MB here, where a `WINDOW_MAXIMUM` square would be 19 GB.
pub const FRAME_CELLS: u64 = 1 << 22;

#[cfg(test)]
thread_local! {
    /// [`FRAME_CELLS`] for this test thread, so a test can pass it
    /// without allocating gigabytes.
    pub static TEST_FRAME_CELLS: std::cell::Cell<u64> = const { std::cell::Cell::new(FRAME_CELLS) };
}

/// The size a client's frames are drawn at: its terminal's (at least
/// 1x1), unless that is more than [`FRAME_CELLS`] cells; then each side is
/// cut to the square root of that, 2048, and the frame is the terminal's
/// top-left corner (D-077). tmux draws the whole terminal
/// (`redraw_build_cells`, screen-redraw.c, allocates `tty.sx * tty.sy`
/// cells), so a terminal reporting 65535x65535 (`stty`, or a crafted Hello
/// or Resize) costs it some 340 GB and vtmux, uncapped, more. The formats and
/// `client-resized` keep the size the terminal reports.
#[must_use]
pub fn drawn_size(cols: u32, rows: u32) -> (u16, u16) {
    #[cfg(test)]
    let max = TEST_FRAME_CELLS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let max = FRAME_CELLS;
    let (cols, rows) = (cols.max(1), rows.max(1));
    let (cols, rows) = if u64::from(cols) * u64::from(rows) > max {
        let side = u32::try_from(max.isqrt()).unwrap_or(u32::MAX);
        (cols.min(side), rows.min(side))
    } else {
        (cols, rows)
    };
    let side = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
    (side(cols), side(rows))
}

/// `window-size` (options-table.c:91, `WINDOW_SIZE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizePolicy {
    Largest,
    Smallest,
    Manual,
    Latest,
}

impl SizePolicy {
    /// The option's choice index.
    #[must_use]
    pub fn from_choice(n: i64) -> Self {
        match n {
            0 => Self::Largest,
            1 => Self::Smallest,
            2 => Self::Manual,
            _ => Self::Latest,
        }
    }

    /// The choice index for setting the option.
    #[must_use]
    pub fn choice(self) -> usize {
        match self {
            Self::Largest => 0,
            Self::Smallest => 1,
            Self::Manual => 2,
            Self::Latest => 3,
        }
    }
}

/// Which clients a size is worked out from (`skip_client`).
enum Among {
    /// `default_window_size_skip_client`: clients of sessions that have
    /// `window`, or attached to `session` when there is no window.
    Default {
        session: SessionId,
        window: Option<WindowId>,
    },
    /// `recalculate_size_skip_client`: clients of sessions that have the
    /// window, or (`current`, aggressive-resize) whose current window it is.
    Window { window: WindowId, current: bool },
}

fn clamp_size((sx, sy): (u32, u32)) -> (u32, u32) {
    (
        sx.clamp(WINDOW_MINIMUM, WINDOW_MAXIMUM),
        sy.clamp(WINDOW_MINIMUM, WINDOW_MAXIMUM),
    )
}

/// A size the clients give a window: its cells, then a cell's size in
/// pixels (`xpixel`, `ypixel`; 0 when no client gives one).
pub type ClientsSize = ((u32, u32), (u32, u32));

/// `default-size` as `%ux%u`.
fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (x, y) = text.split_once('x')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

/// Precomputed window membership per attached session, so
/// [`Server::recalculate_sizes_now`] checks membership in O(1) instead of
/// O(windows) per window.
type SessionWindows = HashMap<SessionId, HashSet<WindowId>>;

impl Server {
    /// `window-size` of window `w`.
    #[must_use]
    pub fn window_policy(&self, w: WindowId) -> SizePolicy {
        SizePolicy::from_choice(self.model.number_option(TreeId::Window(w), "window-size"))
    }

    /// `default-size` seen from `tree`, 80x24 when it does not parse.
    #[must_use]
    pub fn default_size(&self, tree: TreeId) -> (u32, u32) {
        self.model
            .options
            .get(tree, "default-size")
            .map(|e| e.value.to_text(e.def, None, false))
            .and_then(|t| parse_size(&t))
            .unwrap_or((80, 24))
    }

    /// `ignore_client_size` (resize.c:87-113): no session, exiting, a
    /// `CLIENT_IGNORESIZE` client while an attached client is without it,
    /// or a control client that has not given a size
    /// (`refresh-client -C`).
    fn ignore_client_size(&self, c: &Client) -> bool {
        if c.attached.is_none() || c.closing || c.suspended {
            return true;
        }
        if c.flags.ignore_size
            && self
                .clients
                .values()
                .any(|l| l.attached.is_some() && !l.closing && !l.suspended && !l.flags.ignore_size)
        {
            return true;
        }
        c.control.is_some() && !c.flags.size_changed && !c.flags.window_size_changed
    }

    fn session_has(
        &self,
        s: Option<SessionId>,
        w: WindowId,
        index: Option<&SessionWindows>,
    ) -> bool {
        let Some(s) = s else {
            return false;
        };
        if let Some(index) = index {
            return index.get(&s).is_some_and(|ws| ws.contains(&w));
        }
        self.model
            .sessions
            .get(&s)
            .is_some_and(|s| s.windows.values().any(|x| *x == w))
    }

    fn skip_client(&self, c: &Client, among: &Among, index: Option<&SessionWindows>) -> bool {
        match *among {
            Among::Default {
                window: Some(w), ..
            } => !self.session_has(c.attached, w, index),
            Among::Default { session, .. } => c.attached != Some(session),
            Among::Window { window, current } => {
                let Some(cw) = c.attached.and_then(|s| self.model.current_of(s)) else {
                    return true;
                };
                if current {
                    cw.1 != window
                } else {
                    !self.session_has(c.attached, window, index)
                }
            }
        }
    }

    /// The client's terminal less its status lines. A control client has
    /// the size `refresh-client -C` gave it (80x24 before that), or for
    /// window `w` the one it gave that window (`clients_calculate_size`,
    /// resize.c:189-198).
    fn client_size(&self, c: &Client, w: Option<WindowId>) -> Option<(u32, u32)> {
        let (cols, rows) = if let Some(cs) = &c.control {
            w.and_then(|w| cs.window_size(w))
                .unwrap_or_else(|| cs.size())
        } else {
            let tty = c.hello.as_ref()?.tty.as_ref()?;
            (tty.cols, tty.rows.saturating_sub(self.status_line_size(c)))
        };
        Some((cols.max(1), rows.max(1)))
    }

    /// `clients_with_window` (resize.c:116-129), counting to two.
    fn clients_with_window(&self, w: WindowId, index: Option<&SessionWindows>) -> usize {
        self.clients
            .values()
            .filter(|c| !self.ignore_client_size(c) && self.session_has(c.attached, w, index))
            .take(2)
            .count()
    }

    /// `clients_calculate_size` (resize.c:131-276): `given` always counts.
    /// Under `latest` with more than one client on the window only the
    /// window's latest client counts; under `manual` the window's own
    /// manual size stands for theirs (and no client's pixels). Either way
    /// a size a control client gave the window caps it.
    fn clients_calculate_size(
        &self,
        policy: SizePolicy,
        given: Option<ClientId>,
        among: &Among,
        w: Option<WindowId>,
        index: Option<&SessionWindows>,
    ) -> Option<ClientsSize> {
        let window = w.and_then(|w| self.model.windows.get(&w));
        let sized = if policy == SizePolicy::Manual {
            // resize.c:164-166: `goto skip`, past the clients but not
            // past the per-window sizes below.
            Some((window?.manual_size, (0, 0)))
        } else {
            self.clients_size(policy, given, among, w, window, index)
        };
        // resize.c:225-252: no size is larger than a per-window size a
        // control client gave this window.
        let (Some(w), Some((mut size, pixels))) = (w, sized) else {
            return sized;
        };
        for (&id, c) in &self.clients {
            if Some(id) != given
                && (self.ignore_client_size(c) || self.skip_client(c, among, index))
            {
                continue;
            }
            if !c.flags.window_size_changed {
                continue;
            }
            let Some((cx, cy)) = c.control.as_ref().and_then(|cs| cs.window_size(w)) else {
                continue;
            };
            if cx != 0 {
                size.0 = size.0.min(cx);
            }
            if cy != 0 {
                size.1 = size.1.min(cy);
            }
        }
        Some((size, pixels))
    }

    /// resize.c:169-218: the size the clients measure, `None` when none
    /// counts, with the cell size in pixels they give.
    fn clients_size(
        &self,
        policy: SizePolicy,
        given: Option<ClientId>,
        among: &Among,
        w: Option<WindowId>,
        window: Option<&crate::model::Window>,
        index: Option<&SessionWindows>,
    ) -> Option<ClientsSize> {
        let only = match (policy, w, window) {
            (SizePolicy::Latest, Some(w), Some(window))
                if self.clients_with_window(w, index) > 1 =>
            {
                Some(window.latest)
            }
            _ => None,
        };
        let mut size: Option<(u32, u32)> = None;
        let mut pixels = (0, 0);
        for (&id, c) in &self.clients {
            if Some(id) != given
                && (self.ignore_client_size(c) || self.skip_client(c, among, index))
            {
                continue;
            }
            if only.is_some_and(|latest| latest != Some(id)) {
                continue;
            }
            let Some((cx, cy)) = self.client_size(c, w) else {
                continue;
            };
            size = Some(match (size, policy) {
                (None, _) => (cx, cy),
                (Some((sx, sy)), SizePolicy::Largest) => (sx.max(cx), sy.max(cy)),
                (Some((sx, sy)), _) => (sx.min(cx), sy.min(cy)),
            });
            // resize.c:212-215: wider and taller, both.
            if c.cell_pixels.0 > pixels.0 && c.cell_pixels.1 > pixels.1 {
                pixels = c.cell_pixels;
            }
        }
        Some((size?, pixels))
    }

    /// `default_window_size` (resize.c:291-343): the size for a new window
    /// of session `s` (or for resize-window -a/-A on `w`). `policy` `None`
    /// is the global `window-size`. Under `latest` a given terminal client
    /// with a session decides, its pixels whatever they are; otherwise the
    /// clients are measured, and failing that the session's
    /// `default-size`, with no pixels.
    #[must_use]
    pub fn default_window_size(
        &self,
        given: Option<ClientId>,
        s: SessionId,
        w: Option<WindowId>,
        policy: Option<SizePolicy>,
    ) -> ClientsSize {
        let policy = policy.unwrap_or_else(|| {
            SizePolicy::from_choice(
                self.model
                    .number_option(TreeId::GlobalWindow, "window-size"),
            )
        });
        let given = given.and_then(|id| Some((id, self.clients.get(&id)?)));
        if policy == SizePolicy::Latest
            && let Some((_, c)) = given
            && !self.ignore_client_size(c)
            && let Some(size) = self.client_size(c, w)
        {
            return (clamp_size(size), c.cell_pixels);
        }
        // A control client creating the window does not size it.
        let given = given.filter(|(_, c)| c.control.is_none()).map(|(id, _)| id);
        let among = Among::Default {
            session: s,
            window: w,
        };
        let (size, pixels) = self
            .clients_calculate_size(policy, given, &among, w, None)
            .unwrap_or_else(|| (self.default_size(TreeId::Session(s)), (0, 0)));
        (clamp_size(size), pixels)
    }

    /// The cell size in pixels [`Self::default_window_size`] gives the
    /// first window of a new session, which no client is attached to yet
    /// (cmd-new-session.c:293-294, spawn.c:192): only the creating
    /// terminal client `given` counts (none when detached; a control
    /// client never), as it is under `latest` once it has a session, else
    /// when its cell has both sides (resize.c:212-215).
    #[must_use]
    pub fn new_session_pixels(&self, given: Option<ClientId>) -> (u32, u32) {
        let Some(c) = given.and_then(|id| self.clients.get(&id)) else {
            return (0, 0);
        };
        let policy = SizePolicy::from_choice(
            self.model
                .number_option(TreeId::GlobalWindow, "window-size"),
        );
        let both = c.cell_pixels.0 > 0 && c.cell_pixels.1 > 0;
        let latest = policy == SizePolicy::Latest && !self.ignore_client_size(c);
        if c.control.is_none() && policy != SizePolicy::Manual && (both || latest) {
            c.cell_pixels
        } else {
            (0, 0)
        }
    }

    /// `recalculate_size` (resize.c:345-424): work out window `w`'s size
    /// from its clients. Nothing happens when no client gives one or the
    /// size is the one already pending (else the window's own) unless
    /// `now`: a new cell size in pixels alone changes nothing. `now` or
    /// `manual` resize at once; otherwise the size waits for
    /// [`Self::check_window_resizes`], with its pixels.
    pub fn recalculate_size(&mut self, w: WindowId, now: bool) {
        self.recalculate_size_with(w, now, None);
    }

    fn recalculate_size_with(&mut self, w: WindowId, now: bool, index: Option<&SessionWindows>) {
        if !self.model.windows.contains_key(&w) {
            return;
        }
        let policy = self.window_policy(w);
        let current = self
            .model
            .number_option(TreeId::Window(w), "aggressive-resize")
            != 0;
        let among = Among::Window { window: w, current };
        // resize.c:392-422: a size that does not change, or waits, still
        // works the window's views out again (tty_update_window_offset);
        // a resize does it in resize_window.
        let Some((size, pixels)) =
            self.clients_calculate_size(policy, None, &among, Some(w), index)
        else {
            self.update_window_offset(w);
            return;
        };
        let window = &self.model.windows[&w];
        if !now && window.pending_size.unwrap_or((window.sx(), window.sy())) == size {
            self.update_window_offset(w);
            return;
        }
        if now || policy == SizePolicy::Manual {
            self.model.resize_window(w, size.0, size.1, pixels);
        } else if let Some(window) = self.model.windows.get_mut(&w) {
            window.pending_size = Some(size);
            window.pending_pixels = pixels;
            self.update_window_offset(w);
        }
    }

    /// `recalculate_sizes` (resize.c:426-466): [`Self::recalculate_size`]
    /// for every window.
    pub fn recalculate_sizes(&mut self) {
        self.recalculate_sizes_now(false);
    }

    /// `recalculate_sizes_now`: with `now`, windows are resized at once
    /// rather than at the next check.
    pub fn recalculate_sizes_now(&mut self, now: bool) {
        let mut index: SessionWindows = HashMap::new();
        for c in self.clients.values() {
            if let Some(s) = c.attached {
                index.entry(s).or_insert_with(|| {
                    self.model
                        .sessions
                        .get(&s)
                        .map(|sess| sess.windows.values().copied().collect())
                        .unwrap_or_default()
                });
            }
        }
        let windows: Vec<_> = self.model.windows.keys().copied().collect();
        for w in windows {
            self.recalculate_size_with(w, now, Some(&index));
        }
    }

    /// `server_client_check_window_resize` (server-client.c:1953-1970),
    /// run every loop before drawing: a window with a pending size takes
    /// it once it is the current window of a session with a client
    /// attached. A background window keeps its size (and its panes get no
    /// SIGWINCH) until then.
    pub(crate) fn check_window_resizes(&mut self) {
        let current: Vec<WindowId> = self
            .clients
            .values()
            .filter_map(|c| c.attached)
            .filter_map(|s| self.model.current_of(s))
            .map(|(_, w, _)| w)
            .collect();
        for w in current {
            if let Some(window) = self.model.windows.get(&w)
                && let Some((sx, sy)) = window.pending_size
            {
                let pixels = window.pending_pixels;
                self.model.resize_window(w, sx, sy, pixels);
            }
        }
    }

    /// `s->curw->window->latest = c` (server-client.c:465,
    /// cmd-select-window.c:145-146, cmd-new-window.c:123-124): client `id`
    /// becomes the latest of session `s`'s current window.
    pub fn set_latest(&mut self, s: SessionId, id: ClientId) {
        if let Some((_, w, _)) = self.model.current_of(s)
            && let Some(window) = self.model.windows.get_mut(&w)
        {
            window.latest = Some(id);
        }
    }

    /// `server_client_update_latest` (server-client.c:1371-1390): a key or
    /// a resize from client `id` makes it the latest of the window it
    /// looks at, which is sized again under `window-size latest`.
    pub(crate) fn update_latest(&mut self, id: ClientId) {
        let Some(w) = self.client_window(id) else {
            return;
        };
        let window = self.model.windows.get_mut(&w).expect("current window");
        if window.latest == Some(id) {
            return;
        }
        window.latest = Some(id);
        if self.window_policy(w) == SizePolicy::Latest {
            self.recalculate_size(w, false);
        }
        // server-client.c:1388.
        self.fire_client("client-active", id);
    }

    /// `server_client_attached_lost` (server-client.c:361-391): every
    /// window client `id` was the latest of passes to the most recently
    /// active client that has it as its current window, if any; with none
    /// it keeps pointing at the lost client, so no client wins `latest`
    /// while several see it.
    pub(crate) fn attached_lost(&mut self, id: ClientId) {
        let windows: Vec<WindowId> = self
            .model
            .windows
            .values()
            .filter(|w| w.latest == Some(id))
            .map(|w| w.id)
            .collect();
        for w in windows {
            let mut found: Option<(ClientId, u64)> = None;
            for (&cid, c) in &self.clients {
                if cid == id {
                    continue;
                }
                let Some((_, cw, _)) = c.attached.and_then(|s| self.model.current_of(s)) else {
                    continue;
                };
                // timercmp(>): the first of equals stays.
                if cw == w && found.is_none_or(|(_, a)| c.activity > a) {
                    found = Some((cid, c.activity));
                }
            }
            if let Some((cid, _)) = found {
                self.update_latest(cid);
            }
        }
    }

    /// `server_client_check_pane_resize` for every pane (server-client.c:
    /// 1932-1937), after the clients are drawn.
    pub(crate) fn send_pane_resizes(&mut self) {
        let now = Instant::now();
        let mut reported = Vec::new();
        let windows = &self.model.windows;
        for (&id, pane) in &mut self.model.panes {
            if pane.resizes.is_empty() {
                continue;
            }
            let cell = windows
                .get(&pane.window)
                .map_or_else(|| crate::model::cell_pixels((0, 0)), |w| w.cell_pixels);
            if pane.send_resizes(now, cell) {
                reported.push(id);
            }
        }
        // A mode 2048 report (D31) that did not all go waits for WRITABLE.
        for p in reported {
            self.pane_output_queued(p);
        }
    }

    /// The soonest a pane's queued size is due.
    pub(crate) fn pane_resize_deadline(&self) -> Option<Instant> {
        self.model
            .panes
            .values()
            .filter_map(crate::model::Pane::resize_deadline)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_choices_round_trip() {
        for p in [
            SizePolicy::Largest,
            SizePolicy::Smallest,
            SizePolicy::Manual,
            SizePolicy::Latest,
        ] {
            assert_eq!(
                SizePolicy::from_choice(i64::try_from(p.choice()).unwrap()),
                p
            );
        }
    }

    #[test]
    fn default_size_parses_like_sscanf() {
        assert_eq!(parse_size("80x24"), Some((80, 24)));
        assert_eq!(parse_size("x24"), None);
        assert_eq!(clamp_size((0, 20_000)), (1, WINDOW_MAXIMUM));
    }
}
