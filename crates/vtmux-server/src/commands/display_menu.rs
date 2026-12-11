//! `display-menu` (cmd-display-menu.c:37-51, 69-92, 291-566): the items
//! from `name key command` groups (an empty name is a separator), placed
//! by `-x -y` (formats with the `popup_*` variables, in window
//! coordinates), then shown on the target's window ([`crate::menu`]). The
//! command does not wait for a choice.

use vtmux_core::cmd::{Args, CmdError, NumError};
use vtmux_core::error::EdgeError;
use vtmux_core::ids::WindowId;
use vtmux_core::keys::Key;
use vtmux_core::options::TreeId;
use vtmux_core::style::RangeKind;

use super::Item;
use super::display_popup::strtol;
use crate::menu::{Items, Menu};
use crate::render::popup::BoxLines;
use crate::server::{ClientId, Server};
use crate::target::Found;

/// `cmd_display_menu_exec`.
pub fn exec(
    server: &mut Server,
    item: &mut Item,
    args: &Args,
    found: Found,
) -> Result<(), CmdError> {
    // CMD_CLIENT_CFLAG: the -c client, or the current one.
    let tc = super::command_prompt::target_client(server, item, args.value('c'))?;
    let start = match args.value('C') {
        None => 0,
        Some("-") => -1,
        Some(_) => args
            .number('C', 0, i64::from(u32::MAX))
            .map_err(|e: NumError| EdgeError::Message(format!("starting choice {e}")))?,
    };
    let Some(target_w) = found.window else {
        return Ok(());
    };
    // cmd-display-menu.c (6d1e4937): a mouse-triggered menu (e.g. clicking an
    // inactive window in the status line) is positioned and displayed on the
    // client's active window while keeping `found` and option lookup on the
    // clicked target window.
    let display_w = if item.mouse.is_some() {
        let Some(w) = server.client_window(tc) else {
            return Ok(());
        };
        w
    } else {
        target_w
    };
    let ctx = server.format_ctx(found, Some(tc));
    let title = args
        .value('T')
        .map(|t| vtmux_core::format::expand_str(t, &ctx))
        .unwrap_or_default();
    // menu_add_item: `c->tty.sx`.
    let cols = server.drawn_size(tc).map_or(80, |(c, _)| u32::from(c));
    let mut items = Items::new(title);
    let words: Vec<String> = args
        .positionals
        .iter()
        .map(|a| a.text().into_owned())
        .collect();
    let mut i = 0;
    while i < words.len() {
        let name = &words[i];
        i += 1;
        if name.is_empty() {
            items.separator();
            continue;
        }
        if words.len() - i < 2 {
            return Err(EdgeError::Message("not enough arguments".into()).into());
        }
        let key = Key::from_name(&words[i]);
        let command = &words[i + 1];
        i += 2;
        // format_single_from_state for the name and the command, at once.
        let text = vtmux_core::format::expand_str(name, &ctx);
        let command = vtmux_core::format::expand_str(command, &ctx);
        items.item(&text, key, command, cols);
    }
    drop(ctx);
    if items.entries.is_empty() {
        return Ok(());
    }
    let size = (
        u32::try_from(items.width + 4).unwrap_or(u32::MAX),
        u32::try_from(items.entries.len() + 2).unwrap_or(u32::MAX),
    );
    let Some((px, py)) = position(server, item, tc, display_w, found, args, size) else {
        return Ok(());
    };
    let lines = match args.value('b') {
        Some(v) => BoxLines::from_name(v)
            .ok_or_else(|| EdgeError::Message(format!("menu-border-lines unknown value: {v}")))?,
        // menu_display: the window's option.
        None => BoxLines::from_choice(
            server
                .model
                .number_option(TreeId::Window(target_w), "menu-border-lines"),
        ),
    };
    let no_mouse = item.mouse.is_none() && !args.flag('M');
    let mut menu = Menu {
        items,
        px,
        py,
        choice: None,
        lines,
        style: args.value('s').map(str::to_owned),
        selected_style: args.value('H').map(str::to_owned),
        border_style: args.value('S').map(str::to_owned),
        stay_open: args.flag('O'),
        no_mouse,
        found,
        key: item.key,
        mouse: item.mouse.clone(),
        tree: None,
    };
    if no_mouse {
        menu.start_at(start);
    }
    server.menu_display(display_w, menu);
    Ok(())
}

/// `cmd_display_menu_get_menu_pos` (cmd-display-menu.c:291-458): `-x` and
/// `-y` expanded with the `popup_*` variables in `display_w`'s coordinates
/// (`-y` is the bottom line), then kept inside the window.
#[expect(
    clippy::many_single_char_names,
    reason = "cmd-display-menu.c's w/h/sx/sy"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one variable per popup_* format, as cmd-display-menu.c"
)]
fn position(
    server: &Server,
    item: &Item,
    tc: ClientId,
    display_w: WindowId,
    found: Found,
    args: &Args,
    (w, h): (u32, u32),
) -> Option<(u32, u32)> {
    let window = server.model.windows.get(&display_w)?;
    let client = server.clients.get(&tc)?;
    let (w, h) = (i64::from(w), i64::from(h));
    let (wsx, wsy) = (i64::from(window.sx()), i64::from(window.sy()));
    let max_x = (wsx - w).max(0);
    let max_y = (wsy - h).max(0);
    let lines = i64::from(server.status_line_size(client));
    // tty_window_offset: the view's offset, and its rows (sy).
    let (ox, oy) = (i64::from(client.view.ox), i64::from(client.view.oy));
    let rows = server.drawn_size(tc).map_or(wsy, |(_, r)| i64::from(r));
    let sy = wsy.min(rows - lines);
    let mut vars: Vec<(&'static str, i64)> = Vec::new();
    if let Some(m) = &item.mouse {
        let x = i64::from(m.input.x);
        let y = i64::from(m.input.y);
        let my = match m.status_at {
            Some(0) if y >= i64::from(m.status_lines) => y - i64::from(m.status_lines),
            Some(0) => 0,
            Some(at) if y >= i64::from(at) => sy - 1,
            _ => y,
        };
        let (mx, my) = (x + ox, my.max(0) + oy);
        vars.push(("popup_mouse_x", mx));
        vars.push(("popup_mouse_y", my));
        vars.push(("popup_mouse_centre_x", (mx - w / 2).max(0)));
        let n = my - h / 2;
        vars.push(("popup_mouse_centre_y", if n + h >= wsy { max_y } else { n }));
        let n = my + h;
        vars.push(("popup_mouse_top", if n >= wsy { wsy - 1 } else { n }));
        vars.push(("popup_mouse_bottom", (my - h).max(0)));
    }
    let (last_x, last_y) = window.menu_last;
    vars.push(("popup_last_x", i64::from(last_x)));
    vars.push(("popup_last_y", i64::from(last_y) + h));
    if lines != 0 {
        let s = client.attached?;
        let top = server.model.status_top(TreeId::Session(s));
        let source = server.render_source();
        let ctx = server.format_ctx(Found::from_session(&server.model, s), Some(tc));
        let cols = server.drawn_size(tc).map_or(80, |(c, _)| usize::from(c));
        let ranges = crate::render::status::status_ranges(
            &source,
            &ctx,
            s,
            cols,
            usize::try_from(lines).unwrap_or(0),
        );
        let hit = ranges.iter().find_map(|r| {
            r.iter()
                .find(|r| matches!(r.kind, RangeKind::Window(n) if Some(n) == found.index))
                .map(|r| r.start)
        });
        let line_y = if top { h } else { wsy };
        if let Some(start) = hit {
            vars.push((
                "popup_window_status_line_x",
                i64::try_from(start).unwrap_or(0) + ox,
            ));
            vars.push(("popup_window_status_line_y", line_y));
        }
        vars.push(("popup_status_line_y", line_y));
    }
    vars.push(("popup_width", w));
    vars.push(("popup_height", h));
    vars.push(("popup_centre_x", ((wsx - 1) / 2 - w / 2).max(0)));
    let n = (wsy - 1) / 2 + h / 2;
    vars.push(("popup_centre_y", if n >= wsy { max_y } else { n }));
    if let Some(pane) = found.pane.and_then(|p| server.model.panes.get(&p)) {
        let (xoff, yoff) = (i64::from(pane.rect.xoff), i64::from(pane.rect.yoff));
        let (psx, psy) = (i64::from(pane.rect.sx), i64::from(pane.rect.sy));
        let n = yoff + h;
        vars.push(("popup_pane_top", if n >= wsy { max_y } else { n }));
        vars.push(("popup_pane_bottom", yoff + psy));
        vars.push(("popup_pane_left", xoff));
        vars.push(("popup_pane_right", (xoff + psx - w).max(0)));
    }
    let mut ctx = server.format_ctx(found, Some(tc));
    ctx.extra
        .extend(vars.into_iter().map(|(k, v)| (k.into(), v.to_string())));
    let expand = |spec: &str| strtol(&vtmux_core::format::expand_str(spec, &ctx));
    let xp = match args.value('x') {
        None | Some("C") => "#{popup_centre_x}",
        Some("R") => "#{popup_pane_right}",
        Some("P") => "#{popup_pane_left}",
        Some("M") => "#{popup_mouse_centre_x}",
        Some("L") => "#{popup_last_x}",
        Some("W") => "#{popup_window_status_line_x}",
        Some(other) => other,
    };
    let x = expand(xp).clamp(0, max_x);
    let yp = match args.value('y') {
        None | Some("C") => "#{popup_centre_y}",
        Some("P") => "#{popup_pane_bottom}",
        Some("M") => "#{popup_mouse_top}",
        Some("L") => "#{popup_last_y}",
        Some("S") => "#{popup_status_line_y}",
        Some("W") => "#{popup_window_status_line_y}",
        Some(other) => other,
    };
    let y = expand(yp);
    let y = if y < h { 0 } else { y - h }.min(max_y);
    Some((u32::try_from(x).ok()?, u32::try_from(y).ok()?))
}

#[cfg(test)]
mod tests {
    use vtmux_core::cmd::table;
    use vtmux_core::options::Value;

    use super::*;
    use crate::input::MouseInput;
    use crate::mouse::{MouseEvent, MouseTarget};
    use crate::server::{NewSession, NewWindow, ServerConfig};

    fn parse_menu_args(words: &[&str]) -> Args {
        let entry = table::find("display-menu").unwrap();
        let mut owned = Vec::with_capacity(words.len() + 1);
        owned.push("display-menu".to_owned());
        owned.extend(words.iter().map(|s| (*s).to_owned()));
        Args::parse(entry, &owned).unwrap()
    }

    /// Upstream 3.8a commit 6d1e4937: a mouse-triggered `display-menu`
    /// targeting an inactive window (e.g. right-clicking an inactive window
    /// tab in the status line) opens and positions on the client's active
    /// window, while keeping `menu.found`, item/title expansion, option
    /// lookup (`menu-border-lines`), and executed commands on the clicked
    /// inactive window.
    #[test]
    fn mouse_menu_on_inactive_window_opens_on_active_window() {
        let dir = crate::server::snapshot::tests::temp_dir("menu-inactive");
        let (listener, socket) = crate::server::snapshot::tests::listener(&dir, "s");
        let mut server = Server::new(listener, socket, ServerConfig::default()).unwrap();
        let s = server
            .create_session(NewSession {
                name: Some("s".into()),
                window_name: Some("active".into()),
                argv: vec!["cat".into()],
                cwd: dir.clone(),
                cols: 80,
                rows: 24,
                client_env: Vec::new(),
                extra_env: Vec::new(),
                update_env: false,
                default_size: None,
                cell_pixels: (0, 0),
                group: None,
                control_chars: None,
            })
            .unwrap();
        let w0 = server.model.current_of(s).unwrap().1;
        let idx1 = server
            .new_window(&NewWindow {
                session: s,
                index: None,
                kill: false,
                detached: true,
                name: Some("inactive".into()),
                argv: vec!["cat".into()],
                cwd: dir.clone(),
                extra_env: &[],
                client_path: None,
                client: None,
                empty: false,
            })
            .unwrap();
        let found_w1 = Found::from_winlink(&server.model, s, idx1);
        let w1 = found_w1.window.unwrap();
        assert_ne!(w0, w1);

        // Set a distinct `menu-border-lines` on the inactive target window.
        server.model.options.set_table_value(
            TreeId::Window(w1),
            "menu-border-lines",
            Value::Choice(1), // Double
        );

        let (tc, _peer) = crate::server::snapshot::tests::attach(&mut server, &dir, "s", &[]);
        assert_eq!(server.client_window(tc), Some(w0));

        let args = parse_menu_args(&[
            "-T",
            "#{window_name}",
            "-x",
            "W",
            "-y",
            "W",
            "Rename",
            "r",
            "rename-window renamed-inactive",
        ]);
        let mut item = Item::new(Some(tc), dir.clone());
        item.mouse = Some(MouseEvent {
            key: Key::NONE,
            input: MouseInput {
                x: 10,
                y: 23,
                b: 2,
                lx: 10,
                ly: 23,
                lb: 2,
                sgr: None,
            },
            status_at: Some(23),
            status_lines: 1,
            ox: 0,
            oy: 0,
            target: MouseTarget {
                session: Some(s),
                window: Some(w1),
                pane: found_w1.pane,
            },
            status_range: Some(RangeKind::Window(idx1)),
            ignore: false,
        });

        exec(&mut server, &mut item, &args, found_w1).unwrap();

        // Opened on the client's active window `w0`, not the inactive `w1`.
        assert!(server.window_menu(w1).is_none());
        let menu = server.window_menu(w0).expect("menu on active window");
        assert_eq!(menu.found, found_w1);
        assert_eq!(menu.items.title, "inactive");
        assert_eq!(menu.lines, BoxLines::Double);

        // Choosing the item runs its command against the inactive window `w1`.
        assert!(server.menu_key(tc, Key::ascii(b'r'), None));
        server.cmdq_process();
        assert!(server.window_menu(w0).is_none());
        assert_eq!(server.model.windows[&w0].name, "active");
        assert_eq!(server.model.windows[&w1].name, "renamed-inactive");

        // Non-mouse `display-menu` still opens on `found.window` (`w1`).
        let mut key_item = Item::new(Some(tc), dir.clone());
        exec(&mut server, &mut key_item, &args, found_w1).unwrap();
        assert!(server.window_menu(w0).is_none());
        assert!(server.window_menu(w1).is_some());

        let _ = std::fs::remove_dir_all(dir);
    }
}
