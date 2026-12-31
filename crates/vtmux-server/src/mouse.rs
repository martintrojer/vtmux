//! Mouse events from an attached client's terminal: where they are and
//! which key they become (server-client.c `server_client_check_mouse`,
//! 858-1260), the click timer (`server_client_click_timer`), the mouse
//! target (`cmd_mouse_pane`, `cmd_mouse_window`, `cmd_mouse_at`) and the
//! outer terminal's mouse mode (`server_client_reset_state` and
//! `tty_update_mode`, tty.c:882-921).
//!
//! The located event rides on the key batch (tmux's `cmdq_state.event`):
//! `=` and `{mouse}` targets and the `mouse_*` formats read it.
//!
//! A mouse key with no binding, and `send -M`, reach the pane under the
//! pointer (`window_pane_key`): its mode, or its program in the encoding it
//! asked for ([`encode_mouse`], input-keys.c `input_key_get_mouse`).
//!
//! A command can install a drag callback (`mouse_drag_update`,
//! [`DragAction`]): `resize-pane -M` for tiled borders, `copy-mode -M` and
//! a mouse `begin-selection` for a copy mode selection. Later motion then
//! calls it directly (`KEYC_DRAGGING`), and the drag's end calls its
//! release.
//!
//! A window's menu takes the raw event before any of this
//! ([`crate::menu`], `server_client_handle_menu_key`).
//!
//! Floating panes have three drag callbacks: `new-pane -M` sizes the new
//! pane between the drag's start and the pointer, `move-pane -M` moves the
//! pane with the pointer, and `resize-pane -M` on a floating pane resizes
//! it by the border or corner grabbed (moves it by the top border).
//!
//! Scrollbars: a click above or below the slider, or a drag of it, is a
//! `Scrollbar*` location; motion shows and hides auto-hide bars
//! ([`crate::scrollbar`]).

use std::time::{Duration, Instant};

use vtmux_core::ids::{PaneId, SessionId, WindowId};
use vtmux_core::keys::{Key, MouseKind, MouseLocation};
use vtmux_core::options::TreeId;
use vtmux_core::style::RangeKind;
use vtmux_vt::{MouseModes, MouseTracking};

use crate::input::{MOUSE_MASK_BUTTONS, MouseInput, mouse_wheel};
use crate::model::Model;
use crate::server::{ClientId, Server};
use crate::target::Found;

fn usize_pair((x, y): (u32, u32)) -> (usize, usize) {
    (x as usize, y as usize)
}

/// `KEYC_CLICK_TIMEOUT` (tmux.h:234), in milliseconds.
const CLICK_TIMEOUT: Duration = Duration::from_millis(300);

/// `MOUSE_MASK_*` (tmux.h:1655-1660).
const MASK_SHIFT: u32 = 4;
const MASK_META: u32 = 8;
const MASK_CTRL: u32 = 16;
const MASK_DRAG: u32 = 32;

fn drag(b: u32) -> bool {
    b & MASK_DRAG != 0
}

fn release(b: u32) -> bool {
    b & MOUSE_MASK_BUTTONS == 3
}

/// What a mouse event names (`m->s`, `m->w`, `m->wp`): the targets `=`
/// and `{mouse}` resolve to, looked up when a command asks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseTarget {
    pub session: Option<SessionId>,
    pub window: Option<WindowId>,
    pub pane: Option<PaneId>,
}

impl MouseTarget {
    /// `cmd_mouse_window`: the session's window the event names, or its
    /// current one.
    #[must_use]
    pub fn window_found(&self, model: &Model) -> Option<Found> {
        let s = self.session?;
        let session = model.sessions.get(&s)?;
        let index = match self.window {
            None => session.current,
            Some(w) => *session.windows.iter().find(|(_, x)| **x == w)?.0,
        };
        let f = Found::from_winlink(model, s, index);
        f.window.is_some().then_some(f)
    }

    /// `cmd_mouse_pane`: the pane the event names (the window's active one
    /// if none), in its window.
    #[must_use]
    pub fn pane_found(&self, model: &Model) -> Option<Found> {
        let mut f = self.window_found(model)?;
        if let Some(p) = self.pane {
            let pane = model.panes.get(&p)?;
            if Some(pane.window) != f.window {
                return None;
            }
            f.pane = Some(p);
        }
        let p = f.pane?;
        // cmd.c:835-836: no pane but the modal one.
        if model.windows.get(&f.window?)?.modal_blocks(p) {
            return None;
        }
        Some(f)
    }
}

/// A located mouse event (`struct mouse_event` once `m->valid`): what the
/// key's commands see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    /// The bound key (`m->key`).
    pub key: Key,
    /// The report, with the previous position.
    pub input: MouseInput,
    /// `m->statusat` (`None` for no status line) and `m->statuslines`.
    pub status_at: Option<u32>,
    pub status_lines: u32,
    /// `m->ox`, `m->oy`: the client's view of its window when the event
    /// was in it ([`crate::view::View`]); 0 elsewhere.
    pub ox: u32,
    pub oy: u32,
    pub target: MouseTarget,
    /// The status line's `range=` under the report's position, when that
    /// is on the status line (`status_get_range`, for
    /// `mouse_status_range`).
    pub status_range: Option<RangeKind>,
    /// `m->ignore`: the click timer's double click, which no program gets.
    pub ignore: bool,
}

impl MouseEvent {
    /// The event of mouse key `key` that `send-keys -K` gave a client: all
    /// zeroes and not valid (cmd-send-keys.c:80), so no command finds a
    /// mouse target in it, and `m->wp` 0 is pane `%0`.
    #[must_use]
    pub fn sent(key: Key) -> Self {
        Self {
            key,
            input: MouseInput::default(),
            status_at: Some(0),
            status_lines: 0,
            ox: 0,
            oy: 0,
            target: MouseTarget {
                pane: Some(PaneId(0)),
                ..MouseTarget::default()
            },
            status_range: None,
            ignore: false,
        }
    }

    /// `cmd_mouse_at` (cmd.c:764-791): the position inside pane `p`, if it
    /// is in it.
    #[must_use]
    pub fn at(&self, model: &Model, p: PaneId) -> Option<(u32, u32)> {
        self.at_position(model, p, (self.input.x, self.input.y))
    }

    /// [`Self::at`] for the previous position (`cmd_mouse_at(..., 1)`).
    #[must_use]
    pub fn at_last(&self, model: &Model, p: PaneId) -> Option<(u32, u32)> {
        self.at_position(model, p, (self.input.lx, self.input.ly))
    }

    /// The window position of client position `(x, y)` as the drag
    /// callbacks take it (cmd-resize-pane.c:376-385): the view's offset
    /// added, then below a top status line, or clamped above a bottom one
    /// (the offset dropped there, as tmux does).
    #[must_use]
    pub fn window_position(&self, (x, y): (u32, u32)) -> (i64, i64) {
        let (x, y) = (
            i64::from(x) + i64::from(self.ox),
            i64::from(y) + i64::from(self.oy),
        );
        let lines = i64::from(self.status_lines);
        let y = match self.status_at.map(i64::from) {
            Some(0) if y >= lines => y - lines,
            Some(at) if at > 0 && y >= at => at - 1,
            _ => y,
        };
        (x, y)
    }

    fn at_position(&self, model: &Model, p: PaneId, (x, y): (u32, u32)) -> Option<(u32, u32)> {
        let pane = model.panes.get(&p)?;
        // cmd_mouse_at: the view's offset, then the top status lines.
        let x = i64::from(x) + i64::from(self.ox);
        let mut y = i64::from(y) + i64::from(self.oy);
        if self.status_at == Some(0) && y >= i64::from(self.status_lines) {
            y -= i64::from(self.status_lines);
        }
        let r = pane.rect;
        let (xoff, yoff) = (i64::from(r.xoff), i64::from(r.yoff));
        if x < xoff || x >= xoff + i64::from(r.sx) || y < yoff || y >= yoff + i64::from(r.sy) {
            return None;
        }
        Some((u32::try_from(x - xoff).ok()?, u32::try_from(y - yoff).ok()?))
    }

    /// The `mouse_*` formats (format.c:1310-1440, 2032-2125) for a client
    /// whose terminal has started (`started`).
    #[must_use]
    pub fn formats(&self, model: &Model, started: bool) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        let pane = self.target.pane_found(model).and_then(|f| f.pane);
        if let Some(p) = pane {
            out.push(("mouse_pane", p.to_string()));
        }
        let on_status = self.status_line().filter(|_| started);
        match pane.and_then(|p| self.at(model, p)) {
            Some((x, y)) => {
                out.push(("mouse_x", x.to_string()));
                out.push(("mouse_y", y.to_string()));
                if let Some(p) = pane.and_then(|p| model.panes.get(&p)) {
                    out.extend(grid_formats(model, p, x, y));
                }
            }
            None => {
                if let Some(line) = on_status {
                    out.push(("mouse_x", self.input.x.to_string()));
                    out.push(("mouse_y", line.to_string()));
                }
            }
        }
        if let Some(line) = on_status {
            out.push(("mouse_status_line", line.to_string()));
            let range = match &self.status_range {
                Some(RangeKind::Left) => Some("left".to_owned()),
                Some(RangeKind::Right) => Some("right".to_owned()),
                Some(RangeKind::Pane(_)) => Some("pane".to_owned()),
                Some(RangeKind::Window(_)) => Some("window".to_owned()),
                Some(RangeKind::Session(_)) => Some("session".to_owned()),
                Some(RangeKind::User(name)) => Some(name.clone()),
                Some(RangeKind::Control(_)) => Some("control".to_owned()),
                None => None,
            };
            if let Some(r) = range {
                out.push(("mouse_status_range", r));
            }
        }
        out
    }

    /// Whether the event is on the status line, and the line: for
    /// `mouse_status_line` and the status branches of `mouse_x`/`mouse_y`.
    #[must_use]
    pub fn status_line(&self) -> Option<u32> {
        let at = self.status_at?;
        let y = self.input.y;
        if at == 0 && y < self.status_lines {
            Some(y)
        } else if at > 0 && y >= at {
            Some(y - at)
        } else {
            None
        }
    }
}

/// `mouse_word`, `mouse_line` and `mouse_hyperlink` at `(x, y)` in pane
/// `p` (format.c:1310-1381): from copy or view mode's view when the pane
/// is in one, nothing in any other mode, else from the pane's grid.
/// `word-separators` is the global session option, as `format_grid_word`
/// reads it. Empty values are left out (`NULL`).
fn grid_formats(
    model: &Model,
    p: &crate::model::Pane,
    x: u32,
    y: u32,
) -> Vec<(&'static str, String)> {
    let (x, y) = (
        usize::try_from(x).unwrap_or(usize::MAX),
        usize::try_from(y).unwrap_or(usize::MAX),
    );
    let separators = model
        .options
        .get(TreeId::GlobalSession, "word-separators")
        .map(|e| e.value.to_text(e.def, None, false))
        .unwrap_or_default();
    let (word, text, uri) = if let Some(mode) = p.modes.first() {
        let Some(m) = mode.as_copy() else {
            return Vec::new();
        };
        (
            m.word_at(x, y, &separators),
            m.line_at(y),
            m.hyperlink_at(x, y),
        )
    } else {
        let t = &p.term;
        let row = t.history_size() + y;
        let last = t.history_size() + usize::from(t.rows()) - 1;
        let word = crate::mode::reader::grid_word(
            &|y| t.row(y),
            last,
            usize::from(t.cols()),
            (x, row),
            &separators,
        );
        (word, t.row(row).text(), t.hyperlink(x, row))
    };
    let mut out = Vec::new();
    if !word.is_empty() {
        out.push(("mouse_word", word));
    }
    if let Some(uri) = uri {
        // As tmux keeps it (hyperlinks_put).
        out.push(("mouse_hyperlink", vtmux_vt::vis_link(&uri).into_owned()));
    }
    if !text.is_empty() {
        out.push(("mouse_line", text));
    }
    out
}

/// What a drag in progress does with each motion (`mouse_drag_update`)
/// and its release (`mouse_drag_release`), once a command installed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragAction {
    /// `cmd_resize_pane_mouse_resize_tiled`: the borders under the drag.
    ResizeTiled,
    /// `window_copy_drag_update` and `window_copy_drag_release`.
    CopySelection,
    /// `cmd_split_window_mouse_resize`: the pane `new-pane -M` made spans
    /// the drag's start and the pointer.
    NewPane,
    /// `cmd_join_pane_mouse_move`: the floating pane follows the pointer.
    MoveFloating,
    /// `cmd_resize_pane_mouse_resize_move_floating`.
    ResizeFloating,
}

/// A client's mouse state (`c->tty.mouse_*`, `c->click_*`, the
/// `CLIENT_DOUBLECLICK` and `CLIENT_TRIPLECLICK` flags).
#[derive(Clone, Debug, Default)]
#[allow(clippy::struct_excessive_bools, reason = "tmux's mouse flags")]
pub struct ClientMouse {
    /// `mouse_drag_flag`: the button of the drag in progress, plus one.
    drag_flag: u32,
    /// `mouse_drag_status`: the drag started on the status line.
    drag_status: bool,
    drag_x: u32,
    drag_y: u32,
    /// `mouse_last_pane`.
    last_pane: Option<PaneId>,
    /// `mouse_scrolling_flag`: a drag of a scrollbar's slider is going on.
    scrolling: bool,
    /// `mouse_slider_mpos`: how far down the slider the drag grabbed it
    /// (the status lines above the window added). As tmux's int: 0 for a
    /// client that never ended a drag, -1 once one ended.
    slider_mpos: i64,
    /// `mouse_drag_update` and `mouse_drag_release`.
    pub(crate) drag_action: Option<DragAction>,
    /// `CLIENT_DOUBLECLICK` / `CLIENT_TRIPLECLICK`.
    double: bool,
    triple: bool,
    /// `c->click_timer`, and the event it fires with (`c->click_event`).
    click_deadline: Option<Instant>,
    click_event: Option<MouseInput>,
    click_button: u32,
    click_loc: Option<MouseLocation>,
    click_pane: Option<PaneId>,
    /// The outer terminal's mouse modes as last written (`tty->mode &
    /// ALL_MOUSE_MODES`), and whether it had `kmous` then (nothing was
    /// written without); `None` before the first update after the
    /// terminal started (`tty_invalidate` sets every mode).
    outer: Option<(MouseTracking, bool)>,
}

impl ClientMouse {
    /// When the click timer fires.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.click_deadline
    }

    /// A button is held since it moved (`mouse_drag_flag`), which copy
    /// mode's scroll commands check (window-copy.c
    /// `window_copy_cmd_scroll_up`).
    #[must_use]
    pub fn drag_held(&self) -> bool {
        self.drag_flag != 0
    }

    /// A drag is going on: a button held since it moved
    /// (`mouse_drag_flag`), a scrollbar's slider held
    /// (`mouse_scrolling_flag`), or a command's drag callback installed.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag_flag != 0 || self.scrolling || self.drag_action.is_some()
    }

    /// `tty_invalidate`: the next update writes the modes again.
    pub fn invalidate(&mut self) {
        self.outer = None;
    }
}

/// What a report becomes.
pub enum Located {
    /// `KEYC_UNKNOWN`: nothing.
    Nothing,
    /// A key with its event.
    Key(MouseEvent),
    /// `KEYC_DRAGGING`: the drag's callback runs with the event, no binding.
    Dragging(DragAction, MouseEvent),
    /// A press outside a `new-pane -OC` modal pane: it is killed
    /// (`server_kill_pane`), nothing else.
    CloseModal(PaneId),
}

impl Server {
    /// `status_at_line` and `status_line_size` for client `id`: the line
    /// the status starts at and how many lines it has.
    pub(crate) fn status_place(&self, id: ClientId) -> (Option<u32>, u32) {
        let Some(c) = self.clients.get(&id) else {
            return (None, 0);
        };
        let lines = self.status_line_size(c);
        if lines == 0 {
            return (None, 0);
        }
        let Some(s) = c.attached else {
            return (None, 0);
        };
        if self.model.status_top(TreeId::Session(s)) {
            return (Some(0), lines);
        }
        let rows = c
            .hello
            .as_ref()
            .and_then(|h| h.tty.as_ref())
            .map_or(24, |t| {
                u32::from(crate::resize::drawn_size(t.cols, t.rows).1)
            });
        (Some(rows.saturating_sub(lines)), lines)
    }

    /// `status_get_range`: the `range=` of status line `line` at column `x`
    /// for client `id`. The ranges are drawn again from the formats now,
    /// where tmux keeps those of the last redraw.
    pub(crate) fn status_range_at(&self, id: ClientId, x: u32, line: u32) -> Option<RangeKind> {
        let c = self.clients.get(&id)?;
        let s = c.attached?;
        let tty = c.hello.as_ref()?.tty.as_ref()?;
        let cols = crate::resize::drawn_size(tty.cols, tty.rows).0;
        let lines = self.status_line_size(c);
        let source = self.render_source();
        let ctx = self.format_ctx(Found::from_session(&self.model, s), Some(id));
        let ranges = crate::render::status::status_ranges(
            &source,
            &ctx,
            s,
            usize::from(cols),
            usize::try_from(lines).ok()?,
        );
        let x = usize::try_from(x).ok()?;
        ranges
            .get(usize::try_from(line).ok()?)?
            .iter()
            .find(|r| x >= r.start && x < r.end)
            .map(|r| r.kind.clone())
    }

    /// `window_pane_status_get_range` (window.c:2870-2894): the range of
    /// pane `p`'s border status line, as client `id` last drew it, at
    /// window position `(x, y)`. The line's columns start two in from the
    /// pane's left edge.
    fn border_status_range(
        &self,
        id: ClientId,
        w: WindowId,
        p: PaneId,
        x: i64,
        y: i64,
    ) -> Option<RangeKind> {
        let window = self.model.windows.get(&w)?;
        let rect = self.model.panes.get(&p)?.rect;
        let floating = window.is_floating(p);
        let status = if floating {
            match self
                .model
                .number_option(TreeId::Pane(p), "pane-border-status")
            {
                1 | 3 => vtmux_core::layout::PaneStatus::Top,
                2 | 4 => vtmux_core::layout::PaneStatus::Bottom,
                _ => vtmux_core::layout::PaneStatus::Off,
            }
        } else {
            self.model.pane_status(w)
        };
        let line = match status {
            vtmux_core::layout::PaneStatus::Top => i64::from(rect.yoff) - 1,
            vtmux_core::layout::PaneStatus::Bottom => i64::from(rect.yoff) + i64::from(rect.sy),
            vtmux_core::layout::PaneStatus::Off => return None,
        };
        if y != line {
            return None;
        }
        let at = usize::try_from(x - i64::from(rect.xoff) - 2).ok()?;
        let cache = self.clients.get(&id)?.window_cache.border_ranges.borrow();
        cache
            .get(&p)?
            .iter()
            .find(|r| at >= r.start && at < r.end)
            .map(|r| r.kind.clone())
    }

    /// `server_client_check_mouse` for client `id`: the key a report is
    /// bound as, with its event. `double` is the click timer's
    /// `KEYC_DOUBLECLICK` with the saved event.
    pub(crate) fn check_mouse(&mut self, id: ClientId, m: MouseInput, double: bool) -> Located {
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return Located::Nothing;
        };
        let Some((_, w, _)) = self.model.current_of(s) else {
            return Located::Nothing;
        };
        let mut st = std::mem::take(&mut self.clients.get_mut(&id).expect("client").mouse);
        let mut released = None;
        let mut hover = None;
        let located =
            self.check_mouse_with(&mut st, id, s, w, m, double, &mut released, &mut hover);
        if let Some(c) = self.clients.get_mut(&id) {
            c.mouse = st;
        }
        // server_client_update_scrollbar_hover: on a motion, the bar under
        // the pointer shows and the others' timers restart.
        if let Some((MouseKind::Move, at)) = hover {
            self.model.scrollbar_hover(w, at, Instant::now());
        }
        // mouse_drag_release, with the event that ended the drag.
        if let Some((action, ev)) = released {
            self.drag_release(id, action, &ev);
        }
        // server-client.c:1183-1192: with focus-follows-mouse, motion over
        // a pane other than the active one makes it active.
        if let Located::Key(ev) = &located
            && ev.key == Key::mouse(MouseKind::Move, 0, MouseLocation::Pane)
            && let Some(p) = ev.target.pane
            && self.model.windows.get(&w).is_some_and(|x| x.active() != p)
            && self
                .model
                .number_option(TreeId::Session(s), "focus-follows-mouse")
                != 0
            && self.model.switch_active(w, p)
        {
            self.model.redraw(crate::model::Redraw::WindowBorders(w));
            self.model.redraw(crate::model::Redraw::WindowStatus(w));
        }
        located
    }

    #[allow(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "one function, as tmux's"
    )]
    fn check_mouse_with(
        &self,
        st: &mut ClientMouse,
        id: ClientId,
        session: SessionId,
        window: WindowId,
        report: MouseInput,
        double: bool,
        released: &mut Option<(DragAction, MouseEvent)>,
        hover_out: &mut Option<(MouseKind, Option<(i64, i64)>)>,
    ) -> Located {
        // server_client_remove_pane: a drag whose pane has gone stops
        // calling back.
        if st
            .last_pane
            .is_some_and(|p| !self.model.panes.contains_key(&p))
        {
            st.last_pane = None;
            st.drag_action = None;
            st.scrolling = false;
        }
        let lwp = st.last_pane;
        let sgr_drag_motion = report.sgr.is_some_and(|g| drag(g.b) && release(g.b));
        let x10_motion =
            report.sgr.is_none() && drag(report.b) && release(report.b) && release(report.lb);
        let (kind, mut x, mut y, b);
        if double {
            (kind, x, y, b) = (MouseKind::DoubleClick, report.x, report.y, report.b);
        } else if sgr_drag_motion || x10_motion {
            (kind, x, y, b) = (MouseKind::Move, report.x, report.y, 0);
        } else if drag(report.b) {
            kind = MouseKind::Drag;
            if st.drag_flag != 0 {
                (x, y, b) = (report.x, report.y, report.b);
                if x == report.lx && y == report.ly {
                    return Located::Nothing;
                }
                if st.drag_status {
                    (x, y) = (st.drag_x, st.drag_y);
                }
            } else {
                (x, y, b) = (report.lx, report.ly, report.lb);
                st.drag_status = false;
            }
        } else if mouse_wheel(report.b) {
            kind = if report.b & MOUSE_MASK_BUTTONS == 64 {
                MouseKind::WheelUp
            } else {
                MouseKind::WheelDown
            };
            (x, y, b) = (report.x, report.y, report.b);
        } else if release(report.b) {
            kind = MouseKind::Up;
            (x, y) = (report.x, report.y);
            b = report.sgr.filter(|g| g.release).map_or(report.lb, |g| g.b);
        } else if st.double {
            st.click_deadline = None;
            st.double = false;
            st.triple = true;
            (kind, x, y, b) = (MouseKind::SecondClick, report.x, report.y, report.b);
        } else if st.triple {
            st.click_deadline = None;
            st.triple = false;
            (kind, x, y, b) = (MouseKind::TripleClick, report.x, report.y, report.b);
        } else {
            (kind, x, y, b) = (MouseKind::Down, report.x, report.y, report.b);
            st.double = true;
        }

        let (status_at, status_lines) = self.status_place(id);
        let mut ev = MouseEvent {
            key: Key::NONE,
            input: report,
            status_at,
            status_lines,
            ox: 0,
            oy: 0,
            target: MouseTarget {
                session: Some(session),
                ..MouseTarget::default()
            },
            status_range: None,
            ignore: double,
        };
        // format_cb_mouse_status_range reads the range under the report
        // itself (m->x, m->y), which a drag's key does not use: a drag
        // from a pane onto a window's name still has its range.
        ev.status_range = status_at
            .filter(|&at| report.y >= at && report.y < at + status_lines)
            .and_then(|at| self.status_range_at(id, report.x, report.y - at));
        let mut loc = None;
        let (mut px, mut py) = (0, 0);
        let mut sl_mpos = 0;
        // Is this on the status line?
        if let Some(at) = status_at
            && y >= at
            && y < at + status_lines
        {
            if kind == MouseKind::Drag && st.drag_flag == 0 {
                st.drag_status = true;
            }
            loc = Some(match self.status_range_at(id, x, y - at) {
                None => MouseLocation::StatusDefault,
                Some(RangeKind::Left) => MouseLocation::StatusLeft,
                Some(RangeKind::Right) => MouseLocation::StatusRight,
                Some(RangeKind::Pane(id)) => {
                    let pane = PaneId(id);
                    if !self.model.panes.contains_key(&pane) {
                        return Located::Nothing;
                    }
                    ev.target.pane = Some(pane);
                    MouseLocation::Status
                }
                Some(RangeKind::Window(n)) => {
                    let Some(&rw) = self
                        .model
                        .sessions
                        .get(&session)
                        .and_then(|x| x.windows.get(&n))
                    else {
                        return Located::Nothing;
                    };
                    ev.target.window = Some(rw);
                    MouseLocation::Status
                }
                Some(RangeKind::Session(n)) => {
                    let rs = SessionId(n);
                    if !self.model.sessions.contains_key(&rs) {
                        return Located::Nothing;
                    }
                    ev.target.session = Some(rs);
                    MouseLocation::Status
                }
                Some(RangeKind::User(_)) => MouseLocation::Status,
                Some(RangeKind::Control(n)) => MouseLocation::control(n),
            });
        }

        // Not on the status line: the window area. A slider drag stays on
        // its slider wherever the pointer goes (server-client.c:1034-1039).
        let mut wp = None;
        let mut hover = None;
        if loc.is_none() && st.scrolling {
            if let Some(l) = lwp {
                loc = Some(MouseLocation::ScrollbarSlider);
                ev.target.pane = Some(l);
                ev.target.window = self.model.panes.get(&l).map(|x| x.window);
            }
        } else if loc.is_none() {
            px = x;
            py = if status_at == Some(0) && y >= status_lines {
                y - status_lines
            } else if let Some(at) = status_at.filter(|at| *at > 0 && y >= *at) {
                at - 1
            } else {
                y
            };
            // server-client.c:1049-1057: within the client's view of the
            // window, then in window coordinates.
            let view = self.clients.get(&id).map(|c| c.view).unwrap_or_default();
            (ev.ox, ev.oy) = (view.ox, view.oy);
            if px > view.sx || py > view.sy {
                *hover_out = Some((kind, None));
                return Located::Nothing;
            }
            (px, py) = (px + view.ox, py + view.oy);
            let win = &self.model.windows[&window];
            let (wx, wy) = (i64::from(px), i64::from(py));
            hover = Some((wx, wy));
            // server-client.c:1058-1085: outside a modal pane only a drag
            // the modal pane started goes on; anything else stops any drag
            // and does nothing, and a press closes a `-C` modal pane.
            let mut modal_drag = false;
            if let Some(modal) = win.panes.modal
                && !self.model.pane_contains(window, modal, wx, wy)
            {
                if lwp == Some(modal)
                    && st.drag_flag != 0
                    && matches!(kind, MouseKind::Drag | MouseKind::Up)
                {
                    modal_drag = true;
                } else {
                    st.drag_flag = 0;
                    st.drag_action = None;
                    st.last_pane = None;
                    let press = matches!(
                        kind,
                        MouseKind::Down | MouseKind::SecondClick | MouseKind::TripleClick
                    );
                    if press
                        && self
                            .model
                            .panes
                            .get(&modal)
                            .is_some_and(|p| p.close_on_click)
                    {
                        return Located::CloseModal(modal);
                    }
                    return Located::Nothing;
                }
            }
            let found = if modal_drag || (kind == MouseKind::Drag && lwp.is_some()) {
                lwp
            } else {
                self.model.pane_at(window, wx, wy)
            };
            match found {
                None => {
                    loc = Some(MouseLocation::Empty);
                    ev.target.window = Some(window);
                }
                Some(p) => {
                    loc = if modal_drag {
                        Some(MouseLocation::Pane)
                    } else {
                        self.mouse_in_pane(window, p, wx, wy, &mut sl_mpos)
                    };
                    // server-client.c:1109-1114: a range on the pane's
                    // border status line is a control location.
                    if loc == Some(MouseLocation::Border)
                        && let Some(RangeKind::Control(n)) =
                            self.border_status_range(id, window, p, wx, wy)
                    {
                        loc = Some(MouseLocation::control(n));
                    }
                    ev.target.pane = Some(p);
                    ev.target.window = Some(window);
                    wp = Some(p);
                }
            }
        }

        *hover_out = Some((kind, hover));

        // Reset the click type or start a click timer.
        let mut kind = kind;
        if matches!(
            kind,
            MouseKind::Down | MouseKind::SecondClick | MouseKind::TripleClick
        ) {
            if kind != MouseKind::Down
                && (report.b != st.click_button
                    || loc != st.click_loc
                    || ev.target.pane != st.click_pane)
            {
                kind = MouseKind::Down;
                st.triple = false;
                st.double = true;
            }
            if kind != MouseKind::TripleClick {
                st.click_event = Some(report);
                st.click_button = report.b;
                st.click_loc = loc;
                st.click_pane = ev.target.pane;
                st.click_deadline = Some(Instant::now() + CLICK_TIMEOUT);
            }
        }
        // Stop dragging if needed. Outside every location (tmux's
        // KEYC_MOUSE_LOCATION_NOWHERE, which no key binds) a drag still
        // ends or goes on. The end key keeps this event's button and
        // modifiers (server-client.c:1158-1178 leaves `b` alone), so a
        // Ctrl release is `C-MouseDragEnd1...`.
        if !matches!(
            kind,
            MouseKind::Drag
                | MouseKind::WheelUp
                | MouseKind::WheelDown
                | MouseKind::DoubleClick
                | MouseKind::TripleClick
        ) && st.drag_flag != 0
        {
            *released = st.drag_action.take().map(|a| (a, ev.clone()));
            kind = MouseKind::DragEnd;
            st.drag_flag = 0;
            st.scrolling = false;
            st.slider_mpos = -1;
            st.last_pane = None;
        }

        let mut key = None;
        if kind == MouseKind::Move && loc == Some(MouseLocation::Pane) {
            // focus-follows-mouse is applied by `check_mouse`.
            key = Some(Key::mouse(MouseKind::Move, 0, MouseLocation::Pane));
        }
        let dragging = if kind == MouseKind::Drag {
            st.drag_action
        } else {
            None
        };
        if kind == MouseKind::Drag {
            if st.drag_flag == 0 {
                (st.drag_x, st.drag_y) = if st.drag_status { (x, y) } else { (px, py) };
            }
            st.drag_flag = (b & MOUSE_MASK_BUTTONS) + 1;
            if !st.drag_status && lwp.is_none() {
                st.last_pane =
                    wp.or_else(|| self.model.pane_at(window, i64::from(px), i64::from(py)));
            }
            // server-client.c:1222-1231: grabbing the slider.
            if !st.scrolling && loc == Some(MouseLocation::ScrollbarSlider) {
                st.scrolling = true;
                st.slider_mpos = i64::from(if status_at == Some(0) {
                    sl_mpos + status_lines
                } else {
                    sl_mpos
                });
            }
        }
        let mut key = key.unwrap_or_else(|| {
            let button = match b & MOUSE_MASK_BUTTONS {
                0 => 1,
                1 => 2,
                2 => 3,
                66 => 6,
                67 => 7,
                128 => 8,
                129 => 9,
                130 => 10,
                131 => 11,
                _ => 0,
            };
            Key::mouse(kind, button, loc.unwrap_or(MouseLocation::Pane))
        });
        if b & MASK_META != 0 {
            key = key.meta();
        }
        if b & MASK_CTRL != 0 {
            key = key.ctrl();
        }
        if b & MASK_SHIFT != 0 {
            key = key.shift();
        }
        if let Some(action) = dragging {
            ev.key = Key::DRAGGING;
            return Located::Dragging(action, ev);
        }
        if loc.is_none() {
            return Located::Nothing;
        }
        ev.key = key;
        Located::Key(ev)
    }

    /// `server_client_check_mouse_in_pane` (server-client.c:711-855): inside
    /// the pane, on its scrollbar (with where in the slider, `sl_mpos`), on
    /// a border, or nowhere. `x`, `y` are window coordinates.
    #[allow(clippy::too_many_lines, reason = "one function, as tmux's")]
    fn mouse_in_pane(
        &self,
        wid: WindowId,
        p: PaneId,
        x: i64,
        y: i64,
        sl_mpos: &mut u32,
    ) -> Option<MouseLocation> {
        let window = self.model.windows.get(&wid)?;
        let pane = self.model.panes.get(&p)?;
        let rect = pane.rect;
        let (xoff, yoff) = (i64::from(rect.xoff), i64::from(rect.yoff));
        let (sx, sy) = (i64::from(rect.sx), i64::from(rect.sy));
        let status = self.model.pane_status(wid);
        let left_bar = self.model.scrollbar_left(wid);
        let overlay = self.model.scrollbar_overlay(p);
        let (sb_w, sb_pad) = if self.model.scrollbar_visible(p) {
            let style = self.model.scrollbar_style(p);
            let w = if overlay {
                i64::from(style.width).min(sx)
            } else {
                i64::from(style.width)
            };
            (w, i64::from(style.pad))
        } else {
            (0, 0)
        };
        // Where in the bar row `y` is, against the slider.
        let on_bar = |sl_mpos: &mut u32| {
            let (slider_y, slider_h) = self.model.scrollbar_slider(p);
            let top = yoff + i64::from(slider_y);
            let bottom = top + i64::from(slider_h) - 1;
            if y < top {
                MouseLocation::ScrollbarUp
            } else if y <= bottom {
                *sl_mpos = u32::try_from(y - top).unwrap_or(0);
                MouseLocation::ScrollbarSlider
            } else {
                MouseLocation::ScrollbarDown
            }
        };
        let status_line = match status {
            vtmux_core::layout::PaneStatus::Top => yoff - 1,
            vtmux_core::layout::PaneStatus::Bottom => yoff + sy,
            vtmux_core::layout::PaneStatus::Off => -1,
        };
        let mut bdr_left = xoff - 1;
        if !overlay && left_bar {
            bdr_left -= sb_pad + sb_w;
        }
        if overlay && sb_w != 0 && y >= yoff && y < yoff + sy && x >= xoff && x < xoff + sx {
            let (start, end) = if left_bar {
                (xoff, xoff + sb_w - 1)
            } else {
                (xoff + sx - sb_w, xoff + sx - 1)
            };
            if (start..=end).contains(&x) {
                return Some(on_bar(sl_mpos));
            }
            return Some(MouseLocation::Pane);
        }
        let off = status != vtmux_core::layout::PaneStatus::Off;
        let in_rows = (off && y != status_line && y != yoff + sy)
            || (yoff == 0 && y < sy)
            || (y >= yoff && y < yoff + sy);
        let in_cols = if left_bar {
            x < xoff + sx - sb_pad - sb_w
        } else {
            x < xoff + sx + sb_pad + sb_w
        };
        if in_rows && in_cols {
            let in_bar = if left_bar {
                x >= xoff - sb_pad - sb_w && x < xoff - sb_pad
            } else {
                x >= xoff + sx + sb_pad && x < xoff + sx + sb_pad + sb_w
            };
            if in_bar {
                return Some(on_bar(sl_mpos));
            }
            let floating = window.is_floating(p);
            let lines = self
                .model
                .number_option(TreeId::Pane(p), "pane-border-lines");
            // pane-border-lines none (6) on a floating pane: no border.
            if floating && lines != 6 && (x == bdr_left || y == yoff - 1 || y == yoff + sy) {
                return Some(MouseLocation::Border);
            }
            return Some(MouseLocation::Pane);
        }
        // Try the pane borders.
        let border = window.panes.panes.iter().any(|&q| {
            if !window.is_visible(q) {
                return false;
            }
            let Some(other) = self.model.panes.get(&q) else {
                return false;
            };
            let floating = window.is_floating(q);
            if floating
                && self
                    .model
                    .number_option(TreeId::Pane(q), "pane-border-lines")
                    == 6
            {
                return false;
            }
            let r = other.rect;
            let (fx, fy) = (i64::from(r.xoff), i64::from(r.yoff));
            let (fsx, fsy) = (i64::from(r.sx), i64::from(r.sy));
            let reserve = if self.model.scrollbar_reserve(q) {
                let style = self.model.scrollbar_style(q);
                i64::from(style.width + style.pad)
            } else {
                0
            };
            let (left, right) = if left_bar {
                (fx - 1 - reserve, fx + fsx)
            } else {
                (fx - 1, fx + fsx + reserve)
            };
            if y >= fy - 1 && y <= fy + fsy {
                if x == right {
                    return true;
                }
                if window.is_floating(p) && x == left {
                    return true;
                }
            }
            x >= left && x <= fx + fsx && (y == fy + fsy || y == fy - 1)
        });
        border.then_some(MouseLocation::Border)
    }

    /// `window_pane_key` for mouse key `ev` from client `c` (window.c:
    /// 2072-2106): a pane in a mode gives it to the mode (motion is
    /// dropped; a mode's key callback needs a client): clock mode ends on
    /// it, tree modes select a row with it. A pane with no mode gives it to
    /// its program (`input_key_pane`): only the event's own pane, only if
    /// the program asked for mouse events, never to a synchronized pane.
    pub(crate) fn forward_mouse(&mut self, p: PaneId, c: Option<ClientId>, ev: &MouseEvent) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        let is_move = ev.key.mouse_kind() == Some(MouseKind::Move);
        // Copy mode takes keys only through its table (no key callback).
        match (pane.modes.first(), c) {
            (None, _) => self.mouse_to_program(p, ev),
            (Some(_), _) if is_move => {}
            (Some(crate::mode::Mode::Clock(_)), Some(_)) => self.reset_mode(p),
            (Some(crate::mode::Mode::Switch(_)), Some(c)) => {
                let at = ev.at(&self.model, p);
                self.switch_mouse_key(p, c, ev, at);
            }
            (Some(m), Some(c)) if m.tree_kind().is_some() => {
                let at = ev.at(&self.model, p);
                self.tree_mouse_key(p, c, ev.key, at);
            }
            // window_panes_key: a click on a pane's box chooses it; any
            // other mouse key keeps the mode.
            (Some(crate::mode::Mode::Panes(_)), Some(c)) => {
                let at = ev.at(&self.model, p);
                self.panes_key(p, c, ev.key, at);
            }
            _ => {}
        }
    }

    /// `input_key_pane` and `input_key_mouse` (input-keys.c:398-411,
    /// 840-860) for pane `p` with no mode: the event in the program's
    /// encoding, at its position in the pane, if the event names this pane
    /// (`m->wp`), the pane is visible and takes input, and the program
    /// asked for it.
    fn mouse_to_program(&mut self, p: PaneId, ev: &MouseEvent) {
        let Some(pane) = self.model.panes.get(&p) else {
            return;
        };
        // window.c:2095: no program, or input off.
        if pane.io.is_none() || pane.input_off {
            return;
        }
        let modes = pane.term.mouse_modes();
        if ev.ignore || !modes.any() || ev.target.pane != Some(p) {
            return;
        }
        let Some((x, y)) = ev.at(&self.model, p) else {
            return;
        };
        let visible = self
            .model
            .windows
            .get(&pane.window)
            .is_some_and(|w| w.is_visible(p));
        if !visible {
            return;
        }
        if let Some(bytes) = encode_mouse(modes, &ev.input, x, y) {
            self.write_pane(p, &bytes);
        }
    }

    /// Install drag callback `action` for client `id` (`c->tty.
    /// mouse_drag_update`, `mouse_drag_release`).
    pub(crate) fn set_drag_action(&mut self, id: ClientId, action: Option<DragAction>) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.mouse.drag_action = action;
        }
    }

    /// `mouse_drag_update` for a `KEYC_DRAGGING` event (server-client.c:
    /// 1487-1490): the callback, no binding.
    pub(crate) fn drag_update(&mut self, id: ClientId, action: DragAction, ev: &MouseEvent) {
        match action {
            DragAction::ResizeTiled => self.resize_drag(id, ev),
            DragAction::NewPane => self.new_pane_drag(id, ev),
            DragAction::MoveFloating => self.move_floating_drag(id, ev),
            DragAction::ResizeFloating => self.resize_floating_drag(id, ev),
            DragAction::CopySelection => {
                let Some(p) = ev.target.pane_found(&self.model).and_then(|f| f.pane) else {
                    return;
                };
                let at = ev.at(&self.model, p).map(usize_pair);
                let now = Instant::now();
                self.with_mode(p, |m, env| {
                    if let Some(m) = m.as_copy_mut() {
                        m.drag_update(env, at, now);
                    }
                });
            }
        }
    }

    /// `mouse_drag_release` with the event that ended the drag.
    fn drag_release(&mut self, _id: ClientId, action: DragAction, ev: &MouseEvent) {
        if action != DragAction::CopySelection {
            return;
        }
        let Some(p) = ev.target.pane_found(&self.model).and_then(|f| f.pane) else {
            return;
        };
        let at = ev.at(&self.model, p).map(usize_pair);
        let now = Instant::now();
        self.with_mode(p, |m, env| {
            if let Some(m) = m.as_copy_mut() {
                m.drag_release(env, at, now);
            }
        });
    }

    /// `cmd_resize_pane_mouse_resize_tiled` (cmd-resize-pane.c:357-420):
    /// the borders at the drag's last position follow it to the current
    /// one. No window: the callback is removed.
    pub(crate) fn resize_drag(&mut self, id: ClientId, ev: &MouseEvent) {
        let Some(w) = ev.target.window_found(&self.model).and_then(|f| f.window) else {
            self.set_drag_action(id, None);
            return;
        };
        let to = ev.window_position((ev.input.x, ev.input.y));
        let from = ev.window_position((ev.input.lx, ev.input.ly));
        let Some(window) = self.model.windows.get_mut(&w) else {
            return;
        };
        let resized = window.layout.drag_border(from, to);
        if resized == 0 {
            return;
        }
        self.model.fix_panes(w);
        for _ in 0..resized {
            self.model.layout_changed(w);
        }
    }

    /// `new-pane -M` (cmd-split-window.c:300-304): the drag goes on with
    /// new pane `p` as the client's mouse pane, sized by the event that ran
    /// it.
    pub(crate) fn start_new_pane_drag(&mut self, id: ClientId, p: PaneId, ev: &MouseEvent) {
        if let Some(c) = self.clients.get_mut(&id) {
            c.mouse.last_pane = Some(p);
            c.mouse.drag_action = Some(DragAction::NewPane);
        }
        self.new_pane_drag(id, ev);
    }

    /// `cmd_split_window_mouse_resize` (cmd-split-window.c:357-433): the
    /// floating pane fills the rectangle from where the drag started to the
    /// pointer, its border included.
    #[expect(clippy::many_single_char_names, reason = "the C's x, y, sx, sy names")]
    fn new_pane_drag(&mut self, id: ClientId, ev: &MouseEvent) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        let Some(p) = c.mouse.last_pane else {
            return;
        };
        let (dx, dy) = (i64::from(c.mouse.drag_x), i64::from(c.mouse.drag_y));
        let Some(w) = self.model.panes.get(&p).map(|x| x.window) else {
            self.set_drag_action(id, None);
            return;
        };
        if !self.model.windows.get(&w).is_some_and(|x| x.is_floating(p)) {
            self.set_drag_action(id, None);
            return;
        }
        let border = i64::from(self.model.pane_has_border(w, p));
        let (x, y) = ev.window_position((ev.input.x, ev.input.y));
        let (mut sx, xoff) = if x >= dx {
            (x - dx + 1, dx + border)
        } else {
            let sx = dx - x + 1;
            (sx, dx - sx + 1 + border)
        };
        let (mut sy, yoff) = if y >= dy {
            (y - dy + 1, dy + border)
        } else {
            let sy = dy - y + 1;
            (sy, dy - sy + 1 + border)
        };
        let min = i64::from(vtmux_core::layout::PANE_MINIMUM);
        if border != 0 {
            sx = if sx <= 2 { min } else { sx - 2 };
            sy = if sy <= 2 { min } else { sy - 2 };
        }
        let g = vtmux_core::layout::Geometry::new(
            u32::try_from(sx.max(min)).unwrap_or(u32::MAX),
            u32::try_from(sy.max(min)).unwrap_or(u32::MAX),
            i32::try_from(xoff).unwrap_or(i32::MAX),
            i32::try_from(yoff).unwrap_or(i32::MAX),
        );
        self.set_floating_geometry(w, p, g);
    }

    /// `layout_set_size` on floating pane `p`'s cell, then
    /// `layout_fix_panes` and the redraw.
    fn set_floating_geometry(&mut self, w: WindowId, p: PaneId, g: vtmux_core::layout::Geometry) {
        let Some(window) = self.model.windows.get_mut(&w) else {
            return;
        };
        let Some(cell) = window.layout.floating_cell_mut(p) else {
            return;
        };
        if *cell == g {
            return;
        }
        *cell = g;
        self.model.fix_panes(w);
        self.model.redraw(crate::model::Redraw::Window(w));
    }

    /// `cmd_join_pane_mouse_update` (cmd-join-pane.c:274-301): the mouse's
    /// floating pane, for a client on its session, becomes active and
    /// follows the drag.
    pub(crate) fn move_floating_start(&mut self, id: Option<ClientId>, ev: &MouseEvent) {
        let Some(found) = ev.target.pane_found(&self.model) else {
            return;
        };
        let (Some(id), Some(w), Some(p)) = (id, found.window, found.pane) else {
            return;
        };
        if self.client_session(id) != found.session {
            return;
        }
        if !self.model.windows[&w].is_floating(p) {
            return;
        }
        self.model.switch_active(w, p);
        self.set_drag_action(id, Some(DragAction::MoveFloating));
        self.move_floating_drag(id, ev);
    }

    /// `cmd_join_pane_mouse_move` (cmd-join-pane.c:303-341).
    #[expect(clippy::many_single_char_names, reason = "the C's x, y, lx, ly names")]
    fn move_floating_drag(&mut self, id: ClientId, ev: &MouseEvent) {
        let Some(found) = ev.target.pane_found(&self.model) else {
            self.set_drag_action(id, None);
            return;
        };
        let (Some(w), Some(p)) = (found.window, found.pane) else {
            return;
        };
        let (x, y) = ev.window_position((ev.input.x, ev.input.y));
        let (lx, ly) = ev.window_position((ev.input.lx, ev.input.ly));
        if x == lx && y == ly {
            return;
        }
        let Some(mut g) = self
            .model
            .windows
            .get_mut(&w)
            .and_then(|x| x.layout.floating_cell_mut(p))
            .copied()
        else {
            return;
        };
        g.xoff = g.xoff.wrapping_add(i32::try_from(x - lx).unwrap_or(0));
        g.yoff = g.yoff.wrapping_add(i32::try_from(y - ly).unwrap_or(0));
        self.set_floating_geometry(w, p, g);
    }

    /// `resize-pane -M` on a floating pane (cmd-resize-pane.c:213-219):
    /// it becomes active and the drag resizes it.
    pub(crate) fn resize_floating_start(
        &mut self,
        id: ClientId,
        w: WindowId,
        p: PaneId,
        ev: &MouseEvent,
    ) {
        self.model.switch_active(w, p);
        self.set_drag_action(id, Some(DragAction::ResizeFloating));
        self.resize_floating_drag(id, ev);
    }

    /// `cmd_resize_pane_mouse_resize_move_floating` (cmd-resize-pane.c:
    /// 230-355): the corner or border the drag was last on follows the
    /// pointer (the cell next to a corner counts as the corner); the top
    /// border moves the pane instead.
    #[expect(
        clippy::many_single_char_names,
        clippy::similar_names,
        reason = "the C's x, y, sx, sy, lx, ly names"
    )]
    fn resize_floating_drag(&mut self, id: ClientId, ev: &MouseEvent) {
        let Some(found) = ev.target.pane_found(&self.model) else {
            self.set_drag_action(id, None);
            return;
        };
        let (Some(w), Some(p)) = (found.window, found.pane) else {
            return;
        };
        let Some(rect) = self.model.panes.get(&p).map(|x| x.rect) else {
            return;
        };
        let Some(lc) = self
            .model
            .windows
            .get_mut(&w)
            .and_then(|x| x.layout.floating_cell_mut(p))
            .copied()
        else {
            return;
        };
        let (x, y) = ev.window_position((ev.input.x, ev.input.y));
        let (lx, ly) = ev.window_position((ev.input.lx, ev.input.ly));
        let (sx, sy) = (i64::from(rect.sx), i64::from(rect.sy));
        let (pxoff, pyoff) = (i64::from(rect.xoff), i64::from(rect.yoff));
        // cmd-resize-pane.c:250-260: a reserved scrollbar is inside.
        let (fx, fsx) = self.model.full_columns(p).unwrap_or((pxoff, sx));
        let left = fx - 1;
        let right = fx + fsx;
        let (gsx, gsy) = (i64::from(lc.sx), i64::from(lc.sy));
        let (gx, gy) = (i64::from(lc.xoff), i64::from(lc.yoff));
        let min = i64::from(vtmux_core::layout::PANE_MINIMUM);
        let top = ly == pyoff - 1;
        let bottom = ly == pyoff + sy;
        let at_left = lx == left || lx == left + 1;
        let at_right = lx == right + 1 || lx == right;
        // (sx, sy, xoff, yoff), or None to leave it.
        let new = if at_left && top {
            Some((
                (gsx + lx - x).max(min),
                (gsy + ly - y).max(min),
                x + 1,
                y + 1,
            ))
        } else if at_right && top {
            Some(((x - gx).max(min), (gsy + ly - y).max(min), gx, y + 1))
        } else if at_left && bottom {
            let nsy = y - gy;
            (nsy >= min).then_some(((gsx + lx - x).max(min), nsy, x + 1, gy))
        } else if at_right && bottom {
            Some(((x - gx).max(min), (y - gy).max(min), gx, gy))
        } else if lx == right {
            let nsx = x - gx;
            (nsx >= min).then_some((nsx, gsy, gx, gy))
        } else if lx == left {
            let nsx = gsx + lx - x;
            (nsx >= min).then_some((nsx, gsy, x + 1, gy))
        } else if bottom {
            let nsy = y - gy;
            (nsy >= min).then_some((gsx, nsy, gx, gy))
        } else if top {
            Some((gsx, gsy, gx + x - lx, y + 1))
        } else {
            None
        };
        let Some((nsx, nsy, nx, ny)) = new else {
            return;
        };
        let g = vtmux_core::layout::Geometry::new(
            u32::try_from(nsx).unwrap_or(u32::MAX),
            u32::try_from(nsy).unwrap_or(u32::MAX),
            i32::try_from(nx).unwrap_or(i32::MAX),
            i32::try_from(ny).unwrap_or(i32::MAX),
        );
        self.set_floating_geometry(w, p, g);
    }

    /// `window_copy_start_drag` (window-copy.c:7084-7151) for client `id`:
    /// with the mouse's pane in copy mode and the drag's start in it, the
    /// copy callbacks are installed and the selection starts there.
    pub(crate) fn copy_start_drag(&mut self, id: Option<ClientId>, ev: &MouseEvent) {
        let Some(id) = id else {
            return;
        };
        let Some(p) = ev.target.pane_found(&self.model).and_then(|f| f.pane) else {
            return;
        };
        // window-copy.c:7072, 7101: copy or view mode.
        let top = self.model.panes.get(&p).and_then(|x| x.modes.first());
        if top.and_then(crate::mode::Mode::as_copy).is_none() {
            return;
        }
        let Some(start) = ev.at_last(&self.model, p).map(usize_pair) else {
            return;
        };
        self.set_drag_action(id, Some(DragAction::CopySelection));
        let current = ev.at(&self.model, p).map(usize_pair);
        let now = Instant::now();
        self.with_mode(p, |m, env| {
            if let Some(m) = m.as_copy_mut() {
                m.start_drag(env, start, current, now);
            }
        });
    }

    /// `window_copy_scroll`'s inputs for client `id` and pane `p`: the
    /// event's row (`m->y`; 0 with no event, the top of the bar) as a row
    /// of the pane, where the drag grabbed the slider (`mouse_slider_mpos`)
    /// and the slider's and bar's heights. tmux reads the slider as last
    /// drawn (`wp->sb_slider_h`): with no bar shown, 0 here. `None` with no
    /// client (`window_copy_cmd_scroll_to_mouse` and `copy-mode -S` need
    /// one). The row is in window coordinates (`my + tty_oy`).
    pub(crate) fn slider_input(
        &self,
        id: Option<ClientId>,
        ev: Option<&MouseEvent>,
        p: PaneId,
    ) -> Option<(i64, i64, u32, u32)> {
        let c = self.clients.get(&id?)?;
        let pane = self.model.panes.get(&p)?;
        let my = ev.map_or(0, |e| i64::from(e.input.y));
        let mpos = c.mouse.slider_mpos;
        let slider_h = if self.model.scrollbar_visible(p) {
            self.model.scrollbar_slider(p).1
        } else {
            0
        };
        let my = my + i64::from(c.view.oy);
        Some((my - i64::from(pane.rect.yoff), mpos, slider_h, pane.rect.sy))
    }

    /// `window_copy_move_mouse` (window-copy.c:7059-7082): before a copy
    /// mode command with a mouse event that is not the wheel, the cursor of
    /// the mouse's pane goes to the mouse, if that pane is in copy mode.
    pub(crate) fn copy_move_mouse(&mut self, ev: &MouseEvent) {
        if crate::input::mouse_wheel(ev.input.b) {
            return;
        }
        let Some(p) = ev.target.pane_found(&self.model).and_then(|f| f.pane) else {
            return;
        };
        let Some(at) = ev.at(&self.model, p).map(usize_pair) else {
            return;
        };
        // window-copy.c:7072, 7101: copy or view mode.
        let top = self.model.panes.get(&p).and_then(|x| x.modes.first());
        if top.and_then(crate::mode::Mode::as_copy).is_none() {
            return;
        }
        self.with_mode(p, |m, env| {
            if let Some(m) = m.as_copy_mut() {
                m.move_mouse(env, at);
            }
        });
    }

    /// `server_client_click_timer`: the click timers that are due fire a
    /// double click if a second click is waiting for a third.
    pub(crate) fn click_timers(&mut self, now: Instant) {
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.mouse.click_deadline.is_some_and(|d| d <= now))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let c = self.clients.get_mut(&id).expect("listed");
            c.mouse.click_deadline = None;
            let fire = c.mouse.triple.then_some(c.mouse.click_event).flatten();
            c.mouse.double = false;
            c.mouse.triple = false;
            if let Some(m) = fire {
                self.handle_mouse_input(id, m, Vec::new(), true);
            }
        }
        self.cmdq_process();
    }

    /// `server_client_reset_state` and `tty_update_mode` for the mouse
    /// modes of client `id`: with `mouse` on, button mode (all-motion when
    /// a pane of the window not in a mode asked for it); with it off, the
    /// active pane's own mode, none while it is in a mode. The bytes for a
    /// change, if any.
    pub(crate) fn outer_mouse_bytes(&mut self, id: ClientId) -> Vec<u8> {
        let Some(c) = self.clients.get(&id) else {
            return Vec::new();
        };
        let Some(s) = c.attached else {
            return Vec::new();
        };
        let kmous = c
            .term
            .as_ref()
            .is_some_and(|t| t.has(vtmux_core::term_features::Cap::Kmous));
        let prompt = c.status.prompt().is_some();
        let Some((_, w, active)) = self.model.current_of(s) else {
            return Vec::new();
        };
        let menu = self.model.windows.get(&w).and_then(|x| x.menu.as_ref());
        let overlay = c.popup.is_some() || menu.is_some();
        // A pane's screen is its mode's while it is in one
        // (window_pane_set_mode), and no mode's screen asks for the mouse.
        let pane_tracking = |p: &crate::model::Pane| {
            if p.modes.is_empty() {
                p.term.mouse_modes().tracking
            } else {
                MouseTracking::None
            }
        };
        // The screen whose modes count: the popup's, the menu's (all
        // motion unless it was opened without a mouse), the active pane's,
        // or the status line's (no mouse modes) under a prompt.
        let mut mode = if let Some(p) = c.popup.as_ref() {
            p.term.mouse_modes().tracking
        } else if let Some(m) = menu {
            if m.no_mouse {
                MouseTracking::None
            } else {
                MouseTracking::All
            }
        } else if prompt {
            MouseTracking::None
        } else {
            self.model
                .panes
                .get(&active)
                .map_or(MouseTracking::None, pane_tracking)
        };
        let tree = TreeId::Session(s);
        if self.model.number_option(tree, "mouse") != 0 {
            if !overlay {
                mode = MouseTracking::None;
                let any_all = self.model.windows.get(&w).is_some_and(|window| {
                    window.panes.panes.iter().any(|p| {
                        self.model
                            .panes
                            .get(p)
                            .is_some_and(|x| pane_tracking(x) == MouseTracking::All)
                    })
                });
                if any_all {
                    mode = MouseTracking::All;
                }
            }
            // server-client.c:2302-2305: auto-hide bars need motion.
            if self.model.number_option(tree, "focus-follows-mouse") != 0
                || self.model.scrollbars(w).auto_hide()
            {
                mode = MouseTracking::All;
            } else if mode != MouseTracking::All {
                mode = MouseTracking::Button;
            }
        }
        let c = self.clients.get_mut(&id).expect("client");
        if c.mouse.outer == Some((mode, kmous)) {
            return Vec::new();
        }
        // `outer` is `None` after tty_invalidate (every mode set), so the
        // first update after the terminal starts always writes
        // (tty.c:2319-2320). A reply that brings `kmous` writes the modes
        // too: tty_update_features ends in tty_invalidate (tty.c:552-575).
        c.mouse.outer = Some((mode, kmous));
        if !kmous {
            return Vec::new();
        }
        let mut out = b"\x1b[?1006l\x1b[?1000l\x1b[?1002l\x1b[?1003l".to_vec();
        if mode != MouseTracking::None {
            out.extend_from_slice(b"\x1b[?1006h");
        }
        out.extend_from_slice(match mode {
            MouseTracking::All => b"\x1b[?1000h\x1b[?1002h\x1b[?1003h",
            MouseTracking::Button => b"\x1b[?1000h\x1b[?1002h",
            MouseTracking::Standard => b"\x1b[?1000h",
            MouseTracking::None => b"",
        });
        out
    }
}

/// `MOUSE_PARAM_MAX`, `MOUSE_PARAM_UTF8_MAX`, `MOUSE_PARAM_BTN_OFF` and
/// `MOUSE_PARAM_POS_OFF` (tmux.h:708-711).
const PARAM_MAX: u32 = 0xff;
const PARAM_UTF8_MAX: u32 = 0x7ff;
const PARAM_BUTTON_OFFSET: u32 = 0x20;
const PARAM_POSITION_OFFSET: u32 = 0x21;

/// `input_key_get_mouse` (input-keys.c:712-795): report `m` at `x`, `y` in
/// the pane for a program whose mouse modes are `modes`, or `None` when it
/// gets nothing. Motion needs button or all mode, a motion with no button
/// all mode. SGR (1006) only when the program asked for it and the outer
/// terminal sent SGR (an X10 release does not say which button); else
/// UTF-8 (1005) if asked, else X10 with the position clamped to 0xff.
/// There is no urxvt (1015) encoding.
#[must_use]
pub fn encode_mouse(modes: MouseModes, m: &MouseInput, x: u32, y: u32) -> Option<Vec<u8>> {
    let motion = matches!(modes.tracking, MouseTracking::Button | MouseTracking::All);
    if drag(m.b) && !motion {
        return None;
    }
    if !modes.any() {
        return None;
    }
    let all = modes.tracking == MouseTracking::All;
    let moved = match m.sgr {
        Some(g) => drag(g.b) && release(g.b),
        None => drag(m.b) && release(m.b) && release(m.lb),
    };
    if moved && !all {
        return None;
    }
    if let Some(g) = m.sgr.filter(|_| modes.sgr) {
        let end = if g.release { 'm' } else { 'M' };
        return Some(
            format!(
                "\x1b[<{};{};{}{end}",
                g.b,
                x.saturating_add(1),
                y.saturating_add(1)
            )
            .into_bytes(),
        );
    }
    let mut out = b"\x1b[M".to_vec();
    if modes.utf8 {
        let max = PARAM_UTF8_MAX - PARAM_POSITION_OFFSET;
        if m.b > PARAM_UTF8_MAX - PARAM_BUTTON_OFFSET || x > max || y > max {
            return None;
        }
        for v in [
            m.b + PARAM_BUTTON_OFFSET,
            x + PARAM_POSITION_OFFSET,
            y + PARAM_POSITION_OFFSET,
        ] {
            push_split2(&mut out, v);
        }
        return Some(out);
    }
    // input_key_get_mouse (input-keys.c): `b + MOUSE_PARAM_BTN_OFF` wraps in
    // u_int, then a sum over MOUSE_PARAM_MAX drops the event.
    let button = m.b.wrapping_add(PARAM_BUTTON_OFFSET);
    if button > PARAM_MAX {
        return None;
    }
    for v in [
        button,
        x.saturating_add(PARAM_POSITION_OFFSET).min(PARAM_MAX),
        y.saturating_add(PARAM_POSITION_OFFSET).min(PARAM_MAX),
    ] {
        out.push(u8::try_from(v).unwrap_or(u8::MAX));
    }
    Some(out)
}

/// `input_key_split2` (input-keys.c:351-360): one value as one byte, or
/// two in UTF-8's shape past 0x7f.
fn push_split2(out: &mut Vec<u8>, v: u32) {
    let byte = |v: u32| u8::try_from(v & 0xff).unwrap_or(u8::MAX);
    if v > 0x7f {
        out.push(byte((v >> 6) | 0xc0));
        out.push(byte((v & 0x3f) | 0x80));
    } else {
        out.push(byte(v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Sgr;

    fn modes(tracking: MouseTracking, utf8: bool, sgr: bool) -> MouseModes {
        MouseModes {
            tracking,
            utf8,
            sgr,
        }
    }

    fn sgr(b: u32, release: bool) -> MouseInput {
        MouseInput {
            b: if release { 3 } else { b },
            sgr: Some(Sgr { b, release }),
            ..MouseInput::default()
        }
    }

    fn x10(b: u32, lb: u32) -> MouseInput {
        MouseInput {
            b,
            lb,
            ..MouseInput::default()
        }
    }

    #[test]
    fn huge_button_or_position_never_overflows() {
        for b in [4_294_967_264, u32::MAX, 224, 223] {
            let m = modes(MouseTracking::All, true, false);
            assert_eq!(
                encode_mouse(m, &x10(b, 0), u32::MAX - 1, u32::MAX - 1),
                None
            );
            let m = modes(MouseTracking::All, false, false);
            assert_eq!(
                encode_mouse(m, &x10(b, 0), u32::MAX - 1, u32::MAX - 1).is_some(),
                b != 224,
                "b={b}"
            );
        }
        let m = modes(MouseTracking::All, false, true);
        assert!(encode_mouse(m, &sgr(u32::MAX, false), u32::MAX, u32::MAX).is_some());
    }

    /// Bytes from a tmux 3.8 probe (button 4294967264 / `u32::MAX` / 224 / 223
    /// at 3,3 in 1003 mode, no UTF-8, no SGR).
    #[test]
    fn legacy_button_wraps_like_tmux() {
        let m = modes(MouseTracking::All, false, false);
        let at = |b| encode_mouse(m, &x10(b, 0), 2, 2);
        assert_eq!(at(4_294_967_264).unwrap(), b"\x1b[M\x00##");
        assert_eq!(at(u32::MAX).unwrap(), b"\x1b[M\x1f##");
        assert_eq!(at(223).unwrap(), b"\x1b[M\xff##");
        assert_eq!(at(224), None);
    }

    #[test]
    fn no_mode_gets_nothing() {
        let m = modes(MouseTracking::None, true, true);
        assert_eq!(encode_mouse(m, &sgr(0, false), 1, 2), None);
    }

    #[test]
    fn sgr_needs_both_sides() {
        let m = modes(MouseTracking::Standard, false, true);
        assert_eq!(
            encode_mouse(m, &sgr(0, true), 4, 2).unwrap(),
            b"\x1b[<0;5;3m"
        );
        // An X10 report to an SGR program: X10.
        assert_eq!(encode_mouse(m, &x10(0, 3), 4, 2).unwrap(), b"\x1b[M %#");
    }

    #[test]
    fn motion_needs_button_or_all_mode() {
        let drag = sgr(32, false);
        let standard = modes(MouseTracking::Standard, false, true);
        assert_eq!(encode_mouse(standard, &drag, 0, 0), None);
        let button = modes(MouseTracking::Button, false, true);
        assert_eq!(encode_mouse(button, &drag, 0, 0).unwrap(), b"\x1b[<32;1;1M");
        // Motion with no button: all mode only.
        let moved = sgr(35, false);
        assert_eq!(encode_mouse(button, &moved, 0, 0), None);
        let all = modes(MouseTracking::All, false, true);
        assert_eq!(encode_mouse(all, &moved, 0, 0).unwrap(), b"\x1b[<35;1;1M");
        let x10_moved = x10(35, 3);
        assert_eq!(encode_mouse(button, &x10_moved, 0, 0), None);
        assert_eq!(encode_mouse(all, &x10_moved, 0, 0).unwrap(), b"\x1b[MC!!");
    }

    #[test]
    fn x10_clamps_and_utf8_splits() {
        let x10_mode = modes(MouseTracking::Standard, false, false);
        assert_eq!(
            encode_mouse(x10_mode, &sgr(0, false), 300, 0).unwrap(),
            b"\x1b[M \xff!"
        );
        let utf8 = modes(MouseTracking::Standard, true, false);
        // 300 + 0x21 = 0x14d: 0xc5 0x8d.
        assert_eq!(
            encode_mouse(utf8, &sgr(0, false), 300, 0).unwrap(),
            b"\x1b[M \xc5\x8d!"
        );
        assert_eq!(encode_mouse(utf8, &sgr(0, false), 2100, 0), None);
    }
}
