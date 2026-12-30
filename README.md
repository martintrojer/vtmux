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

## Compared with tmux 3.8a

Measured, not assumed: release builds against tmux 3.8a on the same host ([numbers](https://github.com/martintrojer/vtmux/blob/main/docs/PERFORMANCE.md)).

| | vtmux vs tmux 3.8a |
|---|---|
| **Big scrollback** | 1M lines settle at 103 MB vs 622 MB. 20 panes streaming nonstop at a 100k limit: 217 MB vs 1.25 GB. Searching or capturing all of a 1M-line history takes 0.16-0.50x tmux's time; vim or less opens over it in 3 ms vs 5 ms. |
| **CPU** | Pane output costs 0.27-0.37x tmux's server CPU, 0.26-0.32x with a client attached, 0.03-0.11x with 8 clients. An idle server with a real config (TPM, a status poller): 0.28x. Agent TUIs: 0.39-0.88x at 5-20 panes, 0.70x at 100. |
| **Rendering** | One frame per client, only what changed, inside synchronized output, paced to 125 Hz for non-echo output with the cursor placed once: no cursor jumping under heavy output. A redraw-heavy benchmark sends 0.12 MB where tmux sends 10.1 MB, at 0.40x the CPU. |
| **What it costs** | An idle server uses 10.0 MB vs 4.5 MB, each idle pane 20.1 KB vs 5.8 KB, the binary is 10.3 MB vs 1.3 MB. A key's echo takes 0.35 ms vs 0.27 ms when idle (0.32 ms vs 1.40 ms next to a flood). Many clients on one window cost more CPU than tmux (1.4x at 5). |

## What tmux can't do

### Live upgrades

Swap the binary under a running server: shells, editors and builds keep running, clients stay attached, and scrollback comes along (under a second for 10 panes of 100k lines on the same Ghostty patch stack).

```sh
vtmux vtmux-upgrade                          # APT, Copr, Pacman (in-place binary)
vtmux vtmux-upgrade -b /path/to/new/vtmux    # Homebrew, mise, Nix (or downgrades)
```

Exit codes, dry-run validation, and per-package-manager upgrade commands: [docs/LIVE-UPGRADE.md](https://github.com/martintrojer/vtmux/blob/main/docs/LIVE-UPGRADE.md).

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

macOS 15+ (Apple silicon) and Linux (`x86_64`, `aarch64`):

```sh
brew install martintrojer/tap/vtmux                                 # Homebrew (macOS, Linux)
mise use -g github:martintrojer/vtmux                               # mise
sudo dnf copr enable martintrojer/vtmux && sudo dnf install vtmux   # Fedora, EPEL 9/10
nix profile install github:martintrojer/vtmux                       # Nix (or #vtmux-as-tmux)
```

Debian/Ubuntu APT repo, Arch Linux Pacman repo, static musl builds (older glibc), `cargo install`, release tarballs, and running `vtmux` as `tmux`: [docs/INSTALL.md](https://github.com/martintrojer/vtmux/blob/main/docs/INSTALL.md).

## Also

- **All the baggage.** The quirks plugins and scripts depend on are kept, byte for byte. Not a re-imagining: if you want a new multiplexer model, use Zellij. vtmux is for keeping your tmux setup and putting a better core under it.
- **Opt-in, never surprising.** Paper-cut fixes and new terminal features are opt-in (a `vtmux-*` option) or invisible to scripts. Real tmux bugs (data loss, hangs) are fixed by default and listed in [compat/DIVERGENCES.md](https://github.com/martintrojer/vtmux/blob/main/compat/DIVERGENCES.md).
- **Just the core.** No agent integration, no extra TUI, no session save and restore of its own: only what tmux and its plugins can't do.

**Status:** stable ([3.8a](https://github.com/martintrojer/vtmux/blob/main/CHANGELOG.md)), used as the author's tmux every day. [How it works](https://github.com/martintrojer/vtmux/blob/main/docs/ARCHITECTURE.md). [Known issues](https://github.com/martintrojer/vtmux/blob/main/docs/KNOWN-ISSUES.md).

[How it was built](https://github.com/martintrojer/vtmux/blob/main/docs/HOW-IT-WAS-BUILT.md): agents, tmux 3.8a as the spec, and the checks.

[Security](https://github.com/martintrojer/vtmux/blob/main/SECURITY.md): reporting and threat model.

ISC license.
