//! Behaviour oracle: `record`, `replay`, `live` (spec, *Behaviour oracle*).
//!
//! - `record`  runs every scenario against the reference tmux 3.8a and writes
//!   `oracle/traces/<name>.json`.
//! - `replay`  runs the same inputs against `target/debug/vtmux` and diffs the
//!   observations against the committed traces.
//! - `live`    reference vs vtmux in memory; `live --self` reference vs
//!   reference (a determinism check).
//!
//! - `lint`    the scenario guards, no binary run: no pane started with a
//!   one-word command (`pane_cmd`), no observation that races the step
//!   before it (`sync_lint`). `cargo test -p xtask` runs them too.
//!
//! All but `lint` take `--only <glob>[,<glob>...]`; `*` and `?` match. `replay` and `live` take
//! `--upgrade-every <n>`: vtmux also upgrades onto itself after every nth
//! step, and every scenario must still match (live-upgrade spec, *Tests*).

mod normalize;
mod pane_cmd;
mod runner;
mod scenario;
mod sync_lint;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::thread;

use serde::{Deserialize, Serialize};
use similar::TextDiff;

use crate::ref_tmux;
use runner::Item;
use scenario::{Observation, Scenario, Step};

const TMUX_VERSION: &str = "3.8a";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn fail<T>(msg: impl Into<String>) -> Result<T> {
    Err(msg.into().into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Record,
    Replay,
    Live,
}

#[derive(Debug)]
struct Opts {
    mode: Mode,
    only: Option<String>,
    self_check: bool,
    upgrade_every: Option<usize>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Opts> {
    let mut args = args;
    let mode = match args.next().as_deref() {
        Some("record") => Mode::Record,
        Some("replay") => Mode::Replay,
        Some("live") => Mode::Live,
        _ => {
            return fail(
                "usage: cargo xtask oracle <record|replay|live [--self]> [--only <glob>[,<glob>...]] \
                 [--upgrade-every <n>]\n       cargo xtask oracle lint",
            );
        }
    };
    let mut opts = Opts {
        mode,
        only: None,
        self_check: false,
        upgrade_every: None,
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--only" => opts.only = Some(args.next().ok_or("--only needs a glob")?),
            "--self" if mode == Mode::Live => opts.self_check = true,
            "--upgrade-every" if mode != Mode::Record => {
                let n = args.next().ok_or("--upgrade-every needs a step count")?;
                match n.parse::<usize>() {
                    Ok(n @ 1..) => opts.upgrade_every = Some(n),
                    _ => return fail(format!("--upgrade-every: {n:?} is no step count")),
                }
            }
            _ => return fail(format!("unknown argument {a:?} for {mode:?}")),
        }
    }
    Ok(opts)
}

/// `*` and `?` glob match, of any of the comma-separated globs in `pat`.
fn glob(pat: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((b'*', rest)) => (0..=t.len()).any(|i| go(rest, &t[i..])),
            Some((b'?', rest)) => !t.is_empty() && go(rest, &t[1..]),
            Some((c, rest)) => t.first() == Some(c) && go(rest, &t[1..]),
        }
    }
    pat.split(',').any(|p| go(p.as_bytes(), text.as_bytes()))
}

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
        .to_path_buf()
}

pub fn run() -> ExitCode {
    match run_inner() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("oracle: {e}");
            ExitCode::from(2)
        }
    }
}

/// What a trace file holds: the inputs and what the reference answered.
#[derive(Debug, Serialize, Deserialize)]
struct Trace {
    tmux_version: String,
    /// `<HOST>` for traces recorded now: the recorder replaces its hostname with
    /// `<HOST>` in the observations (see `host_view`). Older traces may hold a name.
    recorded_host: String,
    name: String,
    inputs: Scenario,
    observations: Vec<Item>,
}

fn load_scenarios(root: &Path, only: Option<&str>) -> Result<Vec<Scenario>> {
    let dir = root.join("oracle/scenarios");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        let sc = scenario::load(&p)?;
        if only.is_none_or(|g| glob(g, &sc.name)) {
            out.push(sc);
        }
    }
    if out.is_empty() {
        return fail(match only {
            Some(g) => format!("no scenario matches {g:?}"),
            None => format!("no scenarios in {}", dir.display()),
        });
    }
    Ok(out)
}

/// The scenarios `--upgrade-every` inserts no upgrade into, each with why:
/// what they observe an upgrade changes by design (live-upgrade spec,
/// *Tests*).
const SKIP_FILE: &str = "oracle/upgrade-every-skip.toml";

fn upgrade_skips(root: &Path) -> Result<BTreeMap<String, String>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Skips {
        skip: BTreeMap<String, String>,
    }
    let path = root.join(SKIP_FILE);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let skips: Skips = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let all = load_scenarios(root, None)?;
    for name in skips.skip.keys() {
        if !all.iter().any(|sc| &sc.name == name) {
            return fail(format!("{SKIP_FILE}: no scenario {name:?}"));
        }
    }
    Ok(skips.skip)
}

/// Scenarios run at once: one per CPU up to 6 (what the pool always had),
/// and on a bigger host one per 6 CPUs, up to 16. A scenario mostly waits
/// (for quiet, for a pane program), but its settles take 150 ms without
/// output as "done", so the pool stays well under the host's CPUs.
fn pool_size(cpus: usize) -> usize {
    (cpus / 6).max(cpus.min(6)).clamp(1, 16)
}

/// How long each scenario took in the last run of a mode, to start the
/// longest first next time: in name order a long scenario near the end
/// (`status_msg_*`) runs on alone at the end of the run. A missing or
/// unreadable file only loses the order.
struct Durations {
    path: PathBuf,
    last: BTreeMap<String, f64>,
}

impl Durations {
    /// `mode` is the run's name in the summary (`replay --upgrade-every 3`).
    fn load(root: &Path, mode: &str) -> Self {
        let slug: String = mode
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = root
            .join("target/oracle-durations")
            .join(format!("{slug}.tsv"));
        let last = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (secs, name) = l.split_once('\t')?;
                Some((name.to_owned(), secs.parse().ok()?))
            })
            .collect();
        Self { path, last }
    }

    /// Indices of `scenarios`, the longest last time first; one with no
    /// time (new) counts as longest. Ties keep name order.
    fn order(&self, scenarios: &[Scenario]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..scenarios.len()).collect();
        let key = |i: &usize| {
            self.last
                .get(&scenarios[*i].name)
                .copied()
                .unwrap_or(f64::MAX)
        };
        order.sort_by(|a, b| key(b).total_cmp(&key(a)));
        order
    }

    /// Keep this run's times (merged over the last run's, so an `--only`
    /// run keeps the others). Written whole and renamed into place.
    fn save(mut self, scenarios: &[Scenario], took: &[f64]) {
        for (sc, secs) in scenarios.iter().zip(took) {
            self.last.insert(sc.name.clone(), *secs);
        }
        let mut text = String::new();
        for (name, secs) in &self.last {
            let _ = writeln!(text, "{secs:.2}\t{name}");
        }
        let tmp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        let _ = fs::create_dir_all(self.path.parent().unwrap_or(Path::new(".")))
            .and_then(|()| fs::write(&tmp, text))
            .and_then(|()| fs::rename(&tmp, &self.path));
    }
}

/// Run `f` over `scenarios` on the pool, in `order`, results (and seconds
/// taken) in input order.
fn parallel<T: Send>(
    scenarios: &[Scenario],
    order: Vec<usize>,
    f: impl Fn(&Scenario) -> T + Sync,
) -> Vec<(T, f64)> {
    let queue: Mutex<VecDeque<usize>> = Mutex::new(order.into());
    let results: Mutex<Vec<Option<(T, f64)>>> =
        Mutex::new(scenarios.iter().map(|_| None).collect());
    let workers = pool_size(thread::available_parallelism().map_or(2, usize::from));
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                // The guard must go before the scenario runs: a `while
                // let` keeps its scrutinee's temporaries (the guard) for
                // the whole body, which ran every scenario one at a time.
                loop {
                    let next = queue.lock().unwrap().pop_front();
                    let Some(i) = next else { break };
                    let start = std::time::Instant::now();
                    let r = f(&scenarios[i]);
                    results.lock().unwrap()[i] = Some((r, start.elapsed().as_secs_f64()));
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every scenario ran"))
        .collect()
}

/// `lint`: every scenario guard over every scenario; exit 1 on a finding.
fn lint(root: &Path) -> Result<ExitCode> {
    let mut found = pane_cmd::all_one_word_panes(root)?;
    found.extend(sync_lint::all_races(root)?);
    for f in &found {
        println!("{f}");
    }
    println!("oracle lint: {} finding(s)", found.len());
    Ok(if found.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// [`parallel`], longest first by the last run of `mode`, whose times it
/// then keeps; results without the times.
fn timed<T: Send>(
    root: &Path,
    mode: &str,
    scenarios: &[Scenario],
    f: impl Fn(&Scenario) -> T + Sync,
) -> (Vec<T>, Vec<f64>) {
    let durations = Durations::load(root, mode);
    let ran = parallel(scenarios, durations.order(scenarios), f);
    let (results, took): (Vec<T>, Vec<f64>) = ran.into_iter().unzip();
    durations.save(scenarios, &took);
    (results, took)
}

fn run_inner() -> Result<ExitCode> {
    let root = workspace_root();
    if std::env::args().nth(2).as_deref() == Some("lint") {
        return lint(&root);
    }
    let opts = parse_args(std::env::args().skip(2))?;
    let scenarios = load_scenarios(&root, opts.only.as_deref())?;
    let reference = runner::Opts::default();
    let vtmux = runner::Opts {
        vtmux: true,
        upgrade_every: opts.upgrade_every,
    };
    let skip = if opts.upgrade_every.is_some() {
        upgrade_skips(&root)?
    } else {
        BTreeMap::new()
    };
    // A scenario `SKIP_FILE` lists runs with no upgrade inserted.
    let vtmux_for = |sc: &Scenario| match skip.get(&sc.name) {
        Some(why) => (
            runner::Opts {
                upgrade_every: None,
                ..vtmux
            },
            Some(why.clone()),
        ),
        None => (vtmux, None),
    };
    let what = |base: &str| match opts.upgrade_every {
        Some(n) => format!("{base} --upgrade-every {n}"),
        None => base.to_string(),
    };
    match opts.mode {
        Mode::Record => record(&root, &scenarios),
        Mode::Replay => {
            let bin = crate::build_vtmux(&root)?;
            let mode = what("replay");
            let (results, took) = timed(&root, &mode, &scenarios, |sc| {
                let trace = read_trace(&root, sc)?;
                let (opts, why) = vtmux_for(sc);
                let got = runner::run(&bin, sc, opts)?;
                let (want, got) = host_view(&trace, &current_host(), got);
                let mut outcome = compare(&want, &got, false);
                outcome.no_upgrades = why;
                Ok::<_, String>(outcome)
            });
            Ok(report(&scenarios, results, &took, &mode))
        }
        Mode::Live => {
            let ref_bin = ref_tmux::reference_tmux()?;
            let other = if opts.self_check {
                ref_bin.clone()
            } else {
                crate::build_vtmux(&root)?
            };
            let mode = what(if opts.self_check {
                "live --self"
            } else {
                "live"
            });
            let (results, took) = timed(&root, &mode, &scenarios, |sc| {
                let want = runner::run(&ref_bin, sc, reference)?;
                let (other_opts, why) = if opts.self_check {
                    (reference, None)
                } else {
                    vtmux_for(sc)
                };
                let got = runner::run(&other, sc, other_opts)?;
                let mut outcome = compare(&want, &got, opts.self_check);
                outcome.no_upgrades = why;
                Ok::<_, String>(outcome)
            });
            Ok(report(&scenarios, results, &took, &mode))
        }
    }
}

/// What a new trace stores as `recorded_host`: never the recording machine's name.
const RECORDED_HOST: &str = "<HOST>";

/// The host name, as `hostname` prints it (`gethostname`, the node name
/// `uname` gives), read in process: a replay asks for every scenario.
fn current_host() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .trim()
        .to_string()
}

/// The trace's and vtmux's observations with hostnames made comparable.
/// Scenarios never depend on the hostname (titles are pinned), so on the
/// recording host nothing is touched. On another host the recorded name is
/// replaced by `<HOST>` in the trace, as a whole token only
/// (`normalize::replace_hosts`), and the local name likewise in vtmux's output,
/// but only for steps where the trace holds a `<HOST>`: a host called `server`
/// must not rewrite `no server running` on one side only.
fn host_view(trace: &Trace, host: &str, got: Vec<Item>) -> (Vec<Item>, Vec<Item>) {
    if trace.recorded_host == host {
        return (trace.observations.clone(), got);
    }
    let on = |o: &Observation, name: &str| map_text(o, &|t| normalize::replace_hosts(t, &[name]));
    let want: Vec<Item> = trace
        .observations
        .iter()
        .map(|it| Item {
            observation: on(&it.observation, &trace.recorded_host),
            ..it.clone()
        })
        .collect();
    let host_steps: BTreeSet<usize> = want
        .iter()
        .filter(|it| mentions_host(&it.observation))
        .map(|it| it.step)
        .collect();
    let got = got
        .into_iter()
        .map(|it| {
            if host_steps.contains(&it.step) {
                Item {
                    observation: on(&it.observation, host),
                    ..it
                }
            } else {
                it
            }
        })
        .collect();
    (want, got)
}

fn mentions_host(o: &Observation) -> bool {
    let found = std::cell::Cell::new(false);
    map_text(o, &|t| {
        found.set(found.get() || t.contains("<HOST>"));
        t.to_string()
    });
    found.get()
}

fn map_text(o: &Observation, f: &dyn Fn(&str) -> String) -> Observation {
    let all = |v: &[String]| v.iter().map(|t| f(t)).collect();
    match o {
        Observation::Cli {
            stdout,
            stderr,
            exit,
        } => Observation::Cli {
            stdout: f(stdout),
            stderr: f(stderr),
            exit: *exit,
        },
        Observation::Control {
            lines,
            stderr,
            exit,
        } => Observation::Control {
            lines: all(lines),
            stderr: f(stderr),
            exit: *exit,
        },
        Observation::Screen { rows, cursor } => Observation::Screen {
            rows: all(rows),
            cursor: *cursor,
        },
        Observation::Timeout { what } => Observation::Timeout { what: what.clone() },
    }
}

fn record(root: &Path, scenarios: &[Scenario]) -> Result<ExitCode> {
    let reference = ref_tmux::reference_tmux()?;
    let dir = root.join("oracle/traces");
    fs::create_dir_all(&dir)?;
    let (runs, _) = timed(root, "record", scenarios, |sc| {
        runner::run(&reference, sc, runner::Opts::default())
    });
    let mut bad = 0;
    for (sc, run) in scenarios.iter().zip(runs) {
        match run {
            Ok(observations) => {
                if let Some(it) = observations
                    .iter()
                    .find(|i| matches!(i.observation, Observation::Timeout { .. }))
                {
                    eprintln!(
                        "record {}: step {} timed out: {:?}",
                        sc.name, it.step, it.observation
                    );
                    bad += 1;
                    continue;
                }
                let host = current_host();
                // A screen showing the host name (the default status-right) has
                // padding that depends on the name's length, which no
                // normalisation can undo on another machine. Pin status-right.
                if let Some(it) = observations.iter().find(|i| {
                    matches!(i.observation, Observation::Screen { .. })
                        && !host.is_empty()
                        && serde_json::to_string(&i.observation)
                            .is_ok_and(|j| normalize::replace_hosts(&j, &[&host]) != j)
                }) {
                    eprintln!(
                        "record {}: step {} shows the host name; set status-right (or the status format) to something fixed",
                        sc.name, it.step
                    );
                    bad += 1;
                    continue;
                }
                let observations = observations
                    .into_iter()
                    .map(|it| Item {
                        observation: map_text(&it.observation, &|t| {
                            normalize::replace_hosts(t, &[&host])
                        }),
                        ..it
                    })
                    .collect();
                let trace = Trace {
                    tmux_version: TMUX_VERSION.into(),
                    recorded_host: RECORDED_HOST.into(),
                    name: sc.name.clone(),
                    inputs: sc.clone(),
                    observations,
                };
                let mut json = serde_json::to_string_pretty(&trace)?;
                json.push('\n');
                fs::write(dir.join(format!("{}.json", sc.name)), json)?;
                println!("recorded {}", sc.name);
            }
            Err(e) => {
                eprintln!("record {}: {e}", sc.name);
                bad += 1;
            }
        }
    }
    Ok(if bad == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn read_trace(root: &Path, sc: &Scenario) -> std::result::Result<Trace, String> {
    let path = root.join(format!("oracle/traces/{}.json", sc.name));
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("{}: {e} (run `cargo xtask oracle record`)", path.display()))?;
    let trace: Trace =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if trace.tmux_version != TMUX_VERSION {
        return Err(format!(
            "{}: recorded against tmux {}, expected {TMUX_VERSION}",
            path.display(),
            trace.tmux_version
        ));
    }
    if &trace.inputs != sc {
        return Err(format!(
            "{}: scenario changed since the trace was recorded; re-record",
            path.display()
        ));
    }
    Ok(trace)
}

// ------------------------------------------------------------------ compare

/// One step whose observation differs.
struct Mismatch {
    step: usize,
    diff: String,
}

struct Outcome {
    mismatches: Vec<Mismatch>,
    /// Steps judged against a divergence annotation, with their ids.
    diverged: Vec<String>,
    /// Run without the upgrades `--upgrade-every` inserts, and why.
    no_upgrades: Option<String>,
}

/// `items` with errno texts by errno, not by libc (`normalize::errno_tokens`).
fn errno_view(items: &[Item]) -> Vec<Item> {
    let f = |o: &Observation| map_text(o, &normalize::errno_tokens);
    items
        .iter()
        .map(|it| Item {
            observation: f(&it.observation),
            divergence: it.divergence.as_ref().map(|d| scenario::Divergence {
                expect: f(&d.expect),
                ..d.clone()
            }),
            ..it.clone()
        })
        .collect()
}

/// Diff `got` against `want`, matching observations by step (and by order
/// within a step), so a missing or timed-out observation never shifts later
/// diffs onto the wrong step. An item carrying a divergence annotation is
/// judged against its `expect`, never skipped, unless `ignore_divergence`
/// (reference vs reference, where the annotation does not apply).
fn compare(want: &[Item], got: &[Item], ignore_divergence: bool) -> Outcome {
    fn keyed(items: &[Item]) -> BTreeMap<(usize, usize), &Item> {
        let mut seen: BTreeMap<usize, usize> = BTreeMap::new();
        items
            .iter()
            .map(|it| {
                let n = seen.entry(it.step).or_insert(0);
                *n += 1;
                ((it.step, *n - 1), it)
            })
            .collect()
    }
    let (want, got) = (errno_view(want), errno_view(got));
    let (want, got) = (keyed(&want), keyed(&got));
    let keys: BTreeSet<_> = want.keys().chain(got.keys()).copied().collect();
    let mut out = Outcome {
        mismatches: Vec::new(),
        diverged: Vec::new(),
        no_upgrades: None,
    };
    for key in keys {
        let (w, g) = (want.get(&key), got.get(&key));
        let div = g
            .and_then(|g| g.divergence.as_ref())
            .filter(|_| !ignore_divergence);
        let expected = match (div, w) {
            (Some(d), _) => {
                out.diverged.push(d.id.clone());
                Some(&d.expect)
            }
            (None, w) => w.map(|w| &w.observation),
        };
        let actual = g.map(|g| &g.observation);
        if expected != actual {
            let mut left = expected.map_or_else(|| "<no observation>\n".into(), render);
            let mut right = actual.map_or_else(|| "<no observation>\n".into(), render);
            if let Some(d) = div {
                left = format!("(divergence {})\n{left}", d.id);
            }
            if left == right {
                right.push('\n');
            }
            let diff = TextDiff::from_lines(&left, &right)
                .unified_diff()
                .context_radius(3)
                .header("expected", "vtmux")
                .to_string();
            out.mismatches.push(Mismatch { step: key.0, diff });
        }
    }
    out
}

/// A readable, line-oriented form of an observation.
fn render(o: &Observation) -> String {
    let mut s = String::new();
    match o {
        Observation::Cli {
            stdout,
            stderr,
            exit,
        } => {
            let _ = writeln!(s, "cli exit={exit}");
            for l in stdout.lines() {
                let _ = writeln!(s, "out| {l}");
            }
            for l in stderr.lines() {
                let _ = writeln!(s, "err| {l}");
            }
        }
        Observation::Control {
            lines,
            stderr,
            exit,
        } => {
            let _ = writeln!(s, "control exit={exit}");
            for l in lines {
                let _ = writeln!(s, "ctl| {l}");
            }
            for l in stderr.lines() {
                let _ = writeln!(s, "err| {l}");
            }
        }
        Observation::Screen { rows, cursor } => {
            let _ = writeln!(s, "screen cursor={},{}", cursor[0], cursor[1]);
            for (y, r) in rows.iter().enumerate() {
                let _ = writeln!(s, "{y:>2}| {r}");
            }
        }
        Observation::Timeout { what } => {
            let _ = writeln!(s, "TIMEOUT {what}");
        }
    }
    s
}

fn report(
    scenarios: &[Scenario],
    results: Vec<std::result::Result<Outcome, String>>,
    took: &[f64],
    what: &str,
) -> ExitCode {
    let mut failed = 0;
    for ((sc, res), secs) in scenarios.iter().zip(results).zip(took) {
        match res {
            Ok(o) if o.mismatches.is_empty() => {
                let mut note = if o.diverged.is_empty() {
                    String::new()
                } else {
                    format!(" (divergence {})", o.diverged.join(", "))
                };
                if let Some(why) = &o.no_upgrades {
                    let _ = write!(note, " (no upgrades inserted, {SKIP_FILE}: {why})");
                }
                println!("ok    {} ({secs:.1}s){note}", sc.name);
            }
            Ok(o) => {
                failed += 1;
                println!("FAIL  {} ({secs:.1}s)", sc.name);
                for m in o.mismatches {
                    println!("  step {} ({}):", m.step, describe(&sc.steps, m.step));
                    for l in m.diff.lines() {
                        println!("    {l}");
                    }
                }
            }
            Err(e) => {
                failed += 1;
                println!("ERROR {} ({secs:.1}s): {e}", sc.name);
            }
        }
    }
    let upgrades = runner::UPGRADES.load(std::sync::atomic::Ordering::Relaxed);
    let deferred = runner::DEFERRED.load(std::sync::atomic::Ordering::Relaxed);
    let inserted = if what.contains("--upgrade-every") {
        format!("; {upgrades} upgrades inserted, {deferred} put off a step")
    } else {
        String::new()
    };
    println!(
        "{what}: {} scenarios, {failed} failed{inserted}",
        scenarios.len()
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn describe(steps: &[Step], i: usize) -> String {
    steps
        .get(i)
        .map_or_else(|| "?".into(), |s| format!("{s:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli(step: usize, out: &str) -> Item {
        Item {
            step,
            observation: Observation::Cli {
                stdout: out.into(),
                stderr: String::new(),
                exit: 0,
            },
            divergence: None,
        }
    }

    #[test]
    fn the_pool_grows_only_past_six_cpus_a_scenario() {
        let sizes: Vec<usize> = [0, 1, 4, 6, 12, 36, 48, 96, 400]
            .into_iter()
            .map(pool_size)
            .collect();
        assert_eq!(sizes, [1, 1, 4, 6, 6, 6, 8, 16, 16]);
    }

    #[test]
    fn the_longest_last_time_go_first_and_new_ones_before_them() {
        let dir =
            std::env::temp_dir().join(format!("vtmux-oracle-durations-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sc = |name: &str| Scenario {
            name: name.into(),
            size: [80, 24],
            steps: Vec::new(),
        };
        let all = [sc("a"), sc("b"), sc("c"), sc("d")];
        let none = Durations::load(&dir, "replay --upgrade-every 3");
        assert_eq!(none.order(&all), [0, 1, 2, 3], "no times: name order");
        // An `--only` run keeps the other scenarios' times.
        none.save(&all[..2], &[1.0, 5.0]);
        Durations::load(&dir, "replay --upgrade-every 3").save(&all[2..], &[3.0, 1.0]);
        let last = Durations::load(&dir, "replay --upgrade-every 3");
        assert_eq!(last.order(&all), [1, 2, 0, 3], "ties keep name order");
        let new = [sc("a"), sc("b"), sc("new")];
        assert_eq!(last.order(&new), [2, 1, 0]);
        // Each mode has its own times.
        assert_eq!(Durations::load(&dir, "replay").order(&all), [0, 1, 2, 3]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_every_takes_a_step_count_and_not_for_record() {
        let parse = |a: &[&str]| parse_args(a.iter().map(|s| (*s).to_string()));
        let opts = parse(&["replay", "--upgrade-every", "3"]).unwrap();
        assert_eq!(opts.upgrade_every, Some(3));
        assert_eq!(
            parse(&["live", "--upgrade-every", "1"])
                .unwrap()
                .upgrade_every,
            Some(1)
        );
        assert!(parse(&["replay", "--upgrade-every", "0"]).is_err());
        assert!(parse(&["replay", "--upgrade-every"]).is_err());
        assert!(parse(&["record", "--upgrade-every", "3"]).is_err());
    }

    /// Every scenario the skip list names exists, and each says why.
    #[test]
    fn the_upgrade_skip_list_names_scenarios_and_reasons() {
        let skips = upgrade_skips(&workspace_root()).unwrap();
        assert!(skips.values().all(|why| !why.trim().is_empty()));
    }

    #[test]
    fn globbing() {
        assert!(glob("control_*", "control_output"));
        assert!(glob("new_?as_kill", "new_has_kill"));
        assert!(!glob("control", "control_output"));
        assert!(glob("a,control_*", "control_output"));
        assert!(glob("control_*,b", "control_output") && glob("x,b", "b"));
        assert!(!glob("a,b", "ab"));
    }

    #[test]
    fn compare_reports_the_differing_step() {
        let want = [cli(0, "a\n"), cli(1, "b\n")];
        let got = [cli(0, "a\n"), cli(1, "c\n")];
        let o = compare(&want, &got, false);
        assert_eq!(o.mismatches.len(), 1);
        assert_eq!(o.mismatches[0].step, 1);
        assert!(o.mismatches[0].diff.contains("-out| b"));
        assert!(o.mismatches[0].diff.contains("+out| c"));
    }

    /// A trace's glibc errno text matches a musl vtmux's for the same errno.
    #[test]
    fn compare_matches_errno_texts_by_errno() {
        let want = [cli(0, "Input/output error: x\n")];
        assert!(
            compare(&want, &[cli(0, "I/O error: x\n")], false)
                .mismatches
                .is_empty()
        );
        assert_eq!(
            compare(&want, &[cli(0, "Is a directory: x\n")], false)
                .mismatches
                .len(),
            1
        );
    }

    #[test]
    fn divergence_is_judged_against_expect_not_skipped() {
        let want = [cli(0, "tmux\n")];
        let mut got = cli(0, "vtmux\n");
        got.divergence = Some(scenario::Divergence {
            id: "D-001".into(),
            expect: cli(0, "vtmux\n").observation,
        });
        let o = compare(&want, std::slice::from_ref(&got), false);
        assert!(o.mismatches.is_empty());
        assert_eq!(o.diverged, ["D-001"]);
        got.observation = cli(0, "other\n").observation;
        assert_eq!(compare(&want, &[got], false).mismatches.len(), 1);
    }

    #[test]
    fn missing_observation_is_a_mismatch() {
        assert_eq!(compare(&[cli(0, "a\n")], &[], false).mismatches.len(), 1);
    }

    #[test]
    fn live_self_ignores_divergence() {
        let want = [cli(0, "tmux\n")];
        let mut got = cli(0, "tmux\n");
        got.divergence = Some(scenario::Divergence {
            id: "D-001".into(),
            expect: cli(0, "vtmux\n").observation,
        });
        let got = [got];
        assert_eq!(compare(&want, &got, false).mismatches.len(), 1);
        let o = compare(&want, &got, true);
        assert!(o.mismatches.is_empty() && o.diverged.is_empty());
    }

    #[test]
    fn observations_are_keyed_by_step() {
        // Step 1 produced no observation (e.g. a timeout elsewhere): step 2's
        // comparison must still be against step 2.
        let want = [cli(0, "a\n"), cli(1, "b\n"), cli(2, "c\n")];
        let got = [cli(0, "a\n"), cli(2, "x\n")];
        let o = compare(&want, &got, false);
        let steps: Vec<_> = o.mismatches.iter().map(|m| m.step).collect();
        assert_eq!(steps, [1, 2]);
        assert!(o.mismatches[0].diff.contains("+<no observation>"));
        assert!(o.mismatches[1].diff.contains("-out| c"));
        assert!(o.mismatches[1].diff.contains("+out| x"));
    }

    fn trace(host: &str, out: &str) -> Trace {
        Trace {
            tmux_version: TMUX_VERSION.into(),
            recorded_host: host.into(),
            name: "t".into(),
            inputs: serde_json::from_str(r#"{"name":"t","size":[80,24],"steps":[]}"#).unwrap(),
            observations: vec![cli(0, out)],
        }
    }

    #[test]
    fn colliding_hostnames_replay_clean_on_another_host() {
        // Recorded on `linuxpc`; replayed on hosts whose names occur in output.
        let out = "no server running on x\nduplicate session: a\n%output %0 abc hello\ncat\n";
        for host in ["server", "session", "abc", "cat", "hello"] {
            let (want, got) = host_view(&trace("linuxpc", out), host, vec![cli(0, out)]);
            assert!(compare(&want, &got, false).mismatches.is_empty(), "{host}");
        }
    }

    #[test]
    fn a_host_in_the_trace_is_normalised_on_both_sides() {
        let (want, got) = host_view(
            &trace("linuxpc", "\"linuxpc\" and linuxpcx\n"),
            "other",
            vec![cli(0, "\"other\" and linuxpcx\n")],
        );
        assert!(compare(&want, &got, false).mismatches.is_empty());
    }

    #[test]
    fn a_placeholder_trace_replays_on_any_host() {
        // A trace recorded now: the recorder put `<HOST>` where its name was.
        for host in ["linuxpc", "server", "x"] {
            let (want, got) = host_view(
                &trace(RECORDED_HOST, "on <HOST> now\n"),
                host,
                vec![cli(0, &format!("on {host} now\n"))],
            );
            assert!(compare(&want, &got, false).mismatches.is_empty(), "{host}");
        }
    }

    #[test]
    fn same_host_is_left_alone() {
        let (want, got) = host_view(
            &trace("server", "no server\n"),
            "server",
            vec![cli(0, "no sorver\n")],
        );
        assert_eq!(compare(&want, &got, false).mismatches.len(), 1);
    }
}
