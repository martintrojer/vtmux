//! Owned, renderable copy of a pane's visible grid.

use libghostty_vt::render::{Dirty, RenderState, RowIterator};
use libghostty_vt::screen::{CellContentTag, CellWide, GridRef};
use libghostty_vt::style::{self, StyleColor};
use libghostty_vt::terminal::{Point, PointCoordinate};

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::capture::{CellBits, RowStyles, cluster};
use crate::link::Link;
use crate::term::PaneTerm;
use crate::text::CellText;

/// A colour as the grid stores it. Palette indices are unresolved so the
/// compositor can encode them for each client's terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Default,
    /// Palette index 0-255; 0-15 as `30-37`/`90-97` set them.
    Palette(u8),
    /// Palette index 0-15 set in its 256-colour form (`38;5;N`): tmux keeps
    /// `COLOUR_FLAG_256` on it (input.c `input_csi_dispatch_sgr_256_do`),
    /// so `capture-pane -e` writes it back as `38;5;N` and an 8- or
    /// 16-colour terminal maps it through `colour_256to16` (tty.c
    /// `tty_check_fg`) rather than as an aixterm colour.
    Palette256(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    /// The palette index, whichever form set it.
    #[must_use]
    pub fn palette_index(self) -> Option<u8> {
        match self {
            Self::Palette(n) | Self::Palette256(n) => Some(n),
            _ => None,
        }
    }

    /// `self` with a low-16 palette index in its 256-colour form when
    /// `long` (Ghostty's `fg_palette_256`/`bg_palette_256`).
    #[must_use]
    pub fn in_form(self, long: bool) -> Self {
        match self {
            Self::Palette(n) if long && n < 16 => Self::Palette256(n),
            other => other,
        }
    }
}

/// Underline shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Cell attributes.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per SGR attribute, mirroring the grid"
)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Color,
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: Underline,
}

/// One grid cell.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// Grapheme cluster; empty for a blank cell.
    pub text: CellText,
    /// Columns covered: 1, 2 for a wide character, 0 for the spacer after one
    /// (do not draw it).
    pub width: u8,
    pub style: Style,
    /// Printed under DEC Special Graphics (tmux's `GRID_ATTR_CHARSET`).
    /// Ghostty keeps no charset per cell; [`PaneTerm`] carries it in the
    /// cell's DECSCA protection bit (see `term.rs`).
    pub acs: bool,
    /// The OSC 8 hyperlink the cell is in (tmux's `gc->link`), as the
    /// outer terminal is given it.
    pub link: Option<Arc<Link>>,
    /// A TAB cell (tmux's `GRID_FLAG_TAB`), only in a [`crate::Row`]: the
    /// text is the `width` spaces the tab covers and the cells after it
    /// are width 0. [`Snapshot`] cells never have it (a tab draws as the
    /// blanks it covers).
    pub tab: bool,
}

impl Cell {
    /// A cell of the grid nothing wrote: no text, one column, no style.
    /// ([`Cell::default`] is no column wide.)
    pub const BLANK: Self = Self {
        text: CellText::new(),
        width: 1,
        style: Style {
            fg: Color::Default,
            bg: Color::Default,
            underline_color: Color::Default,
            bold: false,
            faint: false,
            italic: false,
            blink: false,
            inverse: false,
            invisible: false,
            strikethrough: false,
            overline: false,
            underline: Underline::None,
        },
        acs: false,
        link: None,
        tab: false,
    };

    /// Whether the cell is [`Self::BLANK`]. Asked of every cell of a
    /// row's blank end, so it is not a comparison with one.
    #[must_use]
    #[inline]
    pub fn is_blank(&self) -> bool {
        self.text.is_empty()
            && self.width == 1
            && self.style == Style::default()
            && !self.acs
            && self.link.is_none()
            && !self.tab
    }

    /// The text as tmux's grid holds it: a character printed under DEC
    /// Special Graphics is the ASCII one the program sent (tmux maps it
    /// only when drawing, `tty_acs_get`), where Ghostty stores the glyph.
    #[must_use]
    pub fn data(&self) -> std::borrow::Cow<'_, str> {
        if self.acs {
            self.text
                .chars()
                .map(crate::capture::dec_special_source)
                .collect::<String>()
                .into()
        } else {
            self.text.as_str().into()
        }
    }
}

/// `clone_from` reuses the text's buffer (a derived one allocates a new
/// `String`): frames copy whole screens of cells.
impl Clone for Cell {
    fn clone(&self) -> Self {
        Self {
            text: self.text.clone(),
            width: self.width,
            style: self.style,
            acs: self.acs,
            link: self.link.clone(),
            tab: self.tab,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.text.clone_from(&source.text);
        self.width = source.width;
        self.style = source.style;
        self.acs = source.acs;
        self.link.clone_from(&source.link);
        self.tab = source.tab;
    }
}

/// The visible grid at one moment, row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub cols: u16,
    pub rows: u16,
    /// `cols * rows` cells.
    pub cells: Vec<Cell>,
    /// Per row: the line soft-wrapped onto the next (tmux's
    /// `GRID_LINE_WRAPPED`). Empty for a composed client screen.
    pub wrapped: Vec<bool>,
    /// Cursor cell in grid terms (x never exceeds `cols - 1`), `None` when it
    /// is outside the viewport.
    pub cursor: Option<(u16, u16)>,
    pub cursor_visible: bool,
}

impl Snapshot {
    /// The cell at column `x`, row `y`.
    #[must_use]
    pub fn cell(&self, x: u16, y: u16) -> Option<&Cell> {
        if x >= self.cols || y >= self.rows {
            return None;
        }
        self.cells
            .get(usize::from(y) * usize::from(self.cols) + usize::from(x))
    }
}

impl From<StyleColor> for Color {
    fn from(c: StyleColor) -> Self {
        match c {
            StyleColor::None => Self::Default,
            StyleColor::Palette(i) => Self::Palette(i.0),
            StyleColor::Rgb(rgb) => Self::Rgb(rgb.r, rgb.g, rgb.b),
        }
    }
}

impl From<style::Underline> for Underline {
    fn from(u: style::Underline) -> Self {
        match u {
            style::Underline::Single => Self::Single,
            style::Underline::Double => Self::Double,
            style::Underline::Curly => Self::Curly,
            style::Underline::Dotted => Self::Dotted,
            style::Underline::Dashed => Self::Dashed,
            _ => Self::None,
        }
    }
}

impl From<style::Style> for Style {
    fn from(s: style::Style) -> Self {
        Self {
            fg: Color::from(s.fg_color).in_form(s.fg_palette_256),
            bg: Color::from(s.bg_color).in_form(s.bg_palette_256),
            underline_color: s.underline_color.into(),
            bold: s.bold,
            faint: s.faint,
            italic: s.italic,
            blink: s.blink,
            inverse: s.inverse,
            invisible: s.invisible,
            strikethrough: s.strikethrough,
            overline: s.overline,
            underline: s.underline.into(),
        }
    }
}

/// Copy the visible grid out of `term` ([`PaneTerm::screen`]).
///
/// # Panics
/// Only if libghostty fails to allocate.
#[must_use]
pub fn snapshot(term: &PaneTerm) -> Snapshot {
    term.screen().snapshot().clone()
}

/// A pane's visible grid kept up to date between frames: a persistent
/// Ghostty render state re-reads only the rows Ghostty marked dirty, so a
/// key's echo costs one row, not the whole screen. Each row carries the
/// [`ScreenView::stamp`] of the update that last changed it, which lets
/// the compositor skip rows that did not change.
///
/// Ghostty's dirty flags have one consumer, so a pane has one view
/// ([`PaneTerm::screen`]); a fresh one reads every row.
pub struct ScreenView {
    state: Option<(RenderState<'static>, RowIterator<'static>)>,
    /// Shared with the frames that show it: an update copies it only while
    /// a frame still holds the previous one.
    snap: Rc<Snapshot>,
    /// Per row: the stamp of the update that last changed it.
    rows: Vec<u64>,
    /// Per row: how many columns to its last cell that is not blank; the
    /// cells after it are [`Cell::BLANK`], and stay unread and unwritten
    /// while the terminal's are.
    used: Vec<usize>,
    /// How many times [`Self::update`] read the terminal.
    #[cfg(test)]
    reads: u32,
}

/// Row stamps are unique across every view, so a row of a pane's new
/// terminal (`respawn-pane`) never looks like an old one.
static STAMP: AtomicU64 = AtomicU64::new(1);

/// A row stamp no view has used.
pub(crate) fn fresh_stamp() -> u64 {
    STAMP.fetch_add(1, Ordering::Relaxed)
}

impl std::fmt::Debug for ScreenView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenView").finish_non_exhaustive()
    }
}

impl Default for ScreenView {
    fn default() -> Self {
        Self {
            state: None,
            snap: Rc::new(Snapshot {
                cols: 0,
                rows: 0,
                cells: Vec::new(),
                wrapped: Vec::new(),
                cursor: None,
                cursor_visible: true,
            }),
            rows: Vec::new(),
            used: Vec::new(),
            #[cfg(test)]
            reads: 0,
        }
    }
}

impl ScreenView {
    /// The grid as of the last [`Self::update`].
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    /// The grid as of the last [`Self::update`], shared.
    #[must_use]
    pub fn shared(&self) -> Rc<Snapshot> {
        Rc::clone(&self.snap)
    }

    /// Whether the view has read the terminal (holds a render state).
    #[must_use]
    pub(crate) fn is_live(&self) -> bool {
        self.state.is_some()
    }

    /// Per row, the stamp of the update that last changed it; a row whose
    /// stamp is unchanged since an earlier look holds the same cells.
    #[must_use]
    pub fn row_stamps(&self) -> &[u64] {
        &self.rows
    }

    /// Bring the grid up to date with `term`, reading only dirty rows.
    /// Returns whether any cell, the cursor or the size changed.
    ///
    /// # Panics
    /// Only if libghostty fails to allocate.
    pub(crate) fn update(&mut self, term: &PaneTerm) -> bool {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        let stamp = STAMP.fetch_add(1, Ordering::Relaxed);
        let (state, rows) = self.state.get_or_insert_with(|| {
            (
                RenderState::new().expect("render state"),
                RowIterator::new().expect("row iterator"),
            )
        });
        let snap = state.update(&term.term).expect("render update");
        let cols = snap.cols().unwrap_or(0);
        let nrows = snap.rows().unwrap_or(0);
        let resized = (cols, nrows) != (self.snap.cols, self.snap.rows);
        let dirty = snap.dirty().unwrap_or(Dirty::Full);
        if dirty == Dirty::Clean && !resized {
            // Nothing to read; the cursor still may have moved.
            return update_cursor(&mut self.snap, &snap);
        }
        let full = resized || dirty == Dirty::Full;
        let mut changed = resized;
        let view = Rc::make_mut(&mut self.snap);
        if resized {
            let n = usize::from(cols) * usize::from(nrows);
            view.cells.clear();
            view.cells.resize(n, Cell::BLANK);
            view.wrapped = vec![false; usize::from(nrows)];
            self.used = vec![0; usize::from(nrows)];
            self.rows = vec![stamp; usize::from(nrows)];
            view.cols = cols;
            view.rows = nrows;
        }
        let width = usize::from(cols);
        let mut raw = Vec::new();
        let mut row_iter = rows.update(&snap).expect("row iteration");
        let mut y = 0;
        while let Some(row) = row_iter.next() {
            if y >= usize::from(nrows) {
                break;
            }
            if full || row.dirty().unwrap_or(true) {
                let _ = row.set_dirty(false);
                let (wrapped, styled) = row.raw_row().map_or((false, true), |r| {
                    (
                        r.is_wrapped().unwrap_or(false),
                        r.is_styled().unwrap_or(true),
                    )
                });
                let mut row_changed = view.wrapped[y] != wrapped;
                view.wrapped[y] = wrapped;
                // The render state only says which rows to read: their
                // cells come in one call from the grid it was just taken
                // from.
                let at = Point::Viewport(PointCoordinate {
                    x: 0,
                    y: u32::try_from(y).unwrap_or(u32::MAX),
                });
                let row_ref = term.term.grid_ref(at).expect("a row of the viewport");
                row_ref.row_cells(&mut raw).expect("the row's cells");
                row_changed |= read_row(
                    &row_ref,
                    &raw,
                    RowStyles::new(styled),
                    &mut view.cells[y * width..(y + 1) * width],
                    &mut self.used[y],
                    |gr| term.drawn_link(gr),
                );
                if row_changed {
                    self.rows[y] = stamp;
                    changed = true;
                }
            }
            y += 1;
        }
        let _ = snap.set_dirty(Dirty::Clean);
        update_cursor(&mut self.snap, &snap) || changed
    }
}

/// Take the cursor from Ghostty's render state; whether it moved.
fn update_cursor(view: &mut Rc<Snapshot>, snap: &libghostty_vt::render::Snapshot<'_, '_>) -> bool {
    let cursor = snap.cursor_viewport().ok().flatten().map(|c| (c.x, c.y));
    let cursor_visible = snap.cursor_visible().unwrap_or(true);
    if (cursor, cursor_visible) == (view.cursor, view.cursor_visible) {
        return false;
    }
    let view = Rc::make_mut(view);
    view.cursor = cursor;
    view.cursor_visible = cursor_visible;
    true
}

/// Read the row at `row_ref`, whose cells are `raw`, into `line`; whether
/// it changed. `used` is the row's [`ScreenView::used`], brought up to
/// date. `link_at` reads the link of a cell that has one.
fn read_row(
    row_ref: &GridRef<'_>,
    raw: &[libghostty_vt::screen::Cell],
    mut styles: RowStyles,
    line: &mut [Cell],
    used: &mut usize,
    link_at: impl Fn(&GridRef<'_>) -> Option<Arc<Link>>,
) -> bool {
    let raw = &raw[..raw.len().min(line.len())];
    let now = raw
        .iter()
        .rposition(|&c| !CellBits::from(c).is_blank())
        .map_or(0, |x| x + 1);
    let was = std::mem::replace(used, now);
    let mut changed = false;
    for (x, (slot, &cell)) in line.iter_mut().zip(&raw[..now]).enumerate() {
        let cell = CellBits::from(cell);
        changed |= if cell.is_blank() {
            blank(slot)
        } else {
            let gr = || row_ref.with_x(u16::try_from(x).unwrap_or(u16::MAX));
            read_cell(cell, gr, &mut styles, slot, &link_at)
        };
    }
    // What the row held past its end now.
    for slot in line.iter_mut().take(was).skip(now) {
        changed |= blank(slot);
    }
    changed
}

/// Make `slot` [`Cell::BLANK`]; whether it was not.
fn blank(slot: &mut Cell) -> bool {
    let changed = !slot.is_blank();
    if changed {
        *slot = Cell::BLANK;
    }
    changed
}

/// Read `cell`, which is at `gr`, into `slot`; whether it changed. Most
/// cells are read from their bits alone, and never ask for `gr`.
fn read_cell<'t>(
    cell: CellBits,
    gr: impl Fn() -> GridRef<'t>,
    styles: &mut RowStyles,
    slot: &mut Cell,
    link_at: impl Fn(&GridRef<'_>) -> Option<Arc<Link>>,
) -> bool {
    let read = Cell {
        text: match cell.content_tag() {
            CellContentTag::Codepoint => cell.character(),
            CellContentTag::CodepointGrapheme => cluster(&gr()).into_iter().collect(),
            CellContentTag::BgColorPalette | CellContentTag::BgColorRgb => CellText::new(),
        },
        width: match cell.wide() {
            CellWide::Wide => 2,
            CellWide::SpacerTail => 0,
            CellWide::Narrow | CellWide::SpacerHead => 1,
        },
        style: styles.of(cell, &gr),
        acs: cell.is_protected(),
        link: cell.has_hyperlink().then(|| link_at(&gr())).flatten(),
        tab: false,
    };
    let changed = *slot != read;
    if changed {
        *slot = read;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unstyled cell skips Ghostty's style lookup ([`RowStyles`]): it
    /// reads as the default style, a styled one beside it does not.
    #[test]
    fn unstyled_cells_read_as_the_default_style() {
        let mut t = PaneTerm::new(10, 2, 100);
        t.feed(b"\x1b[1;31ma\x1b[0mb\x1b[4mc\x1b[24md");
        let s = snapshot(&t);
        let a = &s.cell(0, 0).unwrap().style;
        assert!(a.bold);
        assert_eq!(a.fg, Color::Palette(1));
        assert_eq!(s.cell(1, 0).unwrap().style, Style::default());
        assert_ne!(s.cell(2, 0).unwrap().style, Style::default());
        assert_eq!(s.cell(3, 0).unwrap().style, Style::default());
        assert_eq!(s.cell(5, 1).unwrap().style, Style::default());
    }

    #[test]
    fn snapshot_reads_text_style_and_cursor() {
        let mut t = PaneTerm::new(10, 3, 100);
        t.feed(b"a\x1b[1;38;5;196mb\x1b[0m\xe4\xb8\x96\x1b[41m\x1b[K");
        let s = snapshot(&t);
        assert_eq!((s.cols, s.rows, s.cells.len()), (10, 3, 30));
        assert_eq!(s.cell(0, 0).unwrap().text, "a");
        let b = s.cell(1, 0).unwrap();
        assert_eq!(b.text, "b");
        assert!(b.style.bold);
        assert_eq!(b.style.fg, Color::Palette(196));
        let wide = s.cell(2, 0).unwrap();
        assert_eq!((wide.text.as_str(), wide.width), ("世", 2));
        assert_eq!(s.cell(3, 0).unwrap().width, 0);
        let erased = s.cell(9, 0).unwrap();
        assert_eq!(erased.text, "");
        assert_eq!(erased.style.bg, Color::Palette(1));
        assert_eq!(s.cursor, Some((4, 0)));
        assert!(s.cursor_visible);
    }

    /// tmux marks cells printed under `ESC ( 0` (input.c `input_print`) and
    /// inside OSC 8; both reach the snapshot, as does the soft-wrap flag.
    #[test]
    fn snapshot_reads_charset_link_and_wrap() {
        let mut t = PaneTerm::new(4, 3, 100);
        t.feed(b"\x1b(0 x\x1b(B \x1b]8;;http://x\x07 \x1b]8;;\x07\r\nabcde");
        let s = snapshot(&t);
        let flags: Vec<_> = (0..4)
            .map(|x| {
                let c = s.cell(x, 0).unwrap();
                (c.acs, c.link.is_some())
            })
            .collect();
        assert_eq!(
            flags,
            [(true, false), (true, false), (false, false), (false, true)]
        );
        assert_eq!(s.cell(1, 0).unwrap().text, "│");
        assert_eq!(s.wrapped, [false, true, false]);
    }

    /// The grid of `term` read cell by cell through Ghostty's own getters
    /// (its render state's cell iterator), as an independent reader for
    /// [`ScreenView::update`]'s bulk one. Links are compared apart
    /// ([`by_uri`]): each reader numbers its own.
    fn read_by_getters(term: &PaneTerm) -> Snapshot {
        use libghostty_vt::render::CellIterator;
        let mut state = RenderState::new().unwrap();
        let (mut rows, mut cells) = (RowIterator::new().unwrap(), CellIterator::new().unwrap());
        let snap = state.update(&term.term).unwrap();
        let mut out = Snapshot {
            cols: snap.cols().unwrap(),
            rows: snap.rows().unwrap(),
            cells: Vec::new(),
            wrapped: Vec::new(),
            cursor: snap.cursor_viewport().unwrap().map(|c| (c.x, c.y)),
            cursor_visible: snap.cursor_visible().unwrap(),
        };
        let mut row_iter = rows.update(&snap).unwrap();
        while let Some(row) = row_iter.next() {
            let y = out.wrapped.len();
            out.wrapped
                .push(row.raw_row().unwrap().is_wrapped().unwrap());
            let mut cell_iter = cells.update(row).unwrap();
            let mut x = 0;
            while let Some(cell) = cell_iter.next() {
                let raw = cell.raw_cell().unwrap();
                let mut style = Style::from(cell.style().unwrap());
                match raw.content_tag().unwrap() {
                    CellContentTag::BgColorPalette => {
                        style.bg = Color::Palette(raw.bg_color_palette().unwrap().0)
                            .in_form(raw.bg_color_palette_256().unwrap());
                    }
                    CellContentTag::BgColorRgb => {
                        let c = raw.bg_color_rgb().unwrap();
                        style.bg = Color::Rgb(c.r, c.g, c.b);
                    }
                    _ => {}
                }
                let mut text = String::new();
                cell.graphemes_utf8(&mut text).unwrap();
                let linked = raw.has_hyperlink().unwrap();
                out.cells.push(Cell {
                    text: text.into(),
                    width: match raw.wide().unwrap() {
                        CellWide::Wide => 2,
                        CellWide::SpacerTail => 0,
                        _ => 1,
                    },
                    style,
                    acs: raw.is_protected().unwrap(),
                    link: linked
                        .then(|| {
                            let at = Point::Viewport(PointCoordinate {
                                x,
                                y: u32::try_from(y).unwrap(),
                            });
                            term.drawn_link(&term.term.grid_ref(at).unwrap())
                        })
                        .flatten(),
                    tab: false,
                });
                x += 1;
            }
        }
        out
    }

    /// Every kind of row reads as Ghostty's getters have it, both into a
    /// fresh view and into one that held each other kind: blank, sparse,
    /// full, styled, erased with a palette, 256-colour and RGB background,
    /// wide (a spacer at the end too), clusters longer than a cell stores
    /// in place, line drawing, tabs, links, wrapped, OSC 133 marks. The
    /// cells past what a row is said to use are blank.
    #[test]
    fn bulk_read_matches_the_getters() {
        const COLS: u16 = 24;
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        let rows: Vec<String> = [
            "",
            "abc",
            "   spaced   ",
            "0123456789abcdefghijklmn",
            "\x1b[1;3;4;31;44ma\x1b[mb\x1b[7;9;53;58;5;9mc d\x1b[m   ",
            "\x1b[31mred\x1b[32mgreen\x1b[31mred\x1b[38;5;1mlong\x1b[38;2;1;2;3mrgb\x1b[m",
            "x\x1b[41m\x1b[K",
            "x\x1b[48;5;1m\x1b[K",
            "x\x1b[48;5;200m\x1b[K",
            "x\x1b[48;2;9;8;7m\x1b[K",
            "\x1b[42m\x1b[5X\x1b[m\x1b[10Cy",
            "\x1b[44m \x1b[m \x1b[45m   \x1b[m",
            "\u{4e16}\u{754c}a\u{1f600}",
            "0123456789abcdefghijklm\u{4e16}",
            "e\u{301}o\u{308}\u{323} n",
            "\x1b(0lqqk\x1b(B lqqk \x1b(0x \x1b(B",
            "a\tb\t",
            "\t",
            "\x1b]8;;http://a/\x07link \x1b]8;id=1;http://b/\x07b\x1b]8;;\x07 \x1b[4mu\x1b[m",
            "\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07",
            "0123456789abcdefghijklmnopqrstuvwxyz",
            "blank inside\x1b[8D\x1b[4X",
            "gone\x1b[2K",
        ]
        .into_iter()
        .map(String::from)
        .chain([format!("{family} {family}")])
        .collect();
        // Rows of their own, each scrolled in from below, so that every
        // row of the kept view holds one kind after another.
        let height = 7;
        let mut t = PaneTerm::new(COLS, height, 100);
        let check = |t: &PaneTerm, what: &str| {
            // The kept view first: any other read takes the dirty flags.
            let kept = by_uri(&snapshot(t));
            let want = by_uri(&read_by_getters(t));
            assert_eq!(kept, want, "kept, {what}");
            let mut fresh = ScreenView::default();
            // A render state of its own reads every row.
            fresh.update(t);
            assert_eq!(by_uri(fresh.snapshot()), want, "fresh, {what}");
            for view in [&*t.screen(), &fresh] {
                for (y, &used) in view.used.iter().enumerate() {
                    let row = &view.snapshot().cells[y * usize::from(COLS)..][..usize::from(COLS)];
                    assert!(row[used..].iter().all(Cell::is_blank), "row {y}, {what}");
                }
            }
        };
        for (i, a) in rows.iter().enumerate() {
            t.feed(format!("{a}\r\n").as_bytes());
            check(&t, &format!("scrolled in {i}"));
        }
        // Each kind written over each other on one row.
        for (i, a) in rows.iter().enumerate() {
            for (j, b) in rows.iter().enumerate() {
                t.feed(format!("\x1b[2J\x1b[H{a}").as_bytes());
                let _ = t.screen();
                t.feed(format!("\x1b[H\x1b[m\x1b[2K{b}").as_bytes());
                check(&t, &format!("{j} over {i}"));
            }
        }
        t.feed(b"\x1b[?1049h\x1b[Halt");
        check(&t, "the alternate screen");
        t.resize(9, 4);
        t.feed(b"\x1b[?1049l");
        let kept = by_uri(&snapshot(&t));
        assert_eq!(kept, by_uri(&read_by_getters(&t)), "resized");
    }

    /// `s` without its links, and their URIs: two panes number links apart.
    fn by_uri(s: &Snapshot) -> (Snapshot, Vec<Option<String>>) {
        let uris = s
            .cells
            .iter()
            .map(|c| c.link.as_ref().map(|l| l.uri().to_owned()))
            .collect();
        let mut s = s.clone();
        s.cells.iter_mut().for_each(|c| c.link = None);
        (s, uris)
    }

    /// The kept view, read after every piece of output, matches a fresh
    /// read of the same grid, and only the rows a piece changed get a new
    /// stamp.
    #[test]
    fn kept_view_matches_a_fresh_read() {
        let pieces: [&[u8]; 12] = [
            b"one\r\ntwo\r\nthree",
            b"\x1b[2;2H\x1b[31mX",
            b"\r\n\r\n\r\nscrolled\r\nmore\r\n",
            b"\x1b[?1049hALT\x1b[41m\x1b[K",
            b"\x1b[?1049l",
            b"\x1b]4;1;rgb:ff/00/00\x07",
            b"\x1b[3;1H\xe4\xb8\x96wide\x1b(0q\x1b(B",
            b"\x1b]8;;http://x\x07link\x1b]8;;\x07",
            b"\x1b[2J\x1b[H",
            b"0123456789abcdefwrapped",
            b"\x1bc",
            b"\x1b[?25lend",
        ];
        let mut kept = PaneTerm::new(16, 4, 100);
        let mut fresh = PaneTerm::new(16, 4, 100);
        for (i, piece) in pieces.iter().enumerate() {
            kept.feed(piece);
            fresh.feed(piece);
            if i == 6 {
                kept.resize(12, 5);
                fresh.resize(12, 5);
            }
            let mut view = ScreenView::default();
            view.update(&fresh);
            assert_eq!(
                by_uri(kept.screen().snapshot()),
                by_uri(view.snapshot()),
                "after piece {i}"
            );
        }
        let before = kept.screen().row_stamps().to_vec();
        kept.feed(b"\x1b[2;1Hz");
        let after = kept.screen().row_stamps().to_vec();
        let moved: Vec<_> = (0..after.len())
            .filter(|&y| before[y] != after[y])
            .collect();
        assert_eq!(moved, [1], "only the written row changed");
        assert!(
            !kept.view.borrow_mut().update(&kept),
            "nothing new: no change"
        );
    }

    /// The screen is read from the terminal once per write, however often
    /// it is asked for: a frame asks for each pane's more than once.
    #[test]
    fn an_unwritten_screen_is_not_read_again() {
        let mut t = PaneTerm::new(10, 3, 100);
        t.feed(b"one");
        let reads = |t: &PaneTerm| t.view.borrow().reads;
        let first = t.screen().row_stamps().to_vec();
        let _ = t.screen();
        let _ = t.cursor();
        assert_eq!(t.screen().row_stamps(), first);
        assert_eq!(reads(&t), 1, "read once");
        t.feed(b"\r\ntwo");
        assert_ne!(t.screen().row_stamps(), first, "a write is read");
        assert_eq!(reads(&t), 2);
        t.resize(8, 3);
        assert_eq!(t.screen().snapshot().cols, 8, "a resize is read");
        let resized = reads(&t);
        let _ = t.screen();
        assert_eq!(reads(&t), resized);
    }

    /// A released view (a hidden pane's) is read again whole: the same
    /// grid, with output written while it was gone, and every row stamped
    /// anew so no cached row of the old view is taken for it.
    #[test]
    fn released_view_reads_the_screen_again() {
        let mut t = PaneTerm::new(10, 3, 100);
        t.feed(b"one\r\ntwo");
        let before = t.screen().row_stamps().to_vec();
        t.release_screen();
        assert!(!t.view.borrow().is_live());
        t.feed(b"\r\nthree");
        let mut fresh = PaneTerm::new(10, 3, 100);
        fresh.feed(b"one\r\ntwo\r\nthree");
        assert_eq!(by_uri(t.screen().snapshot()), by_uri(&snapshot(&fresh)));
        let after = t.screen().row_stamps().to_vec();
        assert!(
            before.iter().all(|s| !after.contains(s)),
            "{before:?} {after:?}"
        );
    }

    #[test]
    fn hidden_cursor_is_reported() {
        let mut t = PaneTerm::new(10, 3, 100);
        t.feed(b"\x1b[?25l");
        assert!(!snapshot(&t).cursor_visible);
    }
}
