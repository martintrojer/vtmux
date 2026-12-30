//! `set-option` and `set-window-option`: targets come from `cmdq_find_flag`;
//! option semantics live in the core (cmd-set-option.c `cmd_set_option_exec`).

use std::path::Path;
use std::rc::Rc;

use vtmux_core::cmd::{CommandCall, ConfigEnv};
use vtmux_core::format::{self, FormatContext, LoopItem, OptionScope, OptionsLoop};
use vtmux_core::options::{
    OptionError, OptionHost, OptionsStore, PreparedSet, SetOutcome, Target, commit_set, prepare_set,
};

use super::Item;
use crate::format_ctx::{ClientView, Ctx, ServerInfo};
use crate::format_jobs::JobHandle;
use crate::model::Model;
use crate::server::{GlobalEnv, Server, check_shell};
use crate::target::Found;

pub(super) fn option_target(found: Found) -> Target {
    Target {
        session: found.session,
        window: found.window,
        pane: found.pane,
    }
}

/// Borrow the intact server model during phase 1 (`prepare_set` /
/// `prepare_from_prompt` / `prepare_rename_array_key`), before phase 2
/// (`commit_set`) mutates `server.model.options`. Its expansion context reads
/// the store supplied by the caller, so `-F` and `%if` see the real options.
pub(super) struct Host<'a> {
    pub model: &'a Model,
    pub info: &'a ServerInfo,
    pub env: GlobalEnv<'a>,
    pub found: Found,
    /// The attached clients and the target client (`format_single_from_target`).
    pub clients: Rc<[ClientView]>,
    pub client: Option<ClientView>,
    /// A hook's formats (`cmdq_merge_formats`).
    pub formats: Vec<(String, String)>,
    /// The running command's client's `#()` jobs (`format_single_from_target`).
    pub jobs: Option<JobHandle>,
}

/// The attached clients and the command's target client, for [`Host`].
pub(super) fn client_parts(
    server: &Server,
    item: &Item,
    found: Found,
) -> (Rc<[ClientView]>, Option<ClientView>) {
    let tc = server.target_client(item.client, item.origin);
    let ctx = server.format_ctx(found, tc);
    (ctx.clients, ctx.client)
}

struct Vars<'a, 'b> {
    ctx: Ctx<'a>,
    extra: &'b [(&'b str, String)],
}

impl FormatContext for Vars<'_, '_> {
    fn get(&self, name: &str) -> Option<String> {
        self.ctx
            .options
            .format_value(name, &option_target(self.ctx.target))
            .or_else(|| {
                self.extra
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.clone())
            })
            .or_else(|| self.ctx.get(name))
    }

    fn get_without_environ(&self, name: &str) -> Option<String> {
        self.ctx
            .options
            .format_value(name, &option_target(self.ctx.target))
            .or_else(|| {
                self.extra
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.clone())
            })
            .or_else(|| self.ctx.get_without_environ(name))
    }

    fn time(&self, name: &str) -> Option<i64> {
        self.ctx.time(name)
    }

    // The loops: children are fresh contexts (format_create), so the extras
    // stay behind.
    fn sessions(&self) -> Vec<LoopItem<'_>> {
        self.ctx.sessions()
    }

    fn windows(&self) -> Option<Vec<LoopItem<'_>>> {
        self.ctx.windows()
    }

    fn panes(&self) -> Option<Vec<LoopItem<'_>>> {
        self.ctx.panes()
    }

    fn clients(&self) -> Vec<LoopItem<'_>> {
        self.ctx.clients()
    }

    fn options(&self, scope: OptionScope) -> Option<OptionsLoop<'_>> {
        self.ctx.options(scope)
    }

    fn job(&self, raw: &str, expanded: &str) -> String {
        self.ctx.job(raw, expanded)
    }
}

impl OptionHost for Host<'_> {
    fn expand(&mut self, store: &OptionsStore, template: &str, extra: &[(&str, String)]) -> String {
        if !template.contains('#') {
            return template.to_owned();
        }
        let mut ctx = Ctx::new(self.model, self.info, self.env.env, self.found);
        ctx.options = store;
        ctx.clients = Rc::clone(&self.clients);
        ctx.client.clone_from(&self.client);
        ctx.jobs.clone_from(&self.jobs);
        ctx.extra.extend(
            self.formats
                .iter()
                .map(|(k, v)| (k.clone().into(), v.clone())),
        );
        format::expand_str(template, &Vars { ctx, extra })
    }

    fn config_env(&mut self) -> &mut dyn ConfigEnv {
        &mut self.env
    }

    fn usable_shell(&self, path: &str) -> bool {
        check_shell(Path::new(path))
    }
}

pub fn exec(
    server: &mut Server,
    item: &mut Item,
    call: &CommandCall,
    found: Found,
) -> Result<SetOutcome, OptionError> {
    let (clients, client) = client_parts(server, item, found);
    let jobs = server.job_handle(item.client);
    // Phase 1 reads `server.model` intact (no store swap), so `-F` format
    // expansion and `%if` inside command values see the real options store.
    let prepared = prepare_set(
        &server.model.options,
        call,
        &option_target(found),
        &mut Host {
            model: &server.model,
            info: &server.info,
            env: GlobalEnv::new(&mut server.global_env, &server.model, &server.info),
            found,
            clients,
            client,
            formats: server.cmd_formats.clone(),
            jobs: Some(jobs),
        },
    )?;
    commit_set(&mut server.model.options, prepared)
}

/// Run `prepare` against the intact `server.model.options` with a [`Host`]
/// for target `found` and no client (what a mode's prompt callback has),
/// then commit the resulting [`PreparedSet`].
pub(crate) fn commit_with_option_host(
    server: &mut Server,
    found: Found,
    prepare: impl FnOnce(&OptionsStore, &mut dyn OptionHost) -> Result<PreparedSet, OptionError>,
) -> Result<SetOutcome, OptionError> {
    let clients = server.client_views();
    let prepared = prepare(
        &server.model.options,
        &mut Host {
            model: &server.model,
            info: &server.info,
            env: GlobalEnv::new(&mut server.global_env, &server.model, &server.info),
            found,
            clients,
            client: None,
            formats: Vec::new(),
            jobs: None,
        },
    )?;
    commit_set(&mut server.model.options, prepared)
}

impl Server {
    /// `utf8_update_width_cache` (utf8.c:412): the server's widths follow
    /// tmux's own table and `codepoint-widths` (server.c:212 at start, then
    /// on every change). The pane grid also joins characters as tmux's
    /// `screen_write_combine` does, which reads
    /// `variation-selector-always-wide` as it writes.
    pub(crate) fn update_width_cache(&self) {
        let tree = vtmux_core::options::TreeId::Server;
        let items = self.array_option(tree, "codepoint-widths");
        vtmux_core::width::set_codepoint_widths(&items);
        vtmux_vt::set_width_overrides(&vtmux_core::width::grid_width_ranges());
        let vs16_wide = self
            .model
            .number_option(tree, "variation-selector-always-wide");
        vtmux_vt::set_tmux_clusters(vs16_wide != 0);
    }

    /// `options_push_changes` (options.c:1359-1475) for option `name`,
    /// the parts vtmux has.
    pub(crate) fn options_push_changes(&mut self, name: &str) {
        if name.starts_with('@') {
            // User options cannot affect layout, pane geometry, or window
            // sizes, so skip `update_all_offsets` and `recalculate_sizes`,
            // while still requesting a full redraw because formats/styles
            // (e.g. `status-left`) can reference `@user` options.
            self.request_full_redraw_all();
            return;
        }
        if name == "automatic-rename" {
            // options.c:1380-1386: windows with it on look again.
            let windows: Vec<_> = self.model.windows.keys().copied().collect();
            for w in windows {
                self.model.mark_for_rename(w);
            }
        }
        if name == "key-table" {
            // options.c:1399-1401: every client goes back to the (new)
            // default key table.
            let ids: Vec<_> = self.clients.keys().copied().collect();
            for id in ids {
                self.set_key_table(id, None);
            }
        }
        if name == "status" || name == "status-interval" {
            // options.c:1409-1411.
            self.status_timer_start_all();
        }
        if name == "codepoint-widths" || name == "variation-selector-always-wide" {
            // options.c:1460-1461: utf8_update_width_cache; tmux reads the
            // other as it writes (screen_write_combine).
            self.update_width_cache();
        }
        if matches!(name, "window-style" | "window-active-style") {
            // options.c:1425-1429: PANE_STYLECHANGED|PANE_THEMECHANGED.
            for pane in self.model.panes.values_mut() {
                pane.requests.theme_changed();
            }
        }
        if name == "monitor-silence" {
            // options.c:1422: alerts_reset_all.
            self.model.alerts_reset_all();
        }
        if name == "pane-scrollbars" {
            // options.c:1448-1451: every auto-hidden bar hides.
            let panes: Vec<_> = self.model.panes.keys().copied().collect();
            for p in panes {
                self.model.scrollbar_hide(p);
            }
        }
        if matches!(
            name,
            "pane-border-status"
                | "pane-border-lines"
                | "pane-scrollbars"
                | "pane-scrollbars-position"
                | "pane-scrollbars-style"
        ) {
            // options.c:1437-1446, 1452-1458: layout_fix_panes everywhere
            // (plus `pane-border-lines` so `sync_borderless` stays fresh).
            let windows: Vec<_> = self.model.windows.keys().copied().collect();
            for w in windows {
                self.model.fix_panes(w);
            }
        }
        if name == "command-alias" {
            // cmd_get_alias reads the option at every parse.
            vtmux_core::cmd::set_command_aliases(
                self.array_option(vtmux_core::options::TreeId::Server, "command-alias"),
            );
        }
        if name == "history-limit" {
            // options.c:1464-1466: session_update_history.
            self.model.update_history();
        }
        if name == "default-terminal" {
            // tty_set_italics (tty.c:728-744): `italics_as_standout` depends on
            // `default-terminal`, changing how already-displayed italic cells
            // are encoded without changing the cells themselves.
            for c in self.clients.values_mut() {
                if c.attached.is_some() {
                    c.compositor.invalidate();
                }
            }
        }
        // options.c:1471: recalculate_sizes, whose offset part is that
        // every view is worked out again (a status line that comes or goes
        // changes the area).
        self.update_all_offsets();
        self.push_option_changes();
    }
}
