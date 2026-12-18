# vtmux

**Drop-in tmux replacement. Modern stack. Better rendering. Live upgrades.**

tmux 3.8a, reimplemented in Rust on [libghostty-vt](https://github.com/ghostty-org/ghostty). Same CLI, config, formats, hooks and control mode, so your `.tmux.conf`, plugins and scripts work unchanged.

## Compliance

vtmux is tmux 3.8a to everything that talks to it: the same commands, options, formats, hooks, key tables, control mode and error messages, byte for byte where scripts can see them.

- **tmux's own test suite:** 179 of its 182 regress tests pass; 2 flaky tests are scored separately and 1 is an expected failure (recorded).
- **A behaviour oracle:** 467 scenarios recorded from real tmux 3.8a (screens, output, formats, control-mode streams) are checked against vtmux, with explicit divergences recorded in [compat/DIVERGENCES.md](https://github.com/martintrojer/vtmux/blob/main/compat/DIVERGENCES.md); 452 of them have an upgrade point under `--upgrade-every 3` (6 have automatic upgrades disabled with the reason written down, and 9 have only three steps, so no upgrade falls between them).
- **Your terminal:** Ghostty, WezTerm, foot, kitty, Alacritty, rio, xterm and some 2,600 other terminals from ncurses' database work out of the box, with the same features and colours tmux gives them, even on a host that has no terminfo entry for yours.
- **Your setup:** a real `.tmux.conf` with TPM plugins gives the same options, key bindings, hooks and screens as tmux 3.8a on macOS and Linux.
- **Restores across reboots:** tmux-resurrect and tmux-continuum work as with tmux, and a save made under either restores under the other.
- **Where it differs on purpose:** real tmux bugs (data loss, hangs) are fixed and listed in [compat/DIVERGENCES.md](https://github.com/martintrojer/vtmux/blob/main/compat/DIVERGENCES.md); everything else vtmux adds is opt-in.

## Compared with tmux 3.8

Measured, not assumed: release builds against tmux 3.8 on the same host ([numbers](https://github.com/martintrojer/vtmux/blob/main/docs/PERFORMANCE.md)).

| | vtmux vs tmux 3.8 |
|---|---|
| **Big scrollback** | 1M lines settle at 103 MB vs 622 MB. 20 panes streaming nonstop at a 100k limit: 217 MB vs 1.25 GB. Searching or capturing all of a 1M-line history takes 0.2-0.55x tmux's time; vim or less opens over it in 3 ms, as in tmux. |
| **CPU** | Pane output costs 0.43-0.54x tmux's server CPU, 0.48-0.58x with a client attached, 0.06-0.19x with 8 clients. An idle server with a real config (TPM, a status poller): 0.28x. Agent TUIs: 0.76-0.92x at 5-20 panes, 0.7x at 100. |
| **Rendering** | One frame per client, only what changed, inside synchronized output, the cursor placed once: no cursor jumping under heavy output. A redraw-heavy benchmark sends 0.07 MB where tmux sends 10.1 MB, at 0.3x the CPU. |
| **What it costs** | An idle server uses 8.5 MB vs 4.2 MB, each idle pane 20 KB vs 5.3 KB, the binary is 10.4 MB vs 1.3 MB. A key's echo takes 0.30 ms vs 0.21 ms. Many clients on one window cost more CPU than tmux (1.4x at 5). |

## What tmux can't do

### Live upgrades

Swap the binary under a running server. Shells, editors and builds keep running, clients stay attached, scrollback comes along. Between builds with the same Ghostty patch stack, 10 panes with 100k lines each move in under a second; an upgrade across a Ghostty pin uses the row format and takes about 10 s for 10 panes of 100k lines.

```sh
mise upgrade github:martintrojer/vtmux
ln -sf "$(mise which vtmux)" ~/.local/bin/tmux   # if you linked it as tmux
tmux vtmux-upgrade -b "$(mise which vtmux)"    # installed as tmux (symlink)
vtmux vtmux-upgrade -b "$(mise which vtmux)"   # standalone install
```

Without `-b` it takes the path the server started from, or, when the client's protocol differs from the server's, the client's own binary. Exit status: 0 upgraded, 1 not (the server runs on as it was), 2 upgraded without a part that did not read (stderr says which). The new binary must prove it read the server's state before it takes over, so `-b` naming anything else (a typo'd `/bin/echo`, a script) is refused with 1. The digest is a compatibility check before takeover, not authentication or sandboxing of the executable: the dry run executes `-b` as you, so name only binaries you trust. Downgrading to an earlier release works too.

Saving sessions across a reboot is a plugin's job: tmux-resurrect and tmux-continuum work on vtmux as on tmux. A save moves both ways, so going back to tmux keeps your sessions.

### Terminal features tmux drops

Protocols tmux 3.8a ignores, each opt-in behind a `vtmux-*` option (matching tmux when off):

- **Kitty keyboard protocol (`vtmux-kitty-keys`):** Shift+Enter, C-i apart from Tab, and Esc apart from Alt reach neovim, helix, and agent TUIs that ask. Key tables and the prefix work as in tmux.
- **Desktop notifications (`vtmux-notifications`):** OSC 9 and 777 notifications from background windows or popups reach Ghostty without `allow-passthrough`.
- **In-band resize (`vtmux-inband-resize`):** mode 2048 reports each new pane size in-band to neovim, with no `SIGWINCH` race.
- **Kitty graphics (`vtmux-graphics`):** `kitten icat` images draw in Ghostty clients, clipped to the pane like text, without `allow-passthrough`.
- **Program status (`vtmux-program-status`):** OSC 7501 state (`idle`, `working`, `done`, `blocked`, `error`) shows in `#{pane_program_*}` formats and the `vtmux-pane-program-status` hook; nothing goes to the outer terminal. `#{pane_program_title}` and `#{pane_program_message}` are untrusted text: do not put them raw in status formats where `#[` is parsed as style markup.
- **Program resume (`vtmux-program-resume`):** OSC 7577 lets programs in new non-empty panes (spawn or respawn) report how to relaunch them using a per-pane `OSC7577_TOKEN`, exposed in `#{pane_resume_command}`, `#{pane_resume_cwd}`, `#{pane_resume_pid}` and `vtmux-pane-program-resume`. vtmux never relaunches anything, and always strips an inherited `OSC7577_TOKEN` from panes and popups. See [docs/PROGRAM-RESUME.md](https://github.com/martintrojer/vtmux/blob/main/docs/PROGRAM-RESUME.md).

```tmux
%if "#{vtmux_version}"
set -s vtmux-kitty-keys on
set -s vtmux-notifications on
set -s vtmux-inband-resize on
set -s vtmux-graphics on
set -s vtmux-program-status on
set -s vtmux-program-resume on

# Optional: show OSC 7501 status in the status bar
set -g status-right '#{pane_program_app} #{pane_program_state}'
set-hook -g vtmux-pane-program-status 'refresh-client -S'
%endif
```

### Pane blend

Inactive panes dim, every cell, like Ghostty's unfocused splits. You always know where you're typing, and it costs no screen space.

```tmux
%if "#{vtmux_version}"
set -g vtmux-pane-inactive-blend 'fg=bg/25,bg=bg/25'
%endif
```

`vtmux-pane-active-blend` does the same for the active pane. All the options: [docs/PAPERCUTS.md](https://github.com/martintrojer/vtmux/blob/main/docs/PAPERCUTS.md).

## Install

With [mise](https://mise.jdx.dev) (macOS 15 or later on Apple silicon, Linux x86_64 and aarch64):

```sh
mise use -g github:martintrojer/vtmux
ln -sf "$(mise which vtmux)" ~/.local/bin/tmux   # optional: be tmux (again after each upgrade)
```

On a Linux with glibc older than 2.35 (EL9, Debian 11), take the static build: `mise use -g "github:martintrojer/vtmux[matching=musl]"`. Tarballs are on the [releases page](https://github.com/martintrojer/vtmux/releases).

With cargo (needs Zig 0.17): `cargo install --locked vtmux`. More in [RELEASING.md](https://github.com/martintrojer/vtmux/blob/main/docs/RELEASING.md).

With Nix (Linux and macOS):

```sh
nix profile install github:martintrojer/vtmux                # vtmux only
nix profile install github:martintrojer/vtmux#vtmux-as-tmux  # vtmux + tmux symlink
```

`flake.nix` also provides `overlays.default` and `devShells.default`; use `packages.<system>.vtmux-as-tmux` for Home Manager's `programs.tmux.package`.

vtmux goes by the name it is started under. As `vtmux`, it sits next to your tmux with its own sockets. As `tmux` (the link above), it is tmux: `tmux -V` prints `tmux 3.8a` and it uses tmux's sockets. A simple alias (`alias tmux=vtmux`) runs it as `vtmux`, which is probably not what you want: use a symlink (as above) or a shell function that sets the name, `tmux() { (exec -a tmux vtmux "$@"); }` (bash, zsh). Inside a vtmux pane, `tmux` reaches its server either way.

## Also

- **All the baggage.** The quirks plugins and scripts depend on are kept, byte for byte. Not a re-imagining: if you want a new multiplexer model, use Zellij. vtmux is for keeping your tmux setup and putting a better core under it.
- **Opt-in, never surprising.** Paper-cut fixes and new terminal features are opt-in (a `vtmux-*` option) or invisible to scripts. Real tmux bugs (data loss, hangs) are fixed by default and listed in [compat/DIVERGENCES.md](https://github.com/martintrojer/vtmux/blob/main/compat/DIVERGENCES.md).
- **Just the core.** No agent integration, no extra TUI, no session save and restore of its own: only what tmux and its plugins can't do.

**Status:** stable ([3.8a](https://github.com/martintrojer/vtmux/blob/main/CHANGELOG.md)), used as the author's tmux every day. [How it works](https://github.com/martintrojer/vtmux/blob/main/docs/ARCHITECTURE.md). [Known issues](https://github.com/martintrojer/vtmux/blob/main/docs/KNOWN-ISSUES.md).

[How it was built](https://github.com/martintrojer/vtmux/blob/main/docs/HOW-IT-WAS-BUILT.md): agents, tmux 3.8a as the spec, and the checks.

[Security](https://github.com/martintrojer/vtmux/blob/main/SECURITY.md): reporting and threat model.

ISC license.
