# Performance

vtmux against tmux 3.8a: release builds, same host, same scripts. A ratio is vtmux / tmux, so under 1 means vtmux uses less. Where vtmux loses, the table says **Worse**.

The trade is Ghostty's: speed over a few MB. vtmux holds more memory when idle and per pane, far less once scrollback grows, and spends far less CPU on output. Every number comes from a dated run, with its command, host, load and raw output, in [`docs/test-health/`](test-health/), which also has the method.

## At a glance

| | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| 1M lines of scrollback, settled | 622 MB | 103 MB | 0.17x |
| 10 panes x 100k lines, settled | 629 MB | 100 MB | 0.16x |
| 20 panes streaming at a 100k limit | 1.25 GB | 217 MB | 0.17x |
| Idle server | 4.5 MB | 10.0 MB | 2.2x **Worse** |
| Each idle pane | 5.8 KB | 20.1 KB | 3.5x **Worse** |
| Pane output, no client | | | 0.27-0.37x CPU |
| Pane output, one client attached | | | 0.26-0.32x CPU |
| 8 clients, a 20 MB flood | | | 0.03-0.11x CPU |
| Redraw-heavy output, bytes to the terminal | 10.1 MB | 0.12 MB | about 84x fewer, at 0.40x CPU |
| Agent TUIs, 5-20 panes, 1-2 clients | | | 0.39-0.88x CPU |
| 100 agent panes | | | 0.70x CPU |
| 32 clients on one window | | | 1.6x CPU **Worse** |
| Idle server with the owner's config | 171 ms CPU a minute | 47 ms | 0.28x |
| Key echo, p50 | 0.27 ms | 0.35 ms | 1.3x **Worse** |
| Key echo next to a `yes` flood, p50 | 1.40 ms | 0.32 ms | 0.23x |
| A command while a client floods keys, p50 | 22.6 ms | 14.2 ms | 0.63x |
| `new -d` | 9.8 ms | 7.4 ms | 0.76x |
| 20,000 commands piped into `-C` | 154 ms | 99 ms | 0.64x |
| Creating 400 panes | 240 ms CPU | 470 ms | 2.0x **Worse** |
| Search a 1M-line history | 2.09 s | 0.47 s | 0.22x |
| `capture-pane -S -` of 1M lines | 1.22 s | 0.48 s | 0.40x |
| Alternate screen up over 1M lines of history | 5 ms | 3 ms | 0.60x |
| Live upgrade, 10 panes x 100k lines | kill-server | 1.1-1.3 s | |
| Release binary, stripped | 1.3 MB | 10.3 MB | 8.2x **Worse** |

## Memory

Each pane is a libghostty terminal with its own render state, so a small server costs a few MB more. Scrollback is where that turns around: vtmux compresses history once it goes quiet, or in small steps while a pane keeps streaming, and tmux never gives memory back.

| | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| Idle server | 4.5 MB | 10.0 MB | 2.2x |
| 400 idle panes | 6.7 MB | 17.7 MB | 2.6x |
| A hidden full pane (101 windows) | 48 KB | 74-80 KB | 1.6x |
| 100k lines, right after the output | 66.2 MB | 108.0 MB | 1.6x |
| 100k lines, settled (15 s later) | 66.2 MB | 20.0 MB | 0.30x |
| 1M lines, right after the output | 622 MB | 981 MB | 1.6x |
| 1M lines, settled (72 s later) | 622 MB | 103 MB | 0.17x |
| After a copy-mode search of 1M lines, mode left | 1.2 GB | 102 MB | 0.09x |

Fresh history costs up to 1.6x tmux's until the pass finishes: about 15 s after 100k lines, 70 s after 1M. Panes that never stop streaming shrink too (1000 lines/s each, at `history-limit 100000`):

| streaming panes | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| 1 | 66 MB | 19 MB | 0.29x |
| 5 | 315 MB | 59 MB | 0.19x |
| 20 | 1.25 GB | 217 MB | 0.17x |

A string a program never ends is held up to `input-buffer-size`, as tmux holds it, then skipped: 12 panes with 8 MiB of an open OSC 52 each cost 49 MB in all (11 MB idle; tmux 165 MB).

vtmux also spent less server CPU on those runs (66.9 s against 76.2 s over 12 minutes at 20 panes). Ten agent panes over 30 minutes: neither server grows (vtmux 21.9 to 22.1 MB, tmux 6.5 MB).

## CPU and rendering

vtmux parses output faster than tmux and draws whole frames: one per client, only the cells that changed, inside synchronized output, with non-echo PTY frames paced to 125 Hz (8 ms) so floods coalesce into far fewer frames. Under a flood it sends a tiny fraction of tmux's bytes. Latest run (commit `2ec0fb4c`, release profile, load 0.4), server CPU:

| 100 MB of log text | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| no client, plain / 19% SGR | 2.35 / 2.93 s | 0.64 / 1.07 s | 0.27x / 0.37x |
| one client, plain, sync off / on | 2.56 / 2.67 s | 0.68 / 0.70 s | 0.27x / 0.26x |
| one client, SGR, sync off / on | 3.72 / 3.76 s | 1.19 / 1.20 s | 0.32x |
| bytes to the terminal per byte of output, plain | 1.03 | 0.0055 | 0.005x |

| other floods | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| `render`: 4 panes of cursor-addressed redraws, bytes sent | 10.1 MB | 0.12 MB | 0.012x |
| `render`, server CPU (sync off / on) | 0.61 / 0.63 s | 0.25 / 0.25 s | 0.41x / 0.40x |
| 8 panes each `cat` 20 MB at once, server CPU | 5.34 s | 1.05 s | 0.20x |
| 8 clients, one 20 MB flood, sync off / on | 1.23 / 5.05 s | 0.14 / 0.14 s | 0.11x / 0.03x |

The cost is memory with clients attached: 2.4x to 3.1x tmux's RSS (23.8-24.0 MB against 7.7-7.8 MB with 8 clients).

## Agent panes and many clients

Agent TUIs (`scripts/agent_tui.py`, a synthetic pi-like renderer: a spinner, streamed words, tool output, all in synchronized updates) cost less than tmux spends — and with `?2026h` screen-hold skipped for hidden panes and same-read `?2026l` pairs, both CPU and RSS scale much better with pane count. Server CPU, release profile:

| | tmux 3.8a | vtmux | vtmux / tmux | RSS (tmux) |
|---|---|---|---|---|
| 5 panes, 1 client | 2.3% | 1.6% | 0.70x | 15.1 MB (6.6) |
| 5 panes, 2 clients | 2.4% | 2.1% | 0.88x | 18.2 MB (6.8) |
| 10 panes, 1 client | 3.1% | 2.0% | 0.65x | 15.8 MB (7.1) |
| 10 panes, 2 clients | 3.3% | 2.4% | 0.73x | 18.7 MB (7.3) |
| 20 panes, 1 client | 5.9% | 2.3% | 0.39x | 16.9 MB (8.6) |
| 20 panes, 2 clients | 6.2% | 2.9% | 0.47x | 20.0 MB (8.6) |
| 50 panes, 1 client | 15.3% | 11.1% | 0.73x | 56 MB (11.5) |
| 100 panes, 1 client | 32.1% | 22.5% | 0.70x | 100 MB (17.8) |
| 16 clients on one window of 4 panes | 3.0% | 5.3% | 1.7x | 25.5 MB (7.1) |
| 32 clients on one window of 4 panes | 5.2% | 8.3% | 1.6x | 42.8 MB (9.2) |

tmux's cost is parsing, so it grows with panes; vtmux parses cheaper and pays per frame, so it wins on many panes and loses on many clients. Clients that show a window alike share its drawing, status rows, and frame bytes: 32 clients cost 1.6x tmux, and idle bystander clients on unaffected windows are skipped on pane-output-only turns. A frame costs one composed row per changed row, and a client's acknowledgement wakes no render: 5 clients on one window cost 1.39x tmux. Switching to a hidden full window (`C-b n` to its last byte) takes 2.5 ms against tmux's 5.1 ms.

## Latency

| | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| key echo p50 / p90, other pane idle | 0.27 / 0.31 ms | 0.35 / 0.39 ms | 1.3x |
| key echo p50 / p90, next to a `yes` flood | 1.40 / 1.79 ms | 0.32 / 0.39 ms | 0.23x |
| `display -p` p50 / p90, a client flooding keys | 22.6 / 25.6 ms | 14.2 / 15.2 ms | 0.63x |
| `new -d` | 9.8 ms | 7.4 ms | 0.76x |
| switch windows at 300x80 (macOS), 10 characters a line | 0.48-0.49 ms | 0.35-0.40 ms | 0.7-0.8x |
| switch windows at 300x80 (macOS), full lines | 1.15-1.37 ms | 1.58-1.86 ms | 1.4x **Worse** |
| start with the owner's config until it answers | 102 ms | 101 ms | 0.99x |
| a command while a script pipes commands into `-C` | 8.0-17.0 ms | 2.9-5.1 ms | 0.30-0.36x |

vtmux is 0.08 ms behind with no flood (median of three runs). The server's part is one composed row and a diff of the cells that changed; the rest is the attached client, which relays each key and frame where tmux's server owns the terminal itself. Next to a flood vtmux is far ahead, because non-echo PTY output is paced to 125 Hz while recently typed panes are exempt so a key's echo goes at once. A client typing a flood (a huge paste) is read 4 KB a loop turn, as tmux reads it, so commands still answer.

## Control mode

A script that pipes commands into `vtmux -C` gets its answers in less time than tmux takes. 20,000 lines piped at once, until the client exits:

| | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| `display -p ok`, wall | 154 ms | 99 ms | 0.64x |
| `display -p` with 3 formats, wall | 249 ms | 138 ms | 0.55x |
| a command client's `display -p ok` meanwhile | 8.0-17.0 ms | 2.9-5.1 ms | 0.30-0.36x |

The output of the lines one read brings goes out in one write, and a command shares its client's environment instead of copying it. A script's stdin is read 4 KB a turn, like a terminal's keys, so other clients keep their turns.

## Big histories

Reading and searching a 1M-line history is much faster than tmux, and bringing up the alternate screen over one is slightly faster. Release build, one 120x40 pane of log lines (`scripts/bench-history-read.py`):

| 1M lines | tmux 3.8a | vtmux | vtmux / tmux |
|---|---|---|---|
| copy-mode `search-backward`, plain / coloured lines | 2.09 / 1.95 s | 0.47 / 0.61 s | 0.22x / 0.31x |
| copy-mode `search-forward`, plain / coloured lines | 1.96 / 1.99 s | 0.31 / 0.42 s | 0.16x / 0.21x |
| `capture-pane -p -S -` | 1219 ms | 483 ms | 0.40x |
| `capture-pane -p -e -S -`, plain / coloured lines | 5.27 / 6.10 s | 1.11 / 3.08 s | 0.21x / 0.50x |
| `capture-pane -p -M -S -` (copy mode's copy) | 1211 ms | 461 ms | 0.38x |
| enter copy mode, history compressed | 220 ms | 57 ms | 0.26x |
| enter copy mode, fresh history | 373 ms | 473 ms | 1.27x **Worse** |
| alternate screen up (vim, less) | 5 ms | 3 ms | 0.60x |
| copy-mode search with the alternate screen up | 1.74 s | 0.57 s | 0.33x |

The alternate screen leaves the primary history where it is and reads the saved primary screen and OSC 133 marks lazily, as tmux does. Copy-mode search scans wrapped logical lines in a single pass, and copy-mode reflow materialises rows lazily with a source-row cache. Copy mode on top of the alternate screen copies that history, as tmux's does: entering costs what fresh-history entry costs.

## Live upgrade

`vtmux-upgrade -b` onto the same binary, one attached and two control clients, from the request to the client's redraw. tmux has no live upgrade: its answer is `kill-server`.

| panes x lines of history | fresh | compressed | snapshot |
|---|---|---|---|
| 1 x 10k | 46 ms | 38 ms | 1.3 MB |
| 1 x 100k | 207 ms | 127 ms | 11.5 MB |
| 10 x 10k | 150 ms | 138 ms | 11.4 MB |
| 10 x 100k | 1.26 s | 1.14 s | 113 MB |
| 10 x 100k, onto a build of another Ghostty pin | 9.9 s | 10.4 s | 57 MB |
| 1 x 1M, vim up | 1.8 s | | 111 MB |
| 1 x 1M, vim up, onto another pin | 14.2 s | | 113 MB |

Onto a build with another Ghostty pin, history travels as rows and is decoded twice, about a second per 100k lines; that is the upgrade after a pin bump, not the daily one. RSS after the upgrade is what the compressor would have left (147 MB at 10 x 100k, from 1.56 GB fresh).

vim up over the history costs about what it costs without (1.6 s and 13.7 s at 1M lines). Onto another pin the stream also carries the history vim hides as the copy a build without Ghostty patch 0038 reads, so a downgrade keeps it: twice the bytes, not twice the time. A downgrade onto such a build with vim up over 1M lines takes 34 s.

## Binary and build profile

The release profile is fat LTO in one codegen unit, stripped. Against cargo's default:

| | default | vtmux's profile |
|---|---|---|
| stripped binary (tmux 3.8a: 1.3 MB), a 2026-11-09 build without kitty graphics (today's: 10.3 MB) | 10.7 MB | 10.0 MB |
| gzipped, in the release tarball | 4.41 MB | 4.28 MB |
| server CPU, agent panes and many clients | | 7-18% less |
| key echo p50 (a 2026-11-09 build; today's: 0.35 ms on Ryzen 7 5700X3D) | 0.43 ms | 0.38 ms |
| output parsing (Ghostty's, untouched by LTO) | | flat |
| build after touching `vtmux-core` | 108 s | 118 s |

`cargo install vtmux` builds the "default" column: a published crate does not carry the workspace's profile. The environment line in [RELEASING.md](RELEASING.md#what-cargo-install-vtmux-gets) builds this profile.

Ghostty is linked in statically (1.35 MB of text; tmux links libevent and ncurses). `panic = "abort"` would save 0.67 MB, but a live upgrade catches a panic to switch back to the old binary, so panics unwind.

## How it's measured

- Primary refresh: commit `2ec0fb4c`, 2026-12-30, Linux 7.4.0, AMD Ryzen 7 5700X3D (16 CPUs), load 0.2-1.8, release profile (`cargo build --release`), median of 3 runs (`scripts/bench.py` and `scripts/bench-history-read.py`). Covers idle, scale (400 panes), history (`spec`), startup, throughput (detached & attached), `render`, `many_clients` (8 clients), `agent_panes` (5-20 panes), `key_echo`, `key_flood`, `control_piped`, 1M-line history reads/searches, same-binary live upgrades, and stripped binary size.
- Major improvements in this refresh (merged through `2ec0fb4c`): 125 Hz (8 ms) non-echo PTY frame pacing with typed-pane exemption, idle bystander client render skip, shared client-independent status rows, skipping `?2026h` screen holds on hidden panes and same-read `?2026l`, single-pass wrapped-line copy-mode search, lazy copy-mode reflow, lazy alt-screen primary/OSC-133 reads, `capture-pane` wide-char and `-M` fast paths, and snapshot validation/page-export fast paths.
- Earlier host rows kept where not re-run (streaming `trickle`, owner-config idle/startup, 1M-line settled/post-search memory, 50-100 agent panes, 16-32 clients, 8x20 MB multi-pane flood, cross-pin live upgrades, default vs LTO profile): shared Linux 6.16 server (AMD EPYC Genoa, 96 CPUs), 2026-11-05 to 2026-11-13 dated runs in `docs/test-health/`. macOS numbers are not collected yet.
- Only the server process: CPU from `/proc/<pid>/stat` or `schedstat`, RSS from `VmRSS`, never the pane children.
- Clients are the binary's own `attach` on a PTY the bench drains, counting every byte and synchronized frame.

## Running the benchmarks

```sh
mise exec -- python3 scripts/bench.py                 # every default scenario, about 39 min
mise exec -- python3 scripts/bench.py idle scale      # chosen scenarios
BASE=/path/to/older/vtmux mise exec -- python3 scripts/bench.py agent_panes   # against an earlier build
mise exec -- python3 scripts/bench-micro.py flood many_panes clients status jobs
mise exec -- python3 scripts/bench-history-read.py [--styled] <binary> <label> 100000 1000000
```

Every scenario, environment variable and typical time is in the method under `docs/test-health/`. Put a new run there as `<date>-<name>.md` and update this page.

## Regression guard

`python3 scripts/bench.py --smoke` fails when vtmux got worse: about a minute on an idle host. In CI it is the `perf-smoke` job (Linux, on every push and weekly, `continue-on-error`, so it never blocks a merge).

| metric | limit |
|---|---|
| RSS: idle server, 400 idle panes, `bench-history-memory.sh spec` | `perf/baseline.json` + max(25%, 8 MB) |
| server CPU vtmux / tmux 3.8a, 30 MB of output, plain and SGR | the baseline's ratio x 1.5 |

RSS is compared with a baseline recorded on the CI runner; CPU as a ratio measured in the same run, which cancels the machine's speed. Refresh the baseline only for an intentional change, with the reason in the commit message.
