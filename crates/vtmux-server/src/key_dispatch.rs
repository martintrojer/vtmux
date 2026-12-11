//! An attached client's keys through the key tables
//! (server-client.c `server_client_key_callback`, 1435-1700): the prefix
//! and `prefix2` options, the client's table (`root`, `prefix`, or one
//! chosen by `switch-client -T`), `bind -r` repeat within `repeat-time`,
//! `prefix-timeout`, and `Any`.
//!
//! A pane in a mode looks keys up in the mode's table while the client is
//! in its default table.
//!
//! A read-only client's keys reach no pane and only bindings made of
//! `CMD_READONLY` commands run (server-client.c:1693-1702).
//!
//! Mouse keys are located first ([`crate::mouse`]); their binding's
//! commands start from the mouse's target and carry the event. Mouse keys
//! with no binding go to the pane under the pointer: its mode, or its
//! program in the mouse encoding it asked for.
//!
//! Not here yet: `assume-paste-time` (every terminal vtmux attaches to has
//! bracketed paste, which turns it off: server-client.c:1352).

use std::time::{Duration, Instant};

use vtmux_core::cmd::CommandList;
use vtmux_core::ids::SessionId;
use vtmux_core::keys::Key;
use vtmux_core::options::{OptionValue, TreeId, Value};

use std::path::PathBuf;

use crate::cmdq::{End, NewBatch, StepId, Work};
use crate::commands;
use crate::server::{ClientId, Server};
use crate::target::Origin;

/// A key waiting on a queue for `server_client_key_callback` (`struct
/// key_event` and its client).
#[derive(Debug)]
pub struct KeyEvent {
    pub client: ClientId,
    pub kind: KeyKind,
}

#[derive(Debug)]
pub enum KeyKind {
    /// A key and the bytes it came in (`event->buf`): none for a key
    /// `send-keys -K` gave.
    Key(crate::keys::Key, Vec<u8>),
    /// `KEYC_PASTE_START` / `KEYC_PASTE_END`
    /// (`server_client_is_bracket_paste`).
    Paste(bool),
    /// `KEYC_MOUSE` (or the click timer's `KEYC_DOUBLECLICK`, `double`)
    /// with its report and bytes, located when the callback runs.
    Mouse {
        input: crate::input::MouseInput,
        bytes: Vec<u8>,
        double: bool,
    },
}

/// A client's key state: `c->keytable`, `CLIENT_REPEAT`, `c->last_key`,
/// `c->repeat_timer`, and the two times `prefix-timeout` compares.
#[derive(Clone, Debug)]
pub struct ClientKeys {
    /// The table the next key is looked up in.
    pub table: String,
    /// `CLIENT_REPEAT`: a `bind -r` key ran and `repeat-time` has not passed.
    pub repeating: bool,
    /// The last repeating binding's key (`c->last_key`).
    pub last_key: Option<Key>,
    /// When the repeat timer fires.
    pub repeat_deadline: Option<Instant>,
    /// The client's last key (`c->activity_time`).
    pub activity: Instant,
    /// When the client entered its table (`keytable->activity_time`; tmux
    /// keeps it on the table, shared by the clients in it).
    pub table_since: Instant,
}

impl Default for ClientKeys {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            table: "root".to_owned(),
            repeating: false,
            last_key: None,
            repeat_deadline: None,
            activity: now,
            table_since: now,
        }
    }
}

impl Server {
    fn session_key_option(&self, s: SessionId, name: &str) -> Key {
        match self
            .model
            .options
            .get(TreeId::Session(s), name)
            .map(|e| &e.value)
        {
            Some(OptionValue::Single(Value::Key(k))) => *k,
            _ => Key::NONE,
        }
    }

    /// `server_client_get_key_table`: the session's `key-table`, or `root`.
    pub(crate) fn default_key_table(&self, id: ClientId) -> String {
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return "root".to_owned();
        };
        let name = self
            .model
            .options
            .get(TreeId::Session(s), "key-table")
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default();
        if name.is_empty() {
            "root".to_owned()
        } else {
            name
        }
    }

    /// `server_client_set_key_table`: `None` is the default table. The
    /// table is created if missing (`key_bindings_get_table(name, 1)`).
    pub(crate) fn set_key_table(&mut self, id: ClientId, name: Option<&str>) {
        let name = name.map_or_else(|| self.default_key_table(id), str::to_owned);
        self.key_bindings.ensure_table(&name);
        if let Some(c) = self.clients.get_mut(&id) {
            c.keys.table = name;
            c.keys.table_since = Instant::now();
            // Every table change in the key callback is followed by
            // server_status_client (server-client.c:1552-1686), as is the
            // repeat timer's (2332): #{client_key_table} and
            // #{client_prefix} show it.
            c.status.request_redraw();
        }
    }

    /// `server_client_repeat_time`: how long a repeating binding keeps
    /// the table, 0 for none.
    fn repeat_time(&self, id: ClientId, s: SessionId, key: Key, repeat: bool) -> u64 {
        if !repeat {
            return 0;
        }
        let tree = TreeId::Session(s);
        let mut time = self.model.number_option(tree, "repeat-time");
        if time == 0 {
            return 0;
        }
        let keys = &self.clients[&id].keys;
        if !keys.repeating || keys.last_key != Some(key) {
            let initial = self.model.number_option(tree, "initial-repeat-time");
            if initial != 0 {
                time = initial;
            }
        }
        u64::try_from(time).unwrap_or(0)
    }

    /// `server_client_repeat_timer`: repeat ends, back to the default table.
    pub(crate) fn expire_repeat(&mut self, now: Instant) {
        let due: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.keys.repeat_deadline.is_some_and(|d| d <= now))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let Some(c) = self.clients.get_mut(&id) else {
                continue;
            };
            c.keys.repeat_deadline = None;
            if c.keys.repeating {
                c.keys.repeating = false;
                self.set_key_table(id, None);
            }
        }
    }

    /// `server_client_key_callback` for a key from client `id`, after the
    /// activity update. `true` when the key was taken by the tables (a
    /// binding ran, or the prefix or a table switch swallowed it); `false`
    /// when it goes to the pane.
    pub(crate) fn handle_key(
        &mut self,
        id: ClientId,
        key: Key,
        mouse: Option<&crate::mouse::MouseEvent>,
    ) -> bool {
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return true;
        };
        if key == Key::FOCUS_IN || key == Key::FOCUS_OUT {
            return false;
        }
        // server-client.c:1500-1502: the affected pane is the mouse's, or
        // the client's.
        let mouse_found = mouse.and_then(|m| m.target.pane_found(&self.model));
        let wp = mouse_found.map_or_else(|| self.client_pane(id), |f| f.pane);
        // server-client.c:1531-1537: a pane in a mode uses the mode's table
        // instead of the default one.
        let mut table = self.clients[&id].keys.table.clone();
        if table == self.default_key_table(id)
            && let Some(mode_table) = wp.and_then(|p| self.model.mode_key_table(p))
        {
            self.key_bindings.ensure_table(mode_table);
            mode_table.clone_into(&mut table);
        }
        let mut first = table.clone();
        'table_changed: loop {
            // The prefix always switches to the prefix table, unless there.
            let prefix = self.session_key_option(s, "prefix");
            let prefix2 = self.session_key_option(s, "prefix2");
            let pressed = key.key_and_modifiers();
            if (pressed == prefix.key_and_modifiers() || pressed == prefix2.key_and_modifiers())
                && table != "prefix"
            {
                self.set_key_table(id, Some("prefix"));
                return true;
            }
            let was_repeating = self.clients[&id].keys.repeating;
            let mut lookup = pressed;
            loop {
                let binding = self
                    .key_bindings
                    .get(&table, lookup)
                    .map(|b| (b.key, b.repeat, b.commands.clone()));

                // prefix-timeout: a prefix table older than the timeout
                // reverts to the default table, unless a repeat holds it.
                let delay = self.model.number_option(TreeId::Server, "prefix-timeout");
                let keys = &self.clients[&id].keys;
                let age = keys.activity.saturating_duration_since(keys.table_since);
                if delay > 0
                    && table == "prefix"
                    && age > Duration::from_millis(u64::try_from(delay).unwrap_or(0))
                    && !(binding.as_ref().is_some_and(|b| b.1) && keys.repeating)
                {
                    self.set_key_table(id, None);
                    table.clone_from(&self.clients[&id].keys.table);
                    first.clone_from(&table);
                    continue 'table_changed;
                }

                if let Some((bkey, repeat, commands)) = binding {
                    // Repeating, but this binding does not: stop and try
                    // again from the default table.
                    let c = self.clients.get_mut(&id);
                    if let Some(c) = c.filter(|c| c.keys.repeating && !repeat) {
                        c.keys.repeating = false;
                        self.set_key_table(id, None);
                        table.clone_from(&self.clients[&id].keys.table);
                        first.clone_from(&table);
                        continue 'table_changed;
                    }
                    let time = self.repeat_time(id, s, bkey, repeat);
                    let Some(c) = self.clients.get_mut(&id) else {
                        return true;
                    };
                    if time == 0 {
                        c.keys.repeating = false;
                        self.set_key_table(id, None);
                    } else {
                        let keys = &mut c.keys;
                        keys.repeating = true;
                        keys.last_key = Some(bkey);
                        keys.repeat_deadline = Some(Instant::now() + Duration::from_millis(time));
                    }
                    // server-client.c:1635: server_status_client.
                    self.status_redraw_client(id);
                    self.run_binding(id, &commands, repeat, key, mouse, mouse_found);
                    return true;
                }
                if lookup == Key::ANY {
                    break;
                }
                lookup = Key::ANY;
            }
            // server-client.c:1653-1665: motion keys never leave the
            // prefix table.
            if key.mouse_kind() == Some(vtmux_core::keys::MouseKind::Move) {
                return false;
            }

            // Not in this table: if it is not the default table, or a
            // repeat is on, go back to the default table and try again.
            let repeating = self.clients[&id].keys.repeating;
            if table != self.default_key_table(id) || repeating {
                self.set_key_table(id, None);
                table.clone_from(&self.clients[&id].keys.table);
                if repeating {
                    first.clone_from(&table);
                }
                let Some(c) = self.clients.get_mut(&id) else {
                    return true;
                };
                c.keys.repeating = false;
                continue 'table_changed;
            }
            // Not in the default table either. A key that started in
            // another table is swallowed, not passed to the pane.
            if first != table && !was_repeating {
                self.set_key_table(id, None);
                return true;
            }
            return false;
        }
    }

    /// `key_bindings_dispatch` (key-bindings.c:756-786): the binding's
    /// commands are a new batch for the client (`CMDQ_STATE_REPEAT` for a
    /// repeating binding), at the end of its queue or, for a key a command
    /// handed over (`send-keys -K`), right after that command. A control
    /// client sees them in guards with flags 0; an attached terminal client
    /// gets a failure as its status-line message (`cmdq::End::Quiet`).
    fn run_binding(
        &mut self,
        id: ClientId,
        commands: &CommandList,
        repeat: bool,
        key: Key,
        mouse: Option<&crate::mouse::MouseEvent>,
        current: Option<crate::target::Found>,
    ) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        let Some(hello) = c.hello.as_ref() else {
            return;
        };
        let control = c.control.is_some();
        let mut item = commands::Item::new(Some(id), hello.cwd.clone());
        item.env = Some(std::rc::Rc::clone(&c.environ));
        item.utf8 = hello.flags.utf8;
        item.repeat = repeat;
        item.key = Some(key);
        // key_bindings_dispatch(..., event, &fs): a mouse key's commands
        // start from the mouse's target (cmdq_new_state's current) and see
        // its event.
        // server-client.c:1495-1496: from the mouse, else from the client
        // as it is now; a `switch-client -n` in the binding leaves it.
        let current = current
            .filter(|f| f.still_valid(&self.model))
            .or_else(|| {
                c.attached
                    .map(|s| crate::target::Found::from_session(&self.model, s))
            })
            .filter(|f| f.still_valid(&self.model));
        item.origin = Origin {
            attached: c.attached,
            inside_pane: None,
            current,
            mouse: mouse.map(|m| m.target),
        };
        item.mouse = mouse.cloned();
        if control {
            item.control = Some(0);
        }
        let calls = self.read_only_gate(id, &mut item, commands.calls.clone());
        let batch = NewBatch::new(item, calls, End::Quiet);
        if let Some(after) = self.key_after {
            self.key_after = self.cmdq_insert_batch(after, batch);
        } else {
            self.cmdq_append(Some(id), batch);
            self.cmdq_process();
        }
    }

    /// `server_client_set_session` for a client already attached
    /// (switch-client): the old session becomes `last_session`, the new
    /// one's activity is bumped, the client is redrawn and sized.
    pub(crate) fn switch_session(&mut self, id: ClientId, s: SessionId) {
        self.drain_events();
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        let old = c.attached;
        // server_client_set_session (server-client.c:460): a client given a
        // session counts as focused again, whatever its terminal last
        // reported.
        if let Some(c) = self.clients.get_mut(&id) {
            c.focused = true;
        }
        if self.clients[&id].control.is_some() {
            self.control_attach(id, s);
            // server-client.c:466: the window the client now sees is
            // fitted to it (a control client with a size of its own).
            self.recalculate_sizes();
        } else {
            let c = self.clients.get_mut(&id).expect("client");
            c.attached = Some(s);
            c.compositor.invalidate();
            // server-client.c:465.
            self.set_latest(s, id);
            self.model.session_attached_now(s);
            self.arm_lock_timer(s);
            if let Some(tty) = self
                .clients
                .get(&id)
                .and_then(|c| c.hello.as_ref())
                .and_then(|h| h.tty.clone())
            {
                self.refit_client(id, tty.cols, tty.rows, false);
            }
        }
        if let Some(c) = self.clients.get_mut(&id)
            && old.is_some_and(|o| o != s)
        {
            c.last_session = old;
        }
        // server_client_set_session: the old window loses the focus, the
        // new one gains it (server-client.c:462-467).
        if let Some(w) = old.and_then(|o| self.model.current_of(o)).map(|c| c.1) {
            self.update_focus(Some(w));
        }
        self.update_focus(self.client_window(id));
        self.session_attached_alerts(s);
        // server_client_set_session: status_timer_start,
        // client-session-changed (fired by control_attach for a control
        // client), then server_redraw_client.
        self.status_timer_start(id);
        if !self.is_control(id) {
            self.fire_session_changed(id, old);
        }
        self.redraw_client(id);
        // server-client.c:479.
        self.check_unattached();
    }

    /// `server_client_handle_key0` for a key or paste marker from client
    /// `id`: a message and the prompt see it at once (the queue may be
    /// waiting on the prompt); otherwise it is queued for
    /// [`Self::fire_key`], at the end of the client's queue or, for
    /// `send-keys -K`, after `after`. Returns the step the next key goes
    /// after when queued after `after`.
    pub(crate) fn handle_key0(
        &mut self,
        id: ClientId,
        kind: KeyKind,
        after: Option<StepId>,
    ) -> Option<StepId> {
        let c = self.clients.get_mut(&id).filter(|c| c.attached.is_some())?;
        // server-client.c:1785: a read-only client's messages and prompts
        // are not fed by keys.
        let read_only = c.flags.read_only;
        if !read_only && c.status.key() {
            return None;
        }
        let core = match &kind {
            KeyKind::Key(k, _) => k.to_core(),
            KeyKind::Paste(true) => Key::PASTE_START,
            KeyKind::Paste(false) => Key::PASTE_END,
            KeyKind::Mouse { .. } => Key::MOUSE,
        };
        // server-client.c:1792-1802: the overlay takes every key at once
        // (the queue may be waiting on the popup's command). A popup takes
        // every mouse event too, raw: it drags the popup or goes to its job
        // (popup_key_cb).
        let mouse = match &kind {
            KeyKind::Mouse { input, .. } => Some(*input),
            _ => None,
        };
        if !read_only && self.popup_key(id, core, mouse.as_ref()) {
            return None;
        }
        // server-client.c:1805: a key closes a dead pane kept by
        // remain-on-exit key / failed-key.
        if !read_only && self.dead_pane_key(id, core) {
            return None;
        }
        if !read_only && self.modal_key(id, &kind, core) {
            return None;
        }
        // server-client.c:1824: the window's menu, before the prompt.
        let mouse = match &kind {
            KeyKind::Mouse { input, .. } => Some(*input),
            _ => None,
        };
        if !read_only && self.menu_key(id, core, mouse.as_ref()) {
            return None;
        }
        if let Some(m) = &mouse {
            if !read_only && self.prompts_mouse(id, m) {
                return None;
            }
        } else if !read_only && self.prompts_key(id, core) {
            return None;
        }
        let mut batch = NewBatch::new(
            commands::Item::new(None, PathBuf::new()),
            Vec::new(),
            End::Quiet,
        );
        batch.before.push(Work::Key(KeyEvent { client: id, kind }));
        match after {
            // cmdq_insert_after: the key's End step follows it, so the
            // next key goes after that and a binding (inserted after the
            // key step) runs before the next key.
            Some(after) => self.cmdq_insert_batch(after, batch),
            None => self.cmdq_append(Some(id), batch),
        }
    }

    /// server-client.c:1807-1822: Escape or C-c kills a `new-pane -OD`
    /// modal pane that is active; a `-K` pane not in a mode and still
    /// running takes every key that is not the mouse at once. True when the
    /// key was taken.
    fn modal_key(&mut self, id: ClientId, kind: &KeyKind, core: Key) -> bool {
        let Some(p) = self.client_pane(id) else {
            return false;
        };
        let Some(pane) = self.model.panes.get(&p) else {
            return false;
        };
        let modal = self
            .model
            .windows
            .get(&pane.window)
            .and_then(|w| w.panes.modal)
            == Some(p);
        let key = core.without_flags();
        if modal
            && pane.close_on_cancel
            && (key == Key::ascii(0x1b) || key == Key::ascii(b'c').ctrl())
        {
            self.destroy_pane(p);
            return true;
        }
        if let KeyKind::Key(k, _) = kind
            && pane.capture_keys
            && pane.modes.is_empty()
            && !pane.exited
            && pane.io.is_some()
        {
            let k = *k;
            self.forward_key(p, Some(id), &k);
            return true;
        }
        false
    }

    /// `server_client_key_callback` for the queued key at step `step`.
    pub(crate) fn fire_key(&mut self, step: StepId, event: &KeyEvent) {
        // The callback is a queue item of its own and takes a number
        // (cmd-queue.c:745-746).
        self.cmd_number = self.cmd_number.wrapping_add(1);
        let id = event.client;
        let Some(c) = self.clients.get_mut(&id).filter(|c| c.attached.is_some()) else {
            return;
        };
        match &event.kind {
            KeyKind::Mouse {
                input,
                bytes,
                double,
            } => {
                let (input, double) = (*input, *double);
                let bytes = bytes.clone();
                self.fire_mouse(step, id, input, &bytes, double);
            }
            &KeyKind::Paste(start) => {
                c.pasting = start;
                // server_client_is_bracket_paste returns 0 for the markers,
                // so they are keys: window_pane_key writes one to a pane
                // that asked for bracketed paste (input_key), and
                // window_pane_copy_key does the same for each synchronized
                // pane by its own mode, whatever the typing pane asked.
                if let Some(p) = self.client_pane(id)
                    && !self.clients[&id].flags.read_only
                    && self.model.panes[&p].modes.is_empty()
                {
                    let marker: &[u8] = if start { b"\x1b[200~" } else { b"\x1b[201~" };
                    if self.model.panes[&p].term.bracketed_paste() {
                        self.write_pane(p, marker);
                    }
                    self.copy_to_synchronized(p, |server, other| {
                        if server.model.panes[&other].term.bracketed_paste() {
                            marker.to_vec()
                        } else {
                            Vec::new()
                        }
                    });
                }
            }
            KeyKind::Key(key, raw) => {
                let (key, pasting, read_only) = (*key, c.pasting, c.flags.read_only);
                // server-client.c (tmux 3.8a #5782): an earlier key in the same
                // input batch may have opened a prompt via cmdq.
                if !read_only && self.prompts_key(id, key.to_core()) {
                    return;
                }
                self.touch_client(id);
                // server_client_update_latest (server-client.c:1708-1709)
                // runs before the bound commands, which are queued after
                // this step.
                self.update_latest(id);
                if pasting {
                    // paste_key (server-client.c:1699-1704): the bytes as
                    // they came, never a binding.
                    if !self.clients[&id].flags.read_only
                        && let Some(p) = self.client_pane(id)
                    {
                        self.paste_to_pane(p, raw);
                    }
                    return;
                }
                let outer = self.key_after.replace(step);
                let taken = self.handle_key(id, key.to_core(), None);
                self.key_after = outer;
                if !taken
                    && !self.clients[&id].flags.read_only
                    && let Some(p) = self.client_pane(id)
                {
                    self.forward_key(p, Some(id), &key);
                }
            }
        }
    }

    /// `server_client_key_callback` for a mouse report: located into a
    /// key (`server_client_check_mouse`), which a read-only client drops;
    /// while pasting its bytes go to the pane; with `mouse` off, or with
    /// no binding, it goes to the pane under the pointer
    /// (`forward_key`).
    fn fire_mouse(
        &mut self,
        step: StepId,
        id: ClientId,
        input: crate::input::MouseInput,
        bytes: &[u8],
        double: bool,
    ) {
        let Some(c) = self.clients.get(&id) else {
            return;
        };
        let (pasting, read_only) = (c.pasting, c.flags.read_only);
        self.touch_client(id);
        if read_only {
            self.update_latest(id);
            return;
        }
        let ev = match self.check_mouse(id, input, double) {
            crate::mouse::Located::Key(ev) => ev,
            crate::mouse::Located::Dragging(action, ev) => {
                // server-client.c:1487-1490: the drag's callback, then out.
                self.drag_update(id, action, &ev);
                // Each motion is its own queue item in tmux: the layout
                // events of a step fire with the layout of that step, not
                // coalesced with the rest of a burst read in one go.
                self.drain_events();
                self.update_latest(id);
                return;
            }
            crate::mouse::Located::Nothing => {
                self.update_latest(id);
                return;
            }
            crate::mouse::Located::CloseModal(p) => {
                self.destroy_pane(p);
                self.update_latest(id);
                return;
            }
        };
        let Some(s) = self.clients.get(&id).and_then(|c| c.attached) else {
            return;
        };
        let found = ev.target.pane_found(&self.model);
        let wp = found.map_or_else(|| self.client_pane(id), |f| f.pane);
        self.update_latest(id);
        let forward = if self.model.number_option(TreeId::Session(s), "mouse") == 0 {
            true
        } else if pasting {
            if let Some(p) = wp {
                self.paste_to_pane(p, bytes);
            }
            false
        } else {
            let outer = self.key_after.replace(step);
            let taken = self.handle_key(id, ev.key, Some(&ev));
            self.key_after = outer;
            !taken
        };
        if forward && let Some(p) = wp {
            self.forward_mouse(p, Some(id), &ev);
        }
    }

    /// `server_client_handle_key0` for a mouse report from client `id`:
    /// a message and an overlay see it at once, otherwise it is queued as
    /// a key.
    pub(crate) fn handle_mouse_input(
        &mut self,
        id: ClientId,
        input: crate::input::MouseInput,
        bytes: Vec<u8>,
        double: bool,
    ) {
        self.handle_key0(
            id,
            KeyKind::Mouse {
                input,
                bytes,
                double,
            },
            None,
        );
    }

    /// Keys `send-keys -K` gave a client: handled as typed, each queued
    /// after the command and the key before it
    /// (`server_client_handle_key_after`), with `KEYC_SENT`.
    pub(crate) fn handle_injected_keys(&mut self, command: Option<StepId>) {
        let mut after = command;
        for (id, key) in std::mem::take(&mut self.injected_keys) {
            let Some(k) = crate::keys::Key::from_core(key) else {
                continue;
            };
            // cmd_send_keys_inject_key: a key the prompt or a message took
            // makes the next one go right after the command again.
            after = self
                .handle_key0(id, KeyKind::Key(k, Vec::new()), after)
                .or(command);
        }
    }
}
