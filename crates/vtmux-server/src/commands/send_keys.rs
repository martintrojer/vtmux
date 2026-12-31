//! `send-keys` (cmd-send-keys.c:155-268) for keys and literal text, `-K`,
//! and `-N`, `-X` and keys for a pane in any mode ([`PaneMode`]); `-c`
//! names the client whose read-only flag and `-K` keys count; `-M` gives
//! the binding's mouse event to the pane under it; `-R` resets the pane's terminal.

use vtmux_core::cmd::{Args, CmdError};
use vtmux_core::error::EdgeError;
use vtmux_core::keys::Key as CoreKey;

use vtmux_core::ids::PaneId;

use super::Item;
use crate::cmdq::{End, NewBatch, StepId};
use crate::jobs::JobSpec;
use crate::key_dispatch::KeyKind;
use crate::keys::{Key, KeyModes, Sent, send_keys_item};
use crate::mode::PaneMode;
use crate::mode::copy::{Action, CommandError, Copied, Pipe};
use crate::server::{ClientId, Server};
use crate::target::Found;

pub fn exec(
    server: &mut Server,
    item: &mut Item,
    args: &Args,
    found: Found,
) -> Result<(), CmdError> {
    // CMD_CLIENT_CFLAG|CMD_CLIENT_CANFAIL: the `-c` client, or the
    // current one; none is not an error.
    let tc = target_client(server, item, args);
    // cmd-send-keys.c:178-181.
    if !args.flag('X')
        && tc.is_some_and(|c| server.clients.get(&c).is_some_and(|c| c.flags.read_only))
    {
        return Err(EdgeError::Message("client is read-only".into()).into());
    }
    let p = found.pane.ok_or(EdgeError::NoCurrentTarget)?;
    let repeat = if args.flag('N') {
        super::number_expanded(server, found, args.value('N'), 1, i64::from(u32::MAX)).map_err(
            |cause| EdgeError::BadNumber {
                what: "repeat count",
                cause,
            },
        )?
    } else {
        1
    };
    let top = server
        .model
        .panes
        .get(&p)
        .and_then(|pane| pane.modes.first());
    let in_mode = top.is_some();
    let takes_commands = top.is_some_and(PaneMode::takes_commands);
    // The repeat count of a mode command (cmd-send-keys.c:191-197): a mode
    // with no command callback is "not in a mode".
    if args.flag('N') && in_mode && (args.flag('X') || args.positionals.is_empty()) {
        if !takes_commands {
            return Err(EdgeError::Message("not in a mode".into()).into());
        }
        let n = u32::try_from(repeat).unwrap_or(u32::MAX);
        server.with_mode(p, |m, _| m.set_prefix(n));
    }
    if args.flag('X') {
        if !takes_commands {
            return Err(EdgeError::Message("not in a mode".into()).into());
        }
        let mouse = item.mouse.clone();
        return mode_command(server, args, found, p, tc, mouse.as_ref());
    }
    // cmd-send-keys.c:211-219: -M is the batch's mouse event to the pane
    // under it; "no mouse target" without one.
    if args.flag('M') {
        let Some(m) = item.mouse.as_ref() else {
            return Err(EdgeError::Message("no mouse target".into()).into());
        };
        let Some(p) = m.target.pane_found(&server.model).and_then(|f| f.pane) else {
            return Err(EdgeError::Message("no mouse target".into()).into());
        };
        // window_pane_key(wp, tc, ...): a mode's key callback needs the
        // client; a program gets it either way.
        let m = m.clone();
        server.forward_mouse(p, tc, &m);
        return Ok(());
    }
    if args.flag('R') {
        reset_pane(server, p);
    }
    // cmd-send-keys.c:236-244: with no keys, the key whose binding runs
    // this command, unless -N or -R was all there was to do.
    if args.positionals.is_empty() {
        if !args.flag('N') && !args.flag('R') {
            own_key(server, item, args, found, p, tc);
        }
        return Ok(());
    }
    // cmd-send-keys.c:244-265: with -K each key goes to the client
    // (cmd_send_keys_inject_key), once -N, -X, -M and -R had their turn.
    if args.flag('K') {
        if let Some(tc) = tc {
            let keys = presses(args);
            for _ in 0..repeat {
                inject(server, tc, &keys);
            }
        }
        return Ok(());
    }
    if in_mode {
        let after = item.step;
        mode_keys(server, item, found, tc, &presses(args), repeat, after);
        return Ok(());
    }
    let literal = args.flag('l');
    let hex = args.flag('H');
    let Some(modes) = server.model.key_modes_now(p) else {
        return Ok(());
    };
    let mut sent = Vec::new();
    for _ in 0..repeat {
        for arg in &args.positionals {
            // `utf8_fromcstr` keeps a byte that is not UTF-8 as a one-byte
            // character, and the pane gets it as it is.
            let arg = &*arg.text();
            if hex {
                // -H: each argument is one hex byte; bad ones are skipped.
                sent.extend(hex_byte(arg).map(|b| Sent::Raw(vec![b])));
                continue;
            }
            sent.push(send_keys_item(arg, literal));
        }
    }
    let bytes_for =
        |modes: KeyModes| -> Vec<u8> { sent.iter().flat_map(|s| s.bytes(modes)).collect() };
    let bytes = bytes_for(modes);
    // window_pane_key (window.c:2095): nothing reaches an input-off pane.
    server.write_pane(p, &bytes);
    // window_pane_copy_key: each key again for the synchronized panes, in
    // their own key modes.
    server.copy_to_synchronized(p, |server, other| {
        server
            .model
            .key_modes(other)
            .map(bytes_for)
            .unwrap_or_default()
    });
    Ok(())
}

/// `send-keys -R` (cmd-send-keys.c:236-240): `colour_palette_clear` and
/// `input_reset(ictx, 1)` ([`vtmux_vt::PaneTerm::reset`]), under the pane's
/// `scroll-on-clear`, and a pane redraw.
fn reset_pane(server: &mut Server, p: PaneId) {
    let scroll = server
        .model
        .number_option(vtmux_core::options::TreeId::Pane(p), "scroll-on-clear")
        != 0;
    if let Some(pane) = server.model.panes.get_mut(&p) {
        pane.term.reset(scroll);
        pane.compress.observe(&pane.term, std::time::Instant::now());
    }
    server.model.redraw_panes.insert(p);
}

/// `send-keys -X`: a command for the pane's mode (`window_copy_command`).
fn mode_command(
    server: &mut Server,
    args: &Args,
    found: Found,
    p: PaneId,
    tc: Option<ClientId>,
    mouse: Option<&crate::mouse::MouseEvent>,
) -> Result<(), CmdError> {
    let mut words: Vec<String> = args
        .positionals
        .iter()
        .map(|a| a.text().into_owned())
        .collect();
    // window_copy_expand_search_string: `-F` makes a search's string a
    // format (expanded for the pane); an empty result searches nothing.
    if args.flag('F')
        && words.first().is_some_and(|w| {
            matches!(
                w.as_str(),
                "search-forward"
                    | "search-backward"
                    | "search-forward-text"
                    | "search-backward-text"
            )
        })
    {
        // The search string is the command's first argument after its own
        // `--` (window_copy_expand_search_string reads `cs->wargs`, which
        // args_parse built with `--` ending the options).
        let at = if words.get(1).is_some_and(|w| w == "--") {
            2
        } else {
            1
        };
        if let Some(arg) = words.get_mut(at) {
            *arg = super::expand(server, found, arg);
        }
    }
    // The buffer prefix and the pipe command are formats expanded before
    // the command runs, while the pane's mode still shows its cursor and
    // selection (`format_single` in the command, window-copy.c:1396-1412).
    if let Some((name, rest)) = words.split_first() {
        let expanded =
            crate::mode::copy::expand_args(name, rest, &|t| super::expand(server, found, t));
        if expanded != rest {
            words.truncate(1);
            words.extend(expanded);
        }
    }
    let Some((name, rest)) = words.split_first() else {
        // window_copy_command: no command, nothing to do.
        return Ok(());
    };
    // window_copy_command (window-copy.c:3911-3912): a valid mouse event
    // that is not the wheel moves the mouse's pane's cursor first.
    if let Some(m) = mouse {
        server.copy_move_mouse(m);
    }
    // `c` of `wme->mode->command`: the target client, whose read-only
    // flag a mode command checks itself (window-copy.c:3925-3933).
    let read_only = tc.is_some_and(|c| server.clients.get(&c).is_some_and(|c| c.flags.read_only));
    // window_copy_cmd_scroll_to_mouse reads the client's slider grab and
    // the event's row (cs->c, cs->m).
    let slider = (name == "scroll-to-mouse")
        .then(|| server.slider_input(tc, mouse, p))
        .flatten();
    // window_copy_scroll: the pane becomes the active one.
    if slider.is_some()
        && let Some(w) = server.model.panes.get(&p).map(|x| x.window)
    {
        server.model.set_active_quietly(w, p);
    }
    let dragging = tc.is_some_and(|c| server.clients.get(&c).is_some_and(|c| c.mouse.drag_held()));
    let result = server
        .with_mode(p, |m, env| {
            let env = crate::mode::copy::Env {
                mouse: mouse.is_some(),
                slider,
                dragging,
                ..env.clone()
            };
            m.command(&env, name, rest, read_only)
        })
        .ok_or_else(|| CmdError::from(EdgeError::Message("not in a mode".into())))?;
    let outcome = match result {
        Ok(o) => o,
        Err(CommandError::ReadOnly) => {
            // status_message_set(c, -1, 1, 0, 0, "client is read-only"):
            // the command itself succeeds.
            if let Some(c) = tc {
                server.status_message_set(c, "client is read-only".to_owned());
            }
            return Ok(());
        }
        Err(CommandError::NotImplemented(c)) => {
            return Err(EdgeError::NotImplemented(format!("copy mode command {c}")).into());
        }
    };
    // window_copy_pipe_run runs before window_copy_copy_buffer.
    if let Some(pipe) = outcome.pipe {
        run_pipe(server, found, pipe);
    }
    if let Some(copied) = outcome.copied {
        store_copy(server, p, copied);
    }
    if outcome.refresh {
        server.copy_refresh(p, true);
    }
    if outcome.start_drag
        && let Some(m) = mouse
    {
        server.copy_start_drag(tc, m);
    }
    if outcome.action == Action::Cancel {
        server.reset_mode(p);
    }
    Ok(())
}

/// `window_copy_copy_buffer` and `window_copy_append_selection`
/// (window-copy.c:6096-6123, 6183-6215): to the clipboard of every client
/// showing the pane's window when `set-clipboard` is on or external, then
/// into a new paste buffer, or onto the top one for an append.
fn store_copy(server: &mut Server, p: PaneId, copied: Copied) {
    let clip = copied.clip
        && server
            .model
            .number_option(vtmux_core::options::TreeId::Server, "set-clipboard")
            != 0;
    if clip {
        let window = server.model.panes.get(&p).map(|pane| pane.window);
        let clients: Vec<_> = server
            .clients
            .keys()
            .copied()
            .filter(|&c| server.client_window(c).is_some() && server.client_window(c) == window)
            .collect();
        for c in clients {
            server.set_selection(c, &copied.data);
        }
        server.model.fire_pane("pane-set-clipboard", p);
    }
    if !copied.paste {
        return;
    }
    let limit = super::buffer_limit(server);
    if copied.append {
        let mut data = Vec::new();
        let name = server.model.paste.top().map(|top| {
            data.extend_from_slice(&top.data);
            top.name.clone()
        });
        data.extend_from_slice(&copied.data);
        let _ = server.model.paste.set(data, name.as_deref(), limit);
        return;
    }
    server.model.paste.add_prefixed(
        copied.data,
        copied.prefix.as_deref().unwrap_or("buffer"),
        limit,
    );
}

/// `window_copy_pipe_run` (window-copy.c:6125-6142): the selection to a
/// job's stdin, the command given or else `copy-command`. The server does
/// not wait for it (`JOB_NOWAIT`), and its output and status are dropped.
fn run_pipe(server: &mut Server, found: Found, pipe: Pipe) {
    let command = if pipe.command.is_empty() {
        server
            .model
            .options
            .get(vtmux_core::options::TreeId::Server, "copy-command")
            .map(|e| e.value.to_text(e.def, None, false))
            .unwrap_or_default()
    } else {
        pipe.command
    };
    if command.is_empty() {
        return;
    }
    let spec = JobSpec {
        command,
        session: found.session,
        cwd: None,
        input: pipe.data,
        show_stderr: false,
        nowait: true,
        blocks_upgrade: false,
        update: None,
    };
    // A job that cannot start is silently dropped, as in tmux.
    let _ = server.job_run(&spec, Box::new(|_, _, _| {}));
}

/// One key to send (`cmd_send_keys_inject_key`'s `key`).
#[derive(Clone, Copy)]
struct Press {
    /// What a key table looks up.
    core: CoreKey,
    /// What a program or a client gets: `None` for a key neither has
    /// (mouse and user keys).
    key: Option<Key>,
}

impl Press {
    fn new(core: CoreKey) -> Self {
        Self {
            core,
            key: Key::from_core(core),
        }
    }

    fn literal(byte: u8) -> Self {
        let key = Key::literal(byte);
        Self {
            core: key.to_core(),
            key: Some(key),
        }
    }
}

/// The keys the arguments name (`cmd_send_keys_inject_string`,
/// cmd-send-keys.c:108-152), for a mode's key table or a client: with `-H`
/// each is one literal byte (a bad one is skipped), else a key name, or
/// with `-l` or when it is none its characters.
fn presses(args: &Args) -> Vec<Press> {
    let mut keys = Vec::new();
    for arg in &args.positionals {
        let arg = &*arg.text();
        if args.flag('H') {
            keys.extend(hex_byte(arg).map(Press::literal));
            continue;
        }
        let key = (!args.flag('l'))
            .then(|| CoreKey::from_name(arg))
            .flatten()
            .filter(|k| *k != CoreKey::NONE);
        match key {
            Some(k) => keys.push(Press::new(k)),
            None => keys.extend(arg.chars().map(|c| Press::new(CoreKey::from_char(c)))),
        }
    }
    keys
}

/// The byte a `-H` argument is: `strtol(s, &end, 16)`, all of it used and
/// 0 to 0xff (cmd-send-keys.c:123-129). So blanks before it, a sign and
/// `0x` are taken, and blanks after it are not.
fn hex_byte(arg: &str) -> Option<u8> {
    // isspace(3) in the C locale.
    let s = arg.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, s) = match s.strip_prefix('-') {
        Some(s) => (true, s),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    u8::from_str_radix(digits, 16).ok().filter(|_| !negative)
}

/// `send-keys` with no keys (cmd-send-keys.c:236-244): the key whose
/// binding runs it (`event->key`) goes where the binding kept it from.
/// Nothing for a command no key ran.
fn own_key(
    server: &mut Server,
    item: &mut Item,
    args: &Args,
    found: Found,
    p: PaneId,
    tc: Option<ClientId>,
) {
    let Some(core) = item.key else {
        return;
    };
    let press = Press {
        core,
        key: item.typed.or_else(|| Key::from_core(core)),
    };
    if args.flag('K') {
        if let Some(tc) = tc {
            inject(server, tc, &[press]);
        }
        return;
    }
    let in_mode = server
        .model
        .panes
        .get(&p)
        .is_some_and(|pane| !pane.modes.is_empty());
    if !in_mode {
        if let Some(key) = press.key {
            server.forward_key(p, tc, &key);
        }
        return;
    }
    // window_pane_key (window.c:2077): a mouse key without its event is
    // nothing to a mode that takes keys itself.
    if core.is_mouse() && server.model.mode_key_table(p).is_none() {
        return;
    }
    // `after` is NULL: the bound commands go at the end of the queue.
    mode_keys(server, item, found, tc, &[press], 1, None);
}

/// Keys for a pane in a mode go through the mode's key table, not to the
/// program (`cmd_send_keys_inject_key`, cmd-send-keys.c:93-104): a bound
/// key runs its commands after step `after`, any other key does nothing.
/// The commands run with the send-keys target as their current target
/// (`key_bindings_dispatch(bd, item, tc, &event, target)`), so a bound
/// `send -X cancel` reaches the target pane even when it is not active.
fn mode_keys(
    server: &mut Server,
    item: &mut Item,
    found: Found,
    tc: Option<ClientId>,
    keys: &[Press],
    repeat: i64,
    mut after: Option<StepId>,
) {
    let Some(p) = found.pane else {
        return;
    };
    for _ in 0..repeat {
        for &Press { core, key } in keys {
            // Each key looks at the pane's mode again: one that a key left
            // (panes or clock mode) lets the rest go to the program, as
            // `cmd_send_keys_inject_key` takes `TAILQ_FIRST(&wp->modes)`
            // per key (cmd-send-keys.c:93-104, window.c:2080-2105).
            if server
                .model
                .panes
                .get(&p)
                .is_none_or(|pane| pane.modes.is_empty())
            {
                pane_key(server, p, key);
                continue;
            }
            let table = server.model.mode_key_table(p);
            // A mode with no key table takes the key itself
            // (`window_pane_key`, cmd-send-keys.c:97-98).
            let Some(table) = table else {
                server.mode_key(p, tc, core, false);
                continue;
            };
            let Some(commands) = server
                .key_bindings
                .get(table, core)
                .map(|b| b.commands.clone())
            else {
                continue;
            };
            // key_bindings_dispatch(bd, after, ...): a batch of its own
            // right after this command, each key's after the last.
            let mut batch = Item::new(item.client, item.cwd.clone());
            batch.origin = item.origin;
            batch.origin.current = Some(found);
            batch.env.clone_from(&item.env);
            batch.utf8 = item.utf8;
            let batch = NewBatch::new(batch, commands.calls, End::Quiet);
            after = match after {
                Some(step) => server.cmdq_insert_batch(step, batch),
                None => server.cmdq_append(item.client, batch),
            };
        }
    }
}

/// `window_pane_key` for a pane in no mode: the key's bytes to the program
/// (`input_key_pane`).
fn pane_key(server: &mut Server, p: PaneId, key: Option<Key>) {
    let (Some(key), Some(modes)) = (key, server.model.key_modes_now(p)) else {
        return;
    };
    let Some(pane) = server.model.panes.get_mut(&p) else {
        return;
    };
    let bytes = crate::keys::encode(&key, modes);
    if let Some(io) = pane.io.as_mut().filter(|_| !pane.input_off) {
        io.write(&bytes);
    }
    server.pane_output_queued(p);
}

/// `send-keys -K`: each key goes to the target client as if typed
/// (cmd-send-keys.c:75-92), handled after this command. No target client
/// is not an error (`CMD_CLIENT_CANFAIL`). A mouse key goes without its
/// event.
fn inject(server: &mut Server, tc: ClientId, keys: &[Press]) {
    let kinds = keys.iter().filter_map(|k| match k.key {
        Some(key) => Some(KeyKind::Key(key, Vec::new())),
        None => k.core.is_mouse().then_some(KeyKind::SentMouse(k.core)),
    });
    server.injected_keys.extend(kinds.map(|kind| (tc, kind)));
}

/// `cmd_find_client` for `-c` (a miss is quiet: `CMD_CLIENT_CANFAIL`), else
/// the current client.
fn target_client(server: &Server, item: &Item, args: &Args) -> Option<ClientId> {
    server.find_client(item.client, item.origin, args.value('c'))
}

#[cfg(test)]
mod tests {
    use vtmux_core::cmd::parse_argv_bytes;

    use super::*;
    use crate::keys::{Base, Named};
    use crate::mode::Mode;
    use crate::mode::clock::ClockMode;
    use crate::mode::prompt::tests::setup;
    use crate::server::snapshot::tests as st;

    fn run(server: &mut Server, p: PaneId, words: &[&str]) -> Result<(), String> {
        let mut argv: Vec<Vec<u8>> = vec![b"send-keys".to_vec()];
        argv.extend(words.iter().map(|w| w.as_bytes().to_vec()));
        let calls = parse_argv_bytes(&argv).map_err(|e| e.to_string())?;
        let mut item = Item::new(None, std::path::PathBuf::new());
        let found = Found {
            pane: Some(p),
            ..Found::default()
        };
        exec(server, &mut item, &calls[0].args, found).map_err(|e| e.to_string())
    }

    /// cmd-send-keys.c:191-203 for a mode with no command callback:
    /// `-X`, and `-N` with `-X` or with no keys, are "not in a mode"; keys
    /// and `-N` with keys are not, and a mode with no key table gets them
    /// from its own handler (the clock takes one and leaves).
    #[test]
    fn a_mode_without_a_command_callback_is_not_in_a_mode() {
        let (mut server, p, _, _, dir) = setup();
        server.reset_mode_all(p);
        server
            .model
            .panes
            .get_mut(&p)
            .unwrap()
            .modes
            .push(Mode::Clock(ClockMode::new(80, 24)));
        let not = Err("not in a mode".to_owned());
        assert_eq!(run(&mut server, p, &["-X", "cancel"]), not);
        assert_eq!(run(&mut server, p, &["-N", "3", "-X", "cancel"]), not);
        assert_eq!(run(&mut server, p, &["-N", "3"]), not);
        assert_eq!(run(&mut server, p, &["-X"]), not);
        assert_eq!(run(&mut server, p, &["-N", "2", "a", "b"]), Ok(()));
        assert_eq!(run(&mut server, p, &["a"]), Ok(()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Copy mode behaves as before through the trait: `-N` sets its repeat
    /// count for the next command, `-X` with no command does nothing, an
    /// unknown command is nothing, and `cancel` leaves the mode.
    #[test]
    fn copy_mode_still_takes_commands() {
        let (mut server, p, _, _, dir) = setup();
        assert_eq!(run(&mut server, p, &["-N", "3", "-X"]), Ok(()));
        assert_eq!(
            server.model.panes[&p].modes[0].as_copy().map(|m| m.prefix),
            Some(3)
        );
        assert_eq!(run(&mut server, p, &["-X"]), Ok(()));
        assert_eq!(run(&mut server, p, &["-X", "no-such-command"]), Ok(()));
        assert_eq!(run(&mut server, p, &["-X", "cancel"]), Ok(()));
        assert!(server.model.panes[&p].modes.is_empty());
        // No mode: -X is "not in a mode" again.
        assert_eq!(
            run(&mut server, p, &["-X", "cancel"]),
            Err("not in a mode".to_owned())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// cmd-send-keys.c:93-104: each key looks at the pane's mode when it is
    /// sent, so a key that leaves panes or clock mode lets the rest go to
    /// the program, and a mode that stays takes all of them.
    #[test]
    fn keys_after_a_mode_is_left_go_to_the_pane() {
        let (mut server, p, _, _, dir) = setup();
        server.reset_mode_all(p);
        server.enter_clock_mode(p);
        // No client: a clock's key callback does not run, the mode stays.
        assert_eq!(run(&mut server, p, &["x", "y"]), Ok(()));
        assert_eq!(server.model.panes[&p].modes.len(), 1);
        server.reset_mode_all(p);
        assert_eq!(run(&mut server, p, &["x", "y"]), Ok(()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server whose session `s` runs `cat`, a terminal client on it, and
    /// its pane.
    struct Typing {
        server: Server,
        client: ClientId,
        p: PaneId,
        dir: std::path::PathBuf,
        _peer: mio::net::UnixStream,
    }

    impl Typing {
        fn new(tag: &str) -> Self {
            let dir = st::temp_dir(tag);
            let mut server = st::server(&dir);
            st::ok(&mut server, &dir, &["new-session", "-d", "-s", "s", "cat"]);
            let (client, peer) = st::attach(&mut server, &dir, "s", &[]);
            let p = server.client_pane(client).unwrap();
            Self {
                server,
                client,
                p,
                dir,
                _peer: peer,
            }
        }

        fn ok(&mut self, words: &[&str]) {
            st::ok(&mut self.server, &self.dir, words);
        }

        /// Type `key`: what then goes to the pane.
        fn typed(&mut self, key: Key) -> Vec<u8> {
            self.server
                .handle_key0(self.client, KeyKind::Key(key, b"?".to_vec()), None);
            self.server.cmdq_process();
            self.sent()
        }

        /// The bytes queued for the pane, taken.
        fn sent(&mut self) -> Vec<u8> {
            let io = self.server.model.panes.get_mut(&self.p).unwrap();
            let io = io.io.as_mut().unwrap();
            let bytes = io.queued().to_vec();
            io.flush();
            bytes
        }
    }

    impl Drop for Typing {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn plain(base: Base) -> Key {
        Key {
            base,
            ..Key::literal(0)
        }
    }

    /// cmd-send-keys.c:236-244: with no keys, the key whose binding runs
    /// the command goes to the pane, as it was typed; `-N` and `-R` alone
    /// send none, and neither does a command no key ran.
    #[test]
    fn no_keys_sends_the_key_that_ran_the_binding() {
        let mut t = Typing::new("sk-bare");
        let x = plain(Base::Char('x'));
        let up = plain(Base::Named(Named::Up));
        t.ok(&["bind", "-n", "x", "send-keys"]);
        assert_eq!(t.typed(x), b"x");
        t.ok(&["bind", "-n", "x", "if-shell", "-F", "1", "send-keys"]);
        assert_eq!(t.typed(x), b"x");
        t.ok(&["bind", "-n", "x", "send-keys", "-N", "3"]);
        assert_eq!(t.typed(x), b"");
        t.ok(&["bind", "-n", "x", "send-keys", "-R"]);
        assert_eq!(t.typed(x), b"");
        // M-Up as xterm sends it, and as Escape before Up.
        t.ok(&["bind", "-n", "M-Up", "send-keys"]);
        assert_eq!(t.typed(Key { meta: true, ..up }), b"\x1b[1;3A");
        let esc = Key {
            meta: true,
            esc_prefix: true,
            ..up
        };
        assert_eq!(t.typed(esc), b"\x1b\x1b[A");
        t.ok(&["send-keys", "-t", "s"]);
        assert_eq!(t.sent(), b"");
    }

    /// The same key with `-K` goes back to the client, whose tables see it
    /// again, and for a pane in a mode to the mode's table.
    #[test]
    fn no_keys_sends_the_binding_s_key_to_the_client_or_the_mode() {
        let mut t = Typing::new("sk-bare-k");
        let x = plain(Base::Char('x'));
        let prefix = Key {
            ctrl: true,
            ..plain(Base::Char('b'))
        };
        t.ok(&["bind", "x", "send-keys", "-K"]);
        assert_eq!(t.typed(prefix), b"");
        assert_eq!(t.typed(x), b"x");
        t.ok(&["bind", "-n", "x", "send-keys", "-l", "root"]);
        assert_eq!(t.typed(prefix), b"");
        assert_eq!(t.typed(x), b"root");

        t.ok(&["bind", "x", "send-keys"]);
        t.ok(&["bind", "-T", "copy-mode", "x", "send-keys", "-X", "cancel"]);
        t.ok(&["copy-mode", "-t", "s"]);
        assert_eq!(t.typed(prefix), b"");
        assert_eq!(t.typed(x), b"");
        assert!(t.server.model.panes[&t.p].modes.is_empty());
    }

    /// cmd-send-keys.c:123-129: `-H` is `strtol(s, &end, 16)`, every byte
    /// of it used, 0 to 0xff.
    #[test]
    fn hex_arguments_are_what_strtol_takes() {
        for (arg, want) in [
            ("41", Some(0x41)),
            ("0x42", Some(0x42)),
            ("0X43", Some(0x43)),
            (" 44", Some(0x44)),
            ("\t\n+45", Some(0x45)),
            ("00041", Some(0x41)),
            ("ff", Some(0xff)),
            ("0", Some(0)),
            ("-0", Some(0)),
            ("-1", None),
            ("100", None),
            ("0x", None),
            ("0x0x4", None),
            ("+-4", None),
            ("47 ", None),
            ("4_1", None),
            ("zz", None),
            ("fffffffffffffffff", None),
            (" ", None),
            ("", None),
            ("\u{e9}", None),
        ] {
            assert_eq!(hex_byte(arg), want, "{arg:?}");
        }
        let mut t = Typing::new("sk-hex");
        t.ok(&["send-keys", "-t", "s", "-H", "0x42", " 43", "zz", "ff"]);
        assert_eq!(t.sent(), b"BC\xff");
    }

    /// `-K` with `-H` (`cmd_send_keys_inject_string`, then
    /// `cmd_send_keys_inject_key`): the byte goes to the client as `KEYC_LITERAL|n`, which its key tables
    /// look up by value and a pane gets as it is: 0x02 is not `C-b`.
    #[test]
    fn hex_bytes_go_to_the_client_as_bytes() {
        let mut t = Typing::new("sk-hex-k");
        let name = t.server.client_name(t.client);
        let hex = |t: &mut Typing, bytes: &[&str]| {
            let mut words = vec!["send-keys", "-K", "-c", &name, "-H"];
            words.extend(bytes);
            t.ok(&words);
            t.server.cmdq_process();
            t.sent()
        };
        assert_eq!(hex(&mut t, &["41", "0x42", "zz"]), b"AB");
        assert_eq!(hex(&mut t, &["ff", "80", "02", "63"]), b"\xff\x80\x02c");
        t.ok(&["bind", "-n", "A", "send-keys", "-l", "BOUND"]);
        assert_eq!(hex(&mut t, &["41"]), b"BOUND");
    }

    /// popup.c:430-433 compares `event->key` with its flags, so the byte
    /// 0x1b or 0x03 (`KEYC_LITERAL`) does not close a regular popup: its
    /// job gets it, as any byte (input-keys.c:585-589). A typed Escape
    /// closes it.
    #[test]
    fn hex_bytes_go_to_a_popup_s_job() {
        let mut t = Typing::new("sk-hex-popup");
        let name = t.server.client_name(t.client);
        let job = "stty raw -echo; printf R; LC_ALL=C exec cat -v";
        let out = st::run(&mut t.server, &t.dir, &["display-popup", "-c", &name, job]);
        assert!(t.server.clients[&t.client].popup.is_some(), "{out}");
        // What the popup's job has written, once it is `want`.
        let shows = |t: &mut Typing, want: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                t.server.popup_readable(t.client);
                let popup = t.server.clients[&t.client].popup.as_ref();
                let row = popup.expect("the popup stays open").term.row(0);
                let line = row.text();
                if line.trim_end() == want {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "{line:?}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        shows(&mut t, "R");
        let words = ["send-keys", "-K", "-c", &name, "-H", "1b", "3", "ff", "41"];
        t.ok(&words);
        t.server.cmdq_process();
        shows(&mut t, "R^[^CM-^?A");
        assert_eq!(t.sent(), b"", "nothing for the pane under it");
        t.typed(plain(Base::Char('\x1b')));
        assert!(t.server.clients[&t.client].popup.is_none());
    }

    /// server-client.c:1807-1812 compares `event->key` with its flags too:
    /// the byte 0x1b does not kill a modal pane that Escape does.
    #[test]
    fn a_hex_escape_does_not_cancel_a_modal_pane() {
        let mut t = Typing::new("sk-hex-modal");
        let name = t.server.client_name(t.client);
        t.ok(&["new-pane", "-O", "-D", "-t", "s", "cat"]);
        let modal = t.server.client_pane(t.client).unwrap();
        assert_ne!(modal, t.p);
        assert!(t.server.model.panes[&modal].close_on_cancel);
        t.ok(&["send-keys", "-K", "-c", &name, "-H", "1b"]);
        t.server.cmdq_process();
        t.p = modal;
        assert_eq!(t.sent(), b"\x1b");
        t.server.handle_key0(
            t.client,
            KeyKind::Key(plain(Base::Char('\x1b')), b"\x1b".to_vec()),
            None,
        );
        assert!(!t.server.model.panes.contains_key(&modal));
    }

    /// cmd-send-keys.c:75-92 for a mouse key: bare `-K` gives the client
    /// the mouse key that ran the binding, whose tables see it again, but
    /// not its event (`memset(&event->m, 0, ...)`), so the binding it then
    /// runs has no mouse target.
    #[test]
    fn no_keys_sends_the_binding_s_mouse_key_to_the_client() {
        let mut t = Typing::new("sk-bare-mouse");
        let click = |t: &mut Typing| {
            let press = crate::input::MouseInput {
                x: 1,
                y: 1,
                ..Default::default()
            };
            let (client, bytes) = (t.client, b"\x1b[M !!".to_vec());
            t.server.handle_mouse_input(client, press, bytes, false);
            t.server.cmdq_process();
            t.sent()
        };
        t.ok(&["set", "-g", "mouse", "on"]);
        t.ok(&[
            "bind",
            "-n",
            "MouseDown1Pane",
            "switch-client -T again ; send-keys -K",
        ]);
        t.ok(&[
            "bind",
            "-T",
            "again",
            "MouseDown1Pane",
            "send-keys -l AGAIN ; send-keys -M ; send-keys -l NOT",
        ]);
        assert_eq!(click(&mut t), b"AGAIN", "-M has no mouse target");
        assert_eq!(t.server.clients[&t.client].keys.table, "root");
    }

    /// A mouse key by name goes to the client the same way. With `mouse`
    /// off it goes to the client's pane past the tables, with an event of
    /// zeroes: a press at pane `%0`'s first cell, if its program asked for
    /// the mouse (input-keys.c:405-408).
    #[test]
    fn a_named_mouse_key_goes_to_the_client() {
        let mut t = Typing::new("sk-named-mouse");
        let name = t.server.client_name(t.client);
        let send = |t: &mut Typing| {
            t.ok(&["send-keys", "-K", "-c", &name, "MouseDown1Pane"]);
            t.server.cmdq_process();
            t.sent()
        };
        t.ok(&["bind", "-n", "MouseDown1Pane", "send-keys", "-l", "BOUND"]);
        t.ok(&["set", "-g", "mouse", "on"]);
        assert_eq!(send(&mut t), b"BOUND");
        t.ok(&["set", "-g", "mouse", "off"]);
        assert_eq!(send(&mut t), b"");
        assert_eq!(t.p, PaneId(0));
        let pane = t.server.model.panes.get_mut(&t.p).unwrap();
        pane.term.feed(b"\x1b[?1000h");
        assert_eq!(send(&mut t), b"\x1b[M !!");
    }
}
