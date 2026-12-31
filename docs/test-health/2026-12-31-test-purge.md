# Test purge, 2026-12-31

22 redundant tests deleted, 97 slow or overlapping ones trimmed or merged, the most frequent CI flake made deterministic, and CI's `lint` and `ghostty-zig` split into jobs of their own. Every delete and trim passed a refutation by a second model before it was applied; none of the 128 protected tests (those that have caught a bug) was deleted.

## Limits of these numbers

- **AFTER is 7 runs, not 10, and of 40661127, not the final commit.** A job time limit cut the set off in run 8, and it was not repeated. The final commit adds fixes for the two tests that failed in it, checked by repetition (below), not by another full set.
- **The base moved.** BEFORE is 65e28327. This branch starts at 8cf99740, which has 23 more tests (#41).
- **The host was shared** in both sets (Mac16,6, 16 cores, load 10-26 BEFORE, 14-22 AFTER), so small differences are noise.
- **CI times are estimates** from job and stage medians. The new matrix has not run on GitHub.
- **The slow gate was not run whole.** Run: lint, `cargo test --workspace`, a type-check for x86_64 Linux, one regress script and four oracle scenarios. Not run: the full regress and replays, and `ghostty-zig`. No published-crate production code changed (only `#[cfg(debug_assertions)]` test hooks and `xtask`'s `--only` glob helper).

## Tests

| | BEFORE | AFTER |
|---|---:|---:|
| `#[test]` functions | 1854 (1877 at the branch point) | 1834 |
| run on macOS, passed + ignored | 1992 + 6 | 1972 + 6 |
| skipped with `SKIP:` | 8 lines | the same 8 |
| `cargo test --workspace`, median wall | 298 s (10 runs) | 239 s (7 runs) |
| runs with a failure | 4 of 10 | 3 of 7 |

The flake rate did **not** improve in the measured set. All three failed runs were `alerts_silence_flag`, a regression of this change: its new wait stopped once one of two windows was silent. One of them also hit `a_client_that_comes_and_goes_first_leaves_the_starter_a_server`, an old race. Both are fixed in the final commit.

Seconds per binary, median of the runs:

| binary | BEFORE | AFTER |
|---|---:|---:|
| attach | 124.4 | 102.7 |
| cli | 49.4 | 37.9 |
| upgrade | 24.6 | 20.9 |
| control | 18.6 | 10.6 |
| resurrect | 12.8 | 12.4 |
| snapshot_term | 10.8 | 9.9 |
| state_roundtrip | 9.2 | 7.3 |
| vtmux_server | 8.5 | 8.3 |
| vtmux_vt | 4.3 | 3.1 |

Each test alone (`scripts/test-times.sh <binary> 4`, one sample, final commit), summed: attach 458 to 429 s, cli 164 to 140 s, control 65 to 36 s, upgrade 87 to 80 s. The largest changes:

| test | BEFORE s | AFTER s |
|---|---:|---:|
| `stalled_client_does_not_keep_the_server` (vtmux only now) | 22.5 | 2.4 |
| `format_jobs_chained` | 17.6 | 6.5 |
| `typed_meta_bspace_follows_the_backspace_option` | 14.3 | 4.5 |
| `options_core_probes_over_cli` | 16.5 | 7.0 |
| `slow_reader_keeps_server_memory_bounded` | 14.5 | 8.4 |
| `pane_requests_reach_the_terminal_and_back` | 6.5 | 0.7 |
| `send_keys_bspace_follows_the_backspace_option` | 7.9 | 3.7 |
| `a_signal_as_the_client_re_executes_ends_it_as_attached` | 6.8 | 2.9 |
| `detach_client_e_runs_a_command_in_place_of_the_client` | 6.0 | 2.3 |
| `border_drag_in_one_read_fires_each_step` | 5.5 | 2.1 |

Trims that gained nothing measurable: `resize_window_flags_with_an_attached_client`, `aggressive_resize_counts_only_clients_looking_at_the_window`, `client_theme_reaches_the_theme_colours`, `clients_alike_share_a_border_showing_a_changing_process` and `latest_client_is_per_window` (13.3 s in the sample, 6.7 s in each of three repeats, 7.4 s BEFORE).

## Flakes

- **`leaving_the_alternate_screen_waits_for_the_timer`** (12 failed macOS jobs). The script forked `sleep 0.03` after the switch; on a slow runner the 250 ms resize timer ran out meanwhile, and its signal read as an early flush. The window now ends without a fork, before the timer can expire, and the script stamps its answer: a signal stamped after the timer could have expired is void, not an answer. An early flush still fails the test.
- **The same family, locally**: the client could attach before the script had its `WINCH` trap. It waits for the script now.
- **`a_synchronized_update_keeps_the_terminal_cursor`** (3 CI failures): tmux may draw a client again just after it attached. The test waits for that to settle.
- **`escape_escape_arrow_is_escape_then_arrow`**: typed before `stty raw` had run. It waits for a marker.
- **`regex_without_backreferences_is_linear`**: its trim was refuted, because its clock is the only check that a search is linear. The check stays, with a limit of 10 s instead of 1 s: a search takes milliseconds, a quadratic one would take minutes.
- **Server unit tests**: a test directory made while another test bound a socket got that umask and no search bit (`EACCES`). `temp_dir` sets the mode.
- **`keys_owner_config_binds`** needed nothing: it reads a bundled copy of the config, not the host's.

Repetition on the loaded host: the five attach tests above 75 of 75, the server suite 8 of 8 after its fix.

**Open:** `openpty`/`forkpty` sometimes fails on this Mac with errno -6, for the reference tmux too, and then fails whichever test asked. It hit repetition runs (last: 1 of 15 pairs of the alert tests), none of the full sets. The limit is 511 PTYs, but over 400 were free seconds later, so the cause is not known. New fan-outs run at most 4 worlds at once where 8 was tried first.

## CI

| | BEFORE min | AFTER min (estimate) |
|---|---:|---:|
| Linux, longest job | 21.0 (`lint,ghostty-zig`) | 15.0 (`ghostty-zig`) |
| macOS, 3 jobs at once | 38.3 | 28.8 |
| runner minutes, Linux / macOS | 66 / 73 | 71 / 79 |

The macOS jobs start longest first. `max-parallel` stays 3, set on purpose against queue timeouts (193b2456); 5 would give about 19.5 min, but one run would hold every macOS runner of the plan. Queueing for a runner, often longer than the run, is not in these numbers and is not improved: each run asks for slightly more runner time. The first run after this fills a new `ghostty-zig` cache and is slower.

## What is left

- `slow_terminal_detaches_promptly` (32 s), `stalled_terminal_keeps_server_memory_bounded` (30 s) and `detach_after_stall_is_not_behind_a_backlog` (21 s): real time under a stalled terminal, kept.
- `resurrect_saves_and_restores_as_with_tmux_and_across` failed once in the BEFORE set and is not diagnosed.

Raw data (not in the repo): `/tmp/vtmux-test-purge/`, `baseline-*.json`, `after-10x.json`, `after-slow-tests.json`.
