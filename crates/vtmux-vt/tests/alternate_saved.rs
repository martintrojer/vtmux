//! The primary screen under the alternate one (tmux's `saved_grid`) is
//! read in place: nothing that happens under the alternate screen shows
//! in `capture-pane -a` or moves the primary's OSC 133 marks.

use vtmux_vt::{CaptureOpts, PaneTerm, capture, capture_alternate};

fn opts() -> [CaptureOpts; 5] {
    let d = CaptureOpts::default();
    [
        d,
        CaptureOpts {
            escapes: true,
            keep_spaces: true,
            ..d
        },
        CaptureOpts {
            escapes: true,
            join: true,
            ..d
        },
        CaptureOpts {
            used_only: true,
            ..d
        },
        CaptureOpts {
            flags: true,
            hyperlinks: false,
            ..d
        },
    ]
}

fn saved(t: &PaneTerm) -> Vec<String> {
    opts()
        .iter()
        .map(|&o| String::from_utf8(capture_alternate(t, o).expect("alternate screen")).unwrap())
        .collect()
}

fn filled(cols: u16, rows: u16, limit: usize) -> PaneTerm {
    let mut t = PaneTerm::new(cols, rows, limit);
    for i in 0..400 {
        if i % 3 == 0 {
            t.feed(b"\x1b]133;A\x07");
        }
        if i % 7 == 0 {
            t.feed(b"\x1b]133;C\x07");
        }
        t.feed(
            format!(
                "\x1b[3{}m{i:04} \u{4f60}e\u{301} \x1b]8;;http://x/{i}\x07link\x1b]8;;\x07\t{}\x1b[m\r\n",
                i % 8,
                "wrap ".repeat(i % 30)
            )
            .as_bytes(),
        );
    }
    t.feed(b"abc       \x1b[4G\x1b[K\r\n\x1b[44m\x1b[Kend");
    t
}

type Op = (&'static str, fn(&mut PaneTerm));
const OPS: [Op; 11] = [
    ("narrow", |t| {
        t.resize(17, 9);
    }),
    ("wide", |t| {
        t.resize(133, 40);
    }),
    ("tiny", |t| {
        t.resize(1, 1);
    }),
    ("print", |t| t.feed(&b"\x1b[41mALT\r\n".repeat(200))),
    ("ed3", |t| t.feed(b"\x1b[3J")),
    ("ed2", |t| t.feed(b"\x1b[2J\x1b[H\x1b[22J")),
    ("ris", |t| t.feed(b"\x1bcafter")),
    ("limit", |t| t.set_history_limit(50)),
    ("budget", |t| t.set_history_budget(1)),
    ("again", |t| t.feed(b"\x1b[?1049h\x1b[?47h\x1b[?1047h")),
    ("clear", PaneTerm::clear_history),
];

/// tmux's history row a mark is in counts from the newest: what a trim of
/// the oldest rows leaves of `before`.
fn trimmed(before: &[(usize, vtmux_vt::Osc133)], n: usize) -> Vec<(usize, vtmux_vt::Osc133)> {
    before
        .iter()
        .filter_map(|&(y, m)| Some((y.checked_sub(n)?, m)))
        .collect()
}

#[test]
fn nothing_under_the_alternate_screen_changes_the_saved_one() {
    for limit in [0, 100, 10_000] {
        for enter in ["\x1b[?1049h", "\x1b[?1047h", "\x1b[?47h"] {
            for (a, first) in OPS {
                for (b, second) in OPS {
                    let mut t = filled(40, 12, limit);
                    let marks = t.osc133_lines();
                    let hsize = t.history_size();
                    // The pane's width clips `-a`: compared at the entry width.
                    let shown: Vec<String> = opts()[..4]
                        .iter()
                        .map(|&o| String::from_utf8(capture(&t, o)).unwrap())
                        .collect();
                    t.feed(enter.as_bytes());
                    let want = saved(&t);
                    assert_eq!(want[..4], shown);
                    let ctx = format!("{limit} {enter:?} {a} {b}");
                    for (_, op) in [(a, first), (b, second)] {
                        op(&mut t);
                        assert_eq!(
                            t.osc133_lines(),
                            trimmed(&marks, hsize - t.history_size()),
                            "{ctx}"
                        );
                        let state = t.export_state().unwrap();
                        let copy = PaneTerm::import_state(&state).unwrap();
                        assert_eq!(copy.osc133_lines(), t.osc133_lines(), "{ctx}");
                        assert_eq!(saved(&copy), saved(&t), "{ctx}");
                    }
                    t.resize(40, 12);
                    assert_eq!(saved(&t), want, "{ctx}");
                    t.feed(b"\x1b[?1049l");
                    assert!(capture_alternate(&t, CaptureOpts::default()).is_none());
                }
            }
        }
    }
}

/// A writer from before Ghostty patch 0028 reflowed its primary screen
/// under the alternate one: its own copy of it is the one to show.
#[test]
fn an_imported_copy_is_the_saved_screen() {
    let mut t = filled(40, 12, 100);
    t.feed(b"\x1b[?1049h");
    let mut state = t.export_state().unwrap();
    let rows = state.pane.saved.as_mut().unwrap();
    rows[0].cells[0].text = "Z".into();
    rows.truncate(3);
    state.pane.frozen_marks.truncate(1);
    let mut b = PaneTerm::import_state(&state).unwrap();
    let text = saved(&b)[0].clone();
    assert!(text.starts_with('Z'), "{text}");
    assert_eq!(text.lines().count(), 3);
    assert_eq!(b.osc133_lines(), state.pane.frozen_marks);
    // The next alternate screen's is the primary's again.
    b.feed(b"\x1b[?1049l\x1b[?1049h");
    assert_eq!(saved(&b)[0].lines().count(), 12);
    assert!(b.osc133_lines().len() > 1);
}

/// Imported `frozen_marks` still trim on ED3, `clear-history`, history
/// limit reductions, and history budget reductions while on the alternate
/// screen.
#[test]
fn imported_frozen_marks_trim_under_alternate_screen() {
    let ops: [Op; 4] = [
        ("ed3", |t| t.feed(b"\x1b[3J")),
        ("clear", PaneTerm::clear_history),
        ("limit", |t| t.set_history_limit(20)),
        ("budget", |t| t.set_history_budget(1)),
    ];
    for (name, op) in ops {
        let mut t = PaneTerm::new(80, 12, 10_000);
        for i in 0..2500 {
            if i % 5 == 0 {
                t.feed(b"\x1b]133;A\x07");
            }
            t.feed(format!("line {i:04}\r\n").as_bytes());
        }
        t.feed(b"\x1b[?1049h");
        let state = t.export_state().unwrap();
        let mut imported = PaneTerm::import_state(&state).unwrap();
        let marks = imported.osc133_lines();
        let hsize = imported.history_size();
        assert!(hsize > 1000, "{name}: hsize={hsize}");
        assert!(!marks.is_empty(), "{name}");
        op(&mut imported);
        let dropped = hsize - imported.history_size();
        assert!(
            dropped > 0,
            "{name}: hsize={hsize} -> {}",
            imported.history_size()
        );
        assert_eq!(imported.osc133_lines(), trimmed(&marks, dropped), "{name}");
    }
}
