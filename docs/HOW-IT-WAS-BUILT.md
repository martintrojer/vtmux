# How vtmux was built

AI agents write most of vtmux. One human runs them and owns the result. tmux 3.8a is the spec, and machines check that vtmux matches it, on every push. Nobody reads every line by hand.

## Who wrote it

- **Agents write the code.** pi agents work as a crew: tasks, workers in their own worktrees, reviews, merges. One human, Martin Trojer, runs the crew, makes the design decisions and decides what lands.
- **Design first.** Every design decision is written down and numbered (D1–D31 and D33–D35). A change that contradicts one updates the decision first.
- **The size of it.** Over 1,200 commits from 29 October to 12 November 2026; over 200k lines of Rust, tests included ([counts](test-health/2026-11-12-counts.md)).

## tmux 3.8a is the spec

- vtmux doesn't guess at what tmux does. Agents read tmux 3.8a's source as the reference and cite it where a behaviour isn't obvious: 2,917 comment lines cite 138 of tmux's 155 source files.
- The tests compare against tmux 3.8a built from its release tag, never whatever `tmux` happens to be installed.
- The core is ordinary Rust. tmux's behaviour is reproduced where scripts can see it (output, errors, IDs, ordering), and a test pins each case.

## How it's verified

Mechanically. The gate (`scripts/check.sh`) runs all of this ([counts](test-health/2026-12-18-counts.md)):

| Check | What it does | Today |
|---|---|---|
| tmux's own test suite | the `regress/` tests from the 3.8a tag, against vtmux (patched only as `compat/patches/` records) | 179 of 182 pass, 2 flaky ones are scored separately, 1 expected failure is recorded with its reason (it greps tmux's debug log) |
| Behaviour oracle | scenarios recorded once from real tmux 3.8a (CLI output, control-mode streams, screens compared as grids), replayed against vtmux | 467 scenarios; any mismatch fails the gate |
| Live upgrade | the same replay with vtmux upgrading itself in place after every third step, and after every step for a short list of scenarios (in `scripts/check.sh`) | 452 of 467 have an upgrade point under `--upgrade-every 3`; 6 have automatic upgrades disabled with the reason written down, and 9 have only three steps, so no upgrade falls between them |
| Divergences | every intended difference from tmux, with evidence, in [compat/DIVERGENCES.md](../compat/DIVERGENCES.md) | 82 entries: 22 tmux bugs not copied, 28 not done yet, 6 opt-in extensions, 12 other deliberate differences, 14 closed (vtmux matches tmux) |
| Lints and unit tests | `cargo fmt`, `clippy` pedantic with warnings as errors, the workspace's tests | about 1,750 `#[test]`s |
| CI | the whole gate | Linux on every push; macOS on main, pull requests and weekly |

A behaviour fix lands with an oracle scenario or a regress test that proves it. A test that stops passing fails the gate, and so does one that starts passing while still marked as failing.

## Check it yourself

From a checkout, after `mise trust && mise install`:

```sh
mise exec -- cargo xtask ref-tmux        # build the reference tmux 3.8a
mise exec -- cargo xtask regress         # tmux's own tests against vtmux
mise exec -- cargo xtask oracle replay   # the 467 scenarios
mise exec -- cargo xtask oracle replay --upgrade-every 3
mise exec -- bash scripts/check.sh       # the whole gate, as CI runs it
```

## How it's reviewed

- **Every change:** a second model reviews it in a fresh context before it merges.
- **Every milestone:** a review panel drawn from two model families. For 3.8-rc1: 9 reviewers, no critical or high findings, every medium fixed and the code fixes re-reviewed. Panel records with their evidence are in [docs/test-health/](test-health/).

## Unsafe code

- `unsafe` is allowed in two places only (D10): `crates/vtmux-vt`, the wrapper over libghostty-vt, and `crates/vtmux-server/src/sys/`, the OS calls. Every other crate is `#![forbid(unsafe_code)]`, and vtmux-server denies it outside `sys/`.
- 93 `unsafe` blocks in all (90 in production code): 3 in vtmux-vt and 90 in `sys/` (87 production, 3 test; most of them for ptys, live upgrade and user lookup).
- Below that sit the vendored Ghostty bindings (`third_party/libghostty-rs`, 420 `unsafe` blocks in code, 421 with doctests, mostly FFI calls) and Ghostty itself (Zig, the libghostty-vt 1.1.0 release) with 41 local patches, each explained in its `VENDOR.md`.

## Not done yet

- No external human audit, of security or of the code.
- No distro packages: install with mise, the release tarballs or `cargo install`.
- No macOS performance numbers yet; the published ones are from Linux.
- The author runs it as his tmux every day.

## Who maintains it

Martin Trojer. Bugs and questions go to [GitHub issues](https://github.com/martintrojer/vtmux/issues).
