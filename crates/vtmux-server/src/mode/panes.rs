//! `display-panes` (window-panes.c, `panes-mode`): a pane mode that shows
//! every pane of a window as a number over a copy of its screen and runs a
//! command on the pane whose number is typed.
//!
//! `cmd_choose_tree_exec` enters it with `window_pane_set_mode`
//! (cmd-choose-tree.c:100-113,148-152): `WINDOW_MODE_NO_STACK` (a mode
//! under it is not kept: entering another replaces it) and
//! `HIDE_PANE_STATUS`. Unless `-Z`, `init` zooms the pane (window-panes.c
//! :941-948) and the mode's exit unzooms it again if the window was not
//! zoomed before; a preview of the pane's screen is kept from before the
//! zoom.
//!
//! The screen is drawn by [`crate::render::panes`] each frame from what
//! the mode read when tmux draws: once at `init` and at every resize of
//! the pane ([`PanesMode::drawn`]: the layout, pane order and numbers, the
//! active pane, the pane screens and the format text). Panes made, killed,
//! swapped or selected afterwards are not in it, as in tmux. The styles and
//! colours are read at each frame, where tmux's are in the drawing already.
//! A `MouseDown1Pane` chooses the pane whose box it is on
//! ([`crate::render::panes::panes_pane_at`], the areas tmux records while
//! drawing).
//!
//! `HIDE_PANE_STATUS` gives the zoomed pane the row its status line would
//! have taken under `pane-border-status` (window.c:2936-2940 into
//! `layout_fix_panes`: [`crate::model::Model::fix_panes`] and the scene).
//! `HIDE_SCROLLBARS` is [`crate::mode::Mode::hides_scrollbars`];
//! `FILL_WINDOW` is for drawing, where panes-mode's screen fills the pane.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use vtmux_core::cmd::{ArgValue, Args, CmdError, CommandList};
use vtmux_core::error::EdgeError;
use vtmux_core::ids::{PaneId, SessionId, WindowId};
use vtmux_core::keys::{Key, MouseKind, MouseLocation};
use vtmux_core::layout::{Layout, Path};
use vtmux_core::options::TreeId;
use vtmux_vt::Snapshot;

use super::{Mode, PaneMode, copy};
use crate::cmdq::Source;
use crate::server::{ClientId, Server};
use crate::target::{Found, Origin};

/// `args_make_commands_state`'s command: a `{ }` block, or text the pane's
/// id is filled into (`select-pane -t "%%%"` when none is given).
#[derive(Clone, Debug)]
enum Template {
    Block(CommandList),
    Text(String),
}

/// A pane screen captured for `display-panes`: either a terminal snapshot
/// (`pane.term`) or an active copy/view mode whose colours are resolved
/// per client when drawing so `theme*`, `client_colours`, and `light_theme`
/// match each client.
#[derive(Clone, Debug)]
pub enum PanePreview {
    Snapshot(Snapshot),
    CopyMode {
        cols: u16,
        rows: u16,
        fallback: Snapshot,
    },
    PanesMode {
        fallback: Snapshot,
    },
}

impl PanePreview {
    #[must_use]
    pub const fn cols(&self) -> u16 {
        match self {
            Self::Snapshot(s) | Self::PanesMode { fallback: s } => s.cols,
            Self::CopyMode { cols, .. } => *cols,
        }
    }

    #[must_use]
    pub const fn rows(&self) -> u16 {
        match self {
            Self::Snapshot(s) | Self::PanesMode { fallback: s } => s.rows,
            Self::CopyMode { rows, .. } => *rows,
        }
    }
}

/// What `window_panes_draw_screen` read when it drew: the window's layout,
/// the tiled panes with the index each had, the active pane and every
/// pane's screen. Panes created, killed, swapped or selected afterwards
/// are not in the drawing until the pane is resized.
#[derive(Clone, Debug)]
pub struct Drawn {
    pub layout: Layout,
    /// The cell each pane had (`wp->layout_cell`): the pane's own in the
    /// layout, except while a command is moving panes between cells and a
    /// pane not yet reached still has its old one.
    pub cells: BTreeMap<PaneId, Path>,
    pub tiled: Vec<(PaneId, u32)>,
    /// The floating panes (`window_panes_pane_floating`: floating in the
    /// full layout) with their indexes, bottom of the z-order first.
    pub floating: Vec<(PaneId, u32)>,
    /// None for a source window emptied by join-pane before it goes
    /// (`w->active == wp` is then never true).
    pub active: Option<PaneId>,
    pub screens: BTreeMap<PaneId, PanePreview>,
    /// `display-panes-format` expanded for each tiled pane then (it shows
    /// the pane's size and title of that moment); empty when unset.
    pub formats: BTreeMap<PaneId, String>,
    /// `display-panes-format` was not empty then.
    pub format_set: bool,
    /// The size of the drawing: the pane's.
    pub size: (u16, u16),
}

/// `struct window_panes_modedata`.
#[derive(Clone, Debug)]
pub struct PanesMode {
    /// The session of the command's target (`data->session`).
    pub session: SessionId,
    /// `-s`, or the target's, session and window the numbers are for.
    pub source_session: SessionId,
    pub source_window: WindowId,
    /// `-N`: keys other than `q` and Escape do nothing.
    pub ignore_keys: bool,
    /// The window was not zoomed and `-Z` was not given: leaving unzooms
    /// (`data->zoomed == 0`).
    unzoom_on_exit: bool,
    /// The target pane's screen from before entering `panes-mode` and before
    /// any zoom (`data->preview`, window-panes.c).
    pub preview: Option<PanePreview>,
    /// What the numbers were last drawn from (window-panes.c draws at
    /// `init` and in `resize`, not again); none until the source window
    /// was found.
    pub drawn: Option<Drawn>,
    /// When the timeout ends the mode; none for `-d 0`.
    deadline: Option<Instant>,
    template: Template,
    source: Option<Rc<Source>>,
    /// `-k`: the pane is killed when the mode ends.
    pub kill: bool,
    /// The key mode of the mode's screen (`#{pane_key_mode}`).
    pub key_mode: vtmux_vt::KeyMode,
}

impl PaneMode for PanesMode {
    fn name(&self) -> &'static str {
        "panes-mode"
    }

    /// No key table: keys reach [`Server::panes_key`].
    fn key_table(&self, _vi: bool) -> Option<&'static str> {
        None
    }

    fn takes_commands(&self) -> bool {
        false
    }

    fn set_prefix(&mut self, _n: u32) {}

    fn command(
        &mut self,
        _env: &copy::Env,
        name: &str,
        _args: &[String],
        _read_only_client: bool,
    ) -> Result<copy::Outcome, copy::CommandError> {
        Err(copy::CommandError::NotImplemented(name.to_owned()))
    }
}

/// `cmd_choose_tree_exec` for `display-panes`: `window_pane_set_mode` and
/// `window_panes_init` (window-panes.c:906-975).
///
/// # Errors
/// An invalid `-d`.
pub fn enter(
    server: &mut Server,
    p: PaneId,
    args: &Args,
    found: Found,
    source: Found,
    cmd_source: Option<Rc<Source>>,
) -> Result<(), CmdError> {
    let Some(pane) = server.model.panes.get(&p) else {
        return Ok(());
    };
    // window_pane_set_mode: already in it, nothing happens.
    if matches!(pane.modes.first(), Some(Mode::Panes(_))) {
        return Ok(());
    }
    let w = pane.window;
    let delay = if args.flag('d') {
        args.number('d', 0, i64::from(u32::MAX))
            .map_err(|cause| EdgeError::BadNumber {
                what: "delay",
                cause,
            })?
    } else {
        server
            .model
            .number_option(TreeId::Window(w), "display-panes-time")
    };
    let session = found.session.ok_or(EdgeError::NoCurrentTarget)?;
    let (source_session, source_window) = if args.flag('s') {
        (source.session, source.window)
    } else {
        (found.session, found.window)
    };
    let template = match args.positionals.first() {
        Some(ArgValue::Commands(list)) => Template::Block(list.clone()),
        Some(value) => Template::Text(value.text().into_owned()),
        None => Template::Text("select-pane -t \"%%%\"".to_owned()),
    };
    let zoom = !args.flag('Z')
        && !server
            .model
            .windows
            .get(&w)
            .is_some_and(crate::model::Window::zoomed);
    let mode = PanesMode {
        session,
        source_session: source_session.ok_or(EdgeError::NoCurrentTarget)?,
        source_window: source_window.ok_or(EdgeError::NoCurrentTarget)?,
        ignore_keys: args.flag('N'),
        unzoom_on_exit: zoom,
        // window-panes.c (4ec605a4): always capture the pane's current
        // screen before entering `panes-mode` and before any zoom (including
        // `-Z` and already-zoomed windows).
        preview: server.model.pane_preview(p),
        drawn: None,
        deadline: (delay != 0)
            .then(|| Instant::now() + Duration::from_millis(u64::try_from(delay).unwrap_or(0))),
        template,
        source: cmd_source,
        kill: args.flag('k'),
        key_mode: crate::mode::screen_key_mode(&server.model),
    };
    // window.c:1755-1756 resets a mode that is not stacked first; the only
    // such mode is this one, and a pane already in it returned above.
    let pane = server.model.panes.get_mut(&p).expect("pane");
    let previous = pane.modes.first().map(Mode::name);
    pane.modes.insert(0, Mode::Panes(Box::new(mode)));
    // window_panes_init: `window_zoom(wp)` (a single-pane window stays as
    // it is) and `server_redraw_window`.
    if zoom && server.model.zoom(w, p) {
        server.model.redraw(crate::model::Redraw::Window(w));
    }
    server.model.panes_redrawn(p);
    server.model.mode_changed(p);
    server
        .model
        .fire_mode_changed(p, previous, Some("panes-mode"), true);
    Ok(())
}

impl crate::model::Model {
    /// The screen `q` shows right now: its active copy/view mode if one is
    /// on top, else its base terminal screen (window-panes.c).
    fn pane_preview(&self, q: PaneId) -> Option<PanePreview> {
        let pane = self.panes.get(&q)?;
        let fallback = vtmux_vt::snapshot(&pane.term);
        if let Some(copy) = pane.modes.first().and_then(Mode::as_copy) {
            let (sx, sy) = copy.size();
            Some(PanePreview::CopyMode {
                cols: u16::try_from(sx).unwrap_or(u16::MAX),
                rows: u16::try_from(sy).unwrap_or(u16::MAX),
                fallback,
            })
        } else if matches!(pane.modes.first(), Some(Mode::Panes(_))) {
            Some(PanePreview::PanesMode { fallback })
        } else {
            Some(PanePreview::Snapshot(fallback))
        }
    }

    /// `window_panes_draw_screen`'s reading of the source window, kept in
    /// pane `p`'s mode at the moment it runs: `window_panes_init`, or
    /// `window_pane_resize` while a command's `layout_fix_panes` is still
    /// walking the panes (a pane not yet reached has its old size, which
    /// the format shows). Nothing changes if the window is gone
    /// (`window_panes_get_source` fails and the old drawing stays).
    pub(crate) fn panes_redrawn(&mut self, p: PaneId) {
        let Some(Mode::Panes(m)) = self.panes.get(&p).and_then(|x| x.modes.first()) else {
            return;
        };
        let Some(window) = self.windows.get(&m.source_window) else {
            return;
        };
        // window_panes_pane_floating: the cell in the full layout.
        let full = &window.full_layout().root;
        let floats = |q: PaneId| {
            full.find_pane(q)
                .is_some_and(|at| full.get(&at).is_floating())
        };
        let tiled: Vec<(PaneId, u32)> = window
            .panes
            .panes
            .iter()
            .filter(|q| !floats(**q))
            .filter_map(|q| Some((*q, self.pane_index(*q)?)))
            .collect();
        let floating: Vec<(PaneId, u32)> = window
            .panes
            .z_order
            .iter()
            .rev()
            .filter(|q| floats(**q))
            .filter_map(|q| Some((*q, self.pane_index(*q)?)))
            .collect();
        let screens = window
            .panes
            .panes
            .iter()
            .filter_map(|&q| {
                // window-panes.c: `s = (wp == data->wp ? &wp->base : wp->screen)`.
                let screen = if q == p {
                    PanePreview::Snapshot(vtmux_vt::snapshot(&self.panes.get(&q)?.term))
                } else {
                    self.pane_preview(q)?
                };
                Some((q, screen))
            })
            .collect();
        let layout = window.full_layout();
        let cells: BTreeMap<PaneId, Path> = window
            .panes
            .panes
            .iter()
            .filter_map(|q| Some((*q, self.pane_cell(window, *q)?)))
            .collect();
        let format = self
            .options
            .get(
                TreeId::Window(self.panes[&p].window),
                "display-panes-format",
            )
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default();
        let formats = match (source_link(self, m), &self.format_base) {
            (Some((session, index)), Some(base)) if !format.is_empty() => tiled
                .iter()
                .chain(&floating)
                .map(|(q, _)| {
                    let found = Found {
                        session: Some(session),
                        index: Some(index),
                        window: Some(m.source_window),
                        pane: Some(*q),
                        new_index: None,
                    };
                    let ctx = crate::format_ctx::Ctx::new(self, &base.0, &base.1, found);
                    (*q, vtmux_core::format::expand_str(&format, &ctx))
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        let term = &self.panes[&p].term;
        let drawn = Drawn {
            layout: layout.clone(),
            cells,
            tiled,
            floating,
            active: window.panes.active,
            screens,
            formats,
            format_set: !format.is_empty(),
            size: (term.cols(), term.rows()),
        };
        if let Some(Mode::Panes(m)) = self.panes.get_mut(&p).and_then(|x| x.modes.first_mut()) {
            m.drawn = Some(drawn);
        }
    }

    /// `window_panes_resize` through `window_pane_resize`: a pane of window
    /// `w` in panes mode that changed size is drawn again.
    pub(crate) fn panes_resized(&mut self, w: WindowId) {
        let Some(window) = self.windows.get(&w) else {
            return;
        };
        let stale: Vec<PaneId> = window
            .panes
            .panes
            .iter()
            .copied()
            .filter(|q| {
                self.panes.get(q).is_some_and(|x| {
                    matches!(x.modes.first(), Some(Mode::Panes(m))
                        if m.drawn.as_ref().is_none_or(|d| d.size != (x.term.cols(), x.term.rows())))
                })
            })
            .collect();
        for q in stale {
            self.panes_redrawn(q);
        }
    }
}

impl PanesMode {
    /// `window_panes_free`: unzoom if the mode zoomed the window.
    pub(crate) fn leave(&self, model: &mut crate::model::Model, p: PaneId) {
        let Some(w) = model.panes.get(&p).map(|x| x.window) else {
            return;
        };
        // server_unzoom_window, then server_redraw_window.
        model.redraw(crate::model::Redraw::Window(w));
        if self.unzoom_on_exit {
            model.unzoom(w);
        }
    }

    /// The soonest the timeout ends the mode.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

/// `window_panes_get_source`: the session that shows the source window and
/// the window's index in it, falling back to the command's session.
#[must_use]
pub fn source_link(model: &crate::model::Model, m: &PanesMode) -> Option<(SessionId, u32)> {
    model.windows.get(&m.source_window)?;
    let index_in = |s: SessionId| {
        model
            .sessions
            .get(&s)?
            .windows
            .iter()
            .find_map(|(i, w)| (*w == m.source_window).then_some(*i))
    };
    if let Some(i) = index_in(m.source_session) {
        return Some((m.source_session, i));
    }
    model.sessions.get(&m.session)?;
    Some((
        m.session,
        index_in(m.session).unwrap_or(model.sessions[&m.session].current),
    ))
}

impl Server {
    /// The panes mode on pane `p`, if it is the shown mode.
    fn panes_of(&self, p: PaneId) -> Option<&PanesMode> {
        let Mode::Panes(m) = self.model.panes.get(&p)?.modes.first()? else {
            return None;
        };
        Some(m)
    }

    /// `window_panes_key` (window-panes.c:1080-1099), for a key from client
    /// `c`: `q` and Escape leave; the number or letter of a pane, or a
    /// `MouseDown1Pane` on its box (`at`, the event's position in the
    /// mode's pane), runs the command on it and leaves; any other key
    /// leaves unless it is the mouse or `-N`.
    pub(crate) fn panes_key(&mut self, p: PaneId, c: ClientId, key: Key, at: Option<(u32, u32)>) {
        let key = key.without_flags();
        if key == Key::ascii(0x1b) || key == Key::ascii(b'q') {
            self.reset_mode(p);
            return;
        }
        let Some(m) = self.panes_of(p) else { return };
        let ignore = m.ignore_keys;
        let target = if ignore {
            None
        } else if key.is_mouse() {
            // window_panes_get_target: only MouseDown1Pane, inside the pane.
            let ds = self
                .model
                .panes
                .get(&p)
                .map(|x| (u32::from(x.term.cols()), u32::from(x.term.rows())));
            match (ds, at) {
                (Some(ds), Some(at))
                    if key == Key::mouse(MouseKind::Down, 1, MouseLocation::Pane) =>
                {
                    crate::render::panes::panes_pane_at(m, ds, at)
                }
                _ => None,
            }
        } else {
            self.panes_key_pane(m, key)
        };
        let Some(target) = target else {
            if !ignore && !key.is_mouse() {
                self.reset_mode(p);
            }
            return;
        };
        let w = self.model.panes.get(&p).map(|x| x.window);
        if let Some(w) = w
            && self
                .model
                .windows
                .get(&w)
                .is_some_and(crate::model::Window::zoomed)
        {
            self.model.unzoom(w);
        }
        if let Some(m) = self.panes_of(p).cloned() {
            self.panes_run(&m, c, target);
        }
        self.reset_mode(p);
    }

    /// `window_panes_key_pane`: digits are indexes 0 to 9, `a` to `z`
    /// 10 to 35; a key with modifiers is none.
    fn panes_key_pane(&self, m: &PanesMode, key: Key) -> Option<PaneId> {
        let k = key.code();
        let index = if (u64::from(b'0')..=u64::from(b'9')).contains(&k) {
            k - u64::from(b'0')
        } else if key.modifiers() == 0
            && (u64::from(b'a')..=u64::from(b'z')).contains(&key.base().code())
        {
            10 + key.base().code() - u64::from(b'a')
        } else {
            return None;
        };
        let w = self.model.windows.get(&m.source_window)?;
        let base = u64::from(self.model.pane_base_index(m.source_window));
        let at = usize::try_from(index.checked_sub(base)?).ok()?;
        w.panes.panes.get(at).copied()
    }

    /// `window_panes_run_command`: the template with the pane's id
    /// (`%N`) filled in, queued for the client; a template that does not
    /// parse is an error message there.
    fn panes_run(&mut self, m: &PanesMode, c: ClientId, target: PaneId) {
        let id = target.to_string();
        let calls = match &m.template {
            Template::Block(list) => Ok(vtmux_core::cmd::template::replace_list(list, &[id]).calls),
            Template::Text(text) => {
                let filled = vtmux_core::cmd::template::replace(text, &id, 1);
                let origin = Origin {
                    attached: self.client_session(c),
                    ..Origin::default()
                };
                crate::commands::run_shell::make_commands(
                    self,
                    Some(c),
                    origin,
                    m.source.as_deref(),
                    &ArgValue::Str(filled),
                )
            }
        };
        match calls {
            Ok(calls) => self.client_append(Some(c), calls),
            Err(msg) => self.client_error_message(Some(c), &msg),
        }
    }

    /// The soonest timeout of a panes mode.
    pub(crate) fn panes_deadline(&self) -> Option<Instant> {
        self.model
            .panes
            .values()
            .filter_map(|p| match p.modes.first() {
                Some(Mode::Panes(m)) => m.deadline(),
                _ => None,
            })
            .min()
    }

    /// `window_panes_timer_callback`: the display time is up, the mode goes.
    pub(crate) fn panes_timers(&mut self, now: Instant) {
        let due: Vec<PaneId> = self
            .model
            .panes
            .iter()
            .filter(|(_, p)| {
                matches!(p.modes.first(), Some(Mode::Panes(m)) if m.deadline().is_some_and(|d| d <= now))
            })
            .map(|(&id, _)| id)
            .collect();
        for p in due {
            self.reset_mode(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::prompt::tests::setup;

    fn enter_for(server: &mut Server, p: PaneId, words: &[&str]) -> Result<(), String> {
        let mut argv: Vec<Vec<u8>> = vec![b"display-panes".to_vec()];
        argv.extend(words.iter().map(|w| w.as_bytes().to_vec()));
        let calls = vtmux_core::cmd::parse_argv_bytes(&argv).map_err(|e| e.to_string())?;
        let found = Found::from_pane(&server.model, p);
        enter(server, p, &calls[0].args, found, found, None).map_err(|e| e.to_string())
    }

    /// window-panes.c:906-975: a single pane window has nothing to zoom, so
    /// the mode keeps the window as it is and leaving does not unzoom; `-d`
    /// is a number from 0; 0 has no timeout.
    #[test]
    fn entry_and_timeout() {
        let (mut server, p, _, _, dir) = setup();
        server.reset_mode_all(p);
        assert_eq!(
            enter_for(&mut server, p, &["-d", "x"]),
            Err("delay invalid".into())
        );
        assert_eq!(
            enter_for(&mut server, p, &["-d", "-1"]),
            Err("delay too small".into())
        );
        assert!(server.model.panes[&p].modes.is_empty());
        enter_for(&mut server, p, &["-d", "0"]).unwrap();
        assert_eq!(
            crate::mode::PaneMode::name(server.model.panes[&p].modes.first().unwrap()),
            "panes-mode"
        );
        assert!(server.panes_deadline().is_none());
        server.reset_mode_all(p);
        enter_for(&mut server, p, &["-d", "50"]).unwrap();
        let at = server.panes_deadline().expect("a timeout");
        server.panes_timers(at.checked_sub(Duration::from_millis(1)).unwrap());
        assert_eq!(server.model.panes[&p].modes.len(), 1);
        server.panes_timers(at);
        assert!(server.model.panes[&p].modes.is_empty());
        assert!(
            !server
                .model
                .windows
                .values()
                .any(crate::model::Window::zoomed)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// window-panes.c:1022-1037: digits are pane indexes, letters from 10,
    /// and a key with a modifier is none.
    #[test]
    fn keys_name_panes() {
        let (mut server, p, _, _, dir) = setup();
        server.reset_mode_all(p);
        enter_for(&mut server, p, &["-d", "0"]).unwrap();
        let m = server.panes_of(p).unwrap().clone();
        assert_eq!(server.panes_key_pane(&m, Key::ascii(b'0')), Some(p));
        assert_eq!(server.panes_key_pane(&m, Key::ascii(b'1')), None);
        assert_eq!(server.panes_key_pane(&m, Key::ascii(b'a')), None);
        assert_eq!(server.panes_key_pane(&m, Key::ascii(b'0').ctrl()), None);
        assert_eq!(server.panes_key_pane(&m, Key::ascii(b'a').meta()), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// window.c:1750-1756: copy mode over panes mode resets panes mode
    /// (exited and changed) and then enters copy mode (entered and changed)
    /// even though that left copy mode, which was under it, on top.
    #[test]
    fn copy_mode_over_panes_mode_fires_both() {
        let (mut server, p, _, _, dir) = setup();
        enter_for(&mut server, p, &["-d", "0"]).unwrap();
        assert_eq!(server.model.panes[&p].modes.len(), 2);
        server.model.events.clear();
        let entered = server.enter_copy_mode(p, false, |m| {
            crate::mode::CopyMode::new(
                &m.panes[&p].term,
                (20, 5),
                false,
                (false, false),
                false,
                None,
            )
        });
        assert!(entered);
        let names: Vec<String> = server
            .model
            .events
            .iter()
            .filter_map(|q| match q {
                crate::events::Queued::Event(e) => Some(e.name.clone()),
                crate::events::Queued::Focus(_)
                | crate::events::Queued::ProgramFocus
                | crate::events::Queued::Offset(_)
                | crate::events::Queued::Destroyed(_) => None,
            })
            .collect();
        assert_eq!(
            names,
            [
                "pane-mode-exited",
                "pane-mode-changed",
                "pane-mode-entered",
                "pane-mode-changed"
            ]
        );
        assert_eq!(server.model.panes[&p].modes.len(), 1);
        // Already on top: nothing at all.
        server.model.events.clear();
        assert!(!server.enter_copy_mode(p, false, |_| unreachable!()));
        assert!(server.model.events.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn two_pane_setup() -> (
        Server,
        SessionId,
        WindowId,
        PaneId,
        PaneId,
        std::path::PathBuf,
    ) {
        let dir = crate::server::snapshot::tests::temp_dir("dp");
        let (listener, socket) = crate::server::snapshot::tests::listener(&dir, "s");
        let mut server =
            Server::new(listener, socket, crate::server::ServerConfig::default()).unwrap();
        let s = server
            .create_session(crate::server::NewSession {
                name: Some("a".into()),
                window_name: Some("w".into()),
                argv: vec!["cat".into()],
                cwd: dir.clone(),
                cols: 60,
                rows: 12,
                client_env: Vec::new(),
                extra_env: Vec::new(),
                update_env: false,
                default_size: None,
                cell_pixels: (0, 0),
                group: None,
                control_chars: None,
            })
            .unwrap();
        let (_, w, p) = server.model.current_of(s).unwrap();
        crate::server::snapshot::tests::ok(
            &mut server,
            &dir,
            &["split-window", "-d", "-h", "-t", "a", "cat", "-"],
        );
        crate::server::snapshot::tests::ok(
            &mut server,
            &dir,
            &["set-option", "-w", "-t", "a", "display-panes-format", ""],
        );
        let q = server.model.windows[&w]
            .panes
            .panes
            .iter()
            .copied()
            .find(|&id| id != p)
            .expect("second pane");
        (server, s, w, p, q, dir)
    }

    fn test_caps(colours: u32, light_theme: bool) -> crate::render::Caps {
        crate::render::Caps {
            rgb: false,
            palette_colours: colours,
            theme_palette: false,
            sync: false,
            bce: true,
            setaf: true,
            setab: true,
            colours,
            overlay: false,
            no_am: false,
            light_theme,
            isolates: false,
            attrs: crate::render::Attrs::XTERM,
            hyperlinks: false,
            graphics: None,
        }
    }

    fn render_pane(
        server: &Server,
        s: SessionId,
        p: PaneId,
        caps: crate::render::Caps,
    ) -> Snapshot {
        let source = server.render_source();
        let (_, draw) = source.window(s, 60, 12, (0, 0), caps, None, None).unwrap();
        draw.panes[&p].content.as_ref().clone()
    }

    fn enter_scrolled_copy_mode(server: &mut Server, p: PaneId, prefix: &str) {
        let term = &mut server.model.panes.get_mut(&p).unwrap().term;
        for i in 1..=25 {
            term.feed(format!("{prefix}{i:02}\r\n").as_bytes());
        }
        let size = (
            usize::from(server.model.panes[&p].term.cols()),
            usize::from(server.model.panes[&p].term.rows()),
        );
        assert!(server.enter_copy_mode(p, false, |m| {
            crate::mode::CopyMode::new(&m.panes[&p].term, size, false, (false, false), false, None)
        }));
        let env = server.model.copy_env(p).unwrap();
        let Mode::Copy(cm) = server
            .model
            .panes
            .get_mut(&p)
            .unwrap()
            .modes
            .first_mut()
            .unwrap()
        else {
            panic!("expected copy mode");
        };
        for c in [
            "history-top",
            "start-of-line",
            "begin-selection",
            "cursor-right",
            "cursor-right",
            "cursor-right",
            "cursor-right",
        ] {
            cm.command(&env, c, &[], false).unwrap();
        }
    }

    fn row_slice(snap: &Snapshot, y: u16, x0: u16, x1: u16) -> String {
        (x0..x1)
            .map(|x| {
                snap.cell(x, y).map_or(" ", |c| {
                    if c.text.is_empty() {
                        " "
                    } else {
                        c.text.as_str()
                    }
                })
            })
            .collect()
    }

    /// window-panes.c / window-copy.c (tmux 3.8a 4ec605a4, #5812): in a
    /// 2-pane window, `display-panes` actually zooms `p` on enter and unzooms
    /// on exit; copy-mode scrollback, selection highlight, and position
    /// indicator are rendered with per-client theme colours (256-colour dark,
    /// 256-colour light, and 8-colour), and leaving `display-panes` preserves
    /// copy mode's selection and scroll position (both normal and `-Z`).
    #[test]
    fn display_panes_two_pane_zoom_copy_mode_and_client_themes() {
        let (mut server, s, w, p, _q, dir) = two_pane_setup();
        let pre_zoom_cols = server.model.panes[&p].term.cols();
        assert!(
            pre_zoom_cols < 60,
            "expected split pane narrower than window"
        );
        assert!(!server.model.windows[&w].zoomed());

        enter_scrolled_copy_mode(&mut server, p, "hist");
        let (scroll_before, sel_before) = match server.model.panes[&p].modes.first() {
            Some(Mode::Copy(cm)) => (cm.scroll_position(), cm.selection().unwrap()),
            _ => panic!("expected copy mode"),
        };
        assert!(scroll_before > 0);
        assert!(sel_before.present && sel_before.active);

        let gold = crate::render::compose::Theme::default()
            .colour(vtmux_core::colour::Colour::parse("darkgoldenrod").unwrap());
        let gray5 = crate::render::compose::Theme::default()
            .colour(vtmux_core::colour::Colour::parse("gray5").unwrap());
        let light_fg = crate::render::compose::Theme::default()
            .colour(vtmux_core::colour::Colour::parse("gray95").unwrap());
        assert_ne!(gray5, light_fg);

        // Normal entry: actually zooms the 2-pane window.
        enter_for(&mut server, p, &["-d", "0"]).unwrap();
        assert!(server.model.windows[&w].zoomed());
        assert_eq!(server.model.panes[&p].term.cols(), 60);
        let m = server.panes_of(p).unwrap();
        assert!(matches!(m.preview, Some(PanePreview::CopyMode { .. })));
        assert!(matches!(
            m.drawn.as_ref().unwrap().screens[&p],
            PanePreview::Snapshot(_)
        ));

        // 256-colour dark client: `darkgoldenrod` / `gray5`, scrollback, and
        // position indicator `[.../...]` on row 0.
        let snap_256 = render_pane(&server, s, p, test_caps(256, false));
        let top_left = row_slice(&snap_256, 0, 0, pre_zoom_cols);
        assert!(top_left.starts_with("hist01"), "{top_left:?}");
        assert!(
            top_left.contains('[') && top_left.contains('/'),
            "expected position indicator in {top_left:?}"
        );
        let selected = snap_256.cell(0, 0).unwrap().style;
        let unselected = snap_256.cell(5, 0).unwrap().style;
        assert_eq!(selected.bg, gold);
        assert_eq!(selected.fg, gray5);
        assert_ne!(unselected.bg, selected.bg);

        // 256-colour light client: `light-theme-black` = `gray95` (tmux 3.8a).
        let snap_light = render_pane(&server, s, p, test_caps(256, true));
        let selected_light = snap_light.cell(0, 0).unwrap().style;
        assert_eq!(selected_light.bg, gold);
        assert_eq!(selected_light.fg, light_fg);

        // 8-colour client: falls back to `Palette(3)` / `Palette(0)`.
        let snap_8 = render_pane(&server, s, p, test_caps(8, false));
        let selected_8 = snap_8.cell(0, 0).unwrap().style;
        assert_eq!(selected_8.bg, vtmux_vt::Color::Palette(3));
        assert_eq!(selected_8.fg, vtmux_vt::Color::Palette(0));

        // Leaving `display-panes` unzooms and preserves scroll & selection.
        server.reset_mode(p);
        assert!(!server.model.windows[&w].zoomed());
        assert_eq!(server.model.panes[&p].term.cols(), pre_zoom_cols);
        match server.model.panes[&p].modes.first() {
            Some(Mode::Copy(cm)) => {
                assert_eq!(cm.scroll_position(), scroll_before);
                assert_eq!(cm.selection(), Some(sel_before));
            }
            _ => panic!("expected copy mode after leaving display-panes"),
        }

        // `-Z` entry (no zoom): `preview` is still captured unconditionally
        // and rendered with copy-mode content and selection.
        enter_for(&mut server, p, &["-Z", "-d", "0"]).unwrap();
        assert!(!server.model.windows[&w].zoomed());
        let m = server.panes_of(p).unwrap();
        assert!(matches!(m.preview, Some(PanePreview::CopyMode { .. })));
        let snap_z = render_pane(&server, s, p, test_caps(256, false));
        let top_z = row_slice(&snap_z, 0, 0, pre_zoom_cols);
        assert!(top_z.starts_with("hist01"), "{top_z:?}");
        assert_eq!(snap_z.cell(0, 0).unwrap().style.bg, gold);
        assert_eq!(snap_z.cell(0, 0).unwrap().style.fg, gray5);

        server.reset_mode(p);
        match server.model.panes[&p].modes.first() {
            Some(Mode::Copy(cm)) => {
                assert_eq!(cm.scroll_position(), scroll_before);
                assert_eq!(cm.selection(), Some(sel_before));
            }
            _ => panic!("expected copy mode after leaving display-panes -Z"),
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    /// `choose-tree -Z` and `switch-mode -Z` zoom once their mode is on
    /// top and unzoom before the copy mode under them is shown again, so
    /// the copy mode never changes size and keeps its selection and scroll
    /// (window.c `window_pane_set_mode`, mode-tree.c `mode_tree_zoom`).
    #[test]
    fn zooming_tree_and_switch_modes_keep_the_copy_mode_under_them() {
        for words in [["choose-tree", "-Z"], ["switch-mode", "-Z"]] {
            let (mut server, _s, w, p, _q, dir) = two_pane_setup();
            let cols = server.model.panes[&p].term.cols();
            enter_scrolled_copy_mode(&mut server, p, "hist");
            let before = match server.model.panes[&p].modes.first() {
                Some(Mode::Copy(cm)) => (cm.scroll_position(), cm.selection().unwrap()),
                _ => panic!("expected copy mode"),
            };
            crate::server::snapshot::tests::ok(&mut server, &dir, &[words[0], words[1], "-t", "a"]);
            assert!(server.model.windows[&w].zoomed(), "{words:?}");
            assert_eq!(server.model.panes[&p].term.cols(), 60, "{words:?}");
            assert_eq!(server.model.panes[&p].modes.len(), 2, "{words:?}");
            server.reset_mode(p);
            assert!(!server.model.windows[&w].zoomed(), "{words:?}");
            assert_eq!(server.model.panes[&p].term.cols(), cols, "{words:?}");
            match server.model.panes[&p].modes.first() {
                Some(Mode::Copy(cm)) => {
                    assert_eq!(cm.scroll_position(), before.0, "{words:?}");
                    assert_eq!(cm.selection(), Some(before.1), "{words:?}");
                }
                _ => panic!("expected copy mode after {words:?}"),
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// `display-panes` shows another pane's (`q != p`) copy mode with
    /// 256-colour theme selection and position indicator, and also renders
    /// `Mode::View` with its position indicator on `p`.
    #[test]
    fn display_panes_shows_other_pane_copy_mode_and_view_mode() {
        let (mut server, sess, win, left, right, dir) = two_pane_setup();
        let left_cols = server.model.panes[&left].term.cols();
        let right_x = left_cols + 1; // vertical border sits at `left_cols`
        let right_cols = server.model.panes[&right].term.cols();

        // Put `right != left` in scrolled copy mode with selection.
        enter_scrolled_copy_mode(&mut server, right, "side");

        // Put `left` in `Mode::View` with scrollback lines.
        let left_size = (
            usize::from(left_cols),
            usize::from(server.model.panes[&left].term.rows()),
        );
        let mut view = crate::mode::ViewMode::new(left_size, false, None).unwrap();
        for i in 1..=25 {
            view.add(format!("view{i:02}\r\n").as_bytes());
        }
        let env = server.model.copy_env(left).unwrap();
        view.copy.command(&env, "history-top", &[], false).unwrap();
        let view_scroll = view.copy.scroll_position();
        assert!(view_scroll > 0);
        server
            .model
            .panes
            .get_mut(&left)
            .unwrap()
            .modes
            .insert(0, Mode::View(Box::new(view)));

        let gold = crate::render::compose::Theme::default()
            .colour(vtmux_core::colour::Colour::parse("darkgoldenrod").unwrap());
        let gray5 = crate::render::compose::Theme::default()
            .colour(vtmux_core::colour::Colour::parse("gray5").unwrap());

        enter_for(&mut server, left, &["-d", "0"]).unwrap();
        assert!(server.model.windows[&win].zoomed());
        let panes_mode = server.panes_of(left).unwrap();
        assert!(matches!(
            panes_mode.preview,
            Some(PanePreview::CopyMode { .. })
        ));
        assert!(matches!(
            panes_mode.drawn.as_ref().unwrap().screens[&right],
            PanePreview::CopyMode { .. }
        ));

        let snap = render_pane(&server, sess, left, test_caps(256, false));
        // Left pane (`left`, `Mode::View`): scrolled content + position indicator.
        let left_top = row_slice(&snap, 0, 0, left_cols);
        assert!(left_top.starts_with("view01"), "{left_top:?}");
        assert!(
            left_top.contains('[') && left_top.contains('/'),
            "expected view-mode position indicator in {left_top:?}"
        );

        // Right pane (`right != left`, `Mode::Copy`): scrolled content,
        // 256-colour selection, and position indicator.
        let right_top = row_slice(&snap, 0, right_x, right_x + right_cols);
        assert!(right_top.starts_with("side01"), "{right_top:?}");
        assert!(
            right_top.contains('[') && right_top.contains('/'),
            "expected copy-mode position indicator in {right_top:?}"
        );
        let right_sel = snap.cell(right_x, 0).unwrap().style;
        let right_unsel = snap.cell(right_x + 5, 0).unwrap().style;
        assert_eq!(right_sel.bg, gold);
        assert_eq!(right_sel.fg, gray5);
        assert_ne!(right_unsel.bg, right_sel.bg);

        // Leaving restores both panes cleanly.
        server.reset_mode(left);
        assert!(!server.model.windows[&win].zoomed());
        match server.model.panes[&left].modes.first() {
            Some(Mode::View(vm)) => assert_eq!(vm.copy.scroll_position(), view_scroll),
            _ => panic!("expected view mode after leaving display-panes"),
        }
        assert!(matches!(
            server.model.panes[&right].modes.first(),
            Some(Mode::Copy(_))
        ));

        let _ = std::fs::remove_dir_all(dir);
    }
}
