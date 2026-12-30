//! Copy mode's own copy of a pane's grid (`data->backing`).
//!
//! Taken on entry (`window_copy_clone_screen`, window-copy.c:392-449), so
//! output the pane writes afterwards does not show and rows the pane drops
//! from its history stay. Resized with the mode as tmux resizes the copy
//! (`screen_resize_cursor` with reflow, screen.c:354-401): a change of
//! height moves the history boundary, a change of width reflows the lines
//! (`grid_reflow`, grid.c:1318-1611).

use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::ops::Deref;
use std::rc::Rc;

use vtmux_vt::{LineMark, PaneTerm, Row, ScreenCopy};

/// `capture-pane -M` reads the copy (`window_copy_get_screen` is
/// `data->backing`).
impl vtmux_vt::Lines for Grid {
    fn history_size(&self) -> usize {
        self.hsize
    }

    fn screen_rows(&self) -> usize {
        self.sy
    }

    fn line(&self, y: usize) -> &Row {
        self.row(y)
    }

    fn time(&self, y: usize) -> i64 {
        Grid::time(self, y)
    }

    fn starts(&self, y: usize, output: bool) -> bool {
        Grid::starts(self, y, output)
    }

    /// A line still unread is the entry copy's row, while the copy is as
    /// wide as the grid and the line has not been reflowed (as
    /// [`Grid::text`] reads it): a capture of all of history then keeps no
    /// row for each line.
    fn entry_row(&self, y: usize) -> Option<(&ScreenCopy, usize)> {
        let line = self.lines.get(y)?;
        if line.part.is_some() {
            return None;
        }
        let (src, source) = (line.src?, self.source.as_deref()?);
        (line.row.get().is_none() && source.cols() == self.sx).then_some((source, src))
    }

    fn used(&self, y: usize) -> usize {
        self.lines.get(y).map_or(0, |line| self.cellused(line))
    }
}

/// A slice `from..to` of an unread plain source row after a lazy reflow,
/// and whether this slice wraps onto the next line.
///
/// Invariant: only set for rows whose source row is plain (every cell one
/// column, [`ScreenCopy::measure`] returned `Some`), with
/// `from <= to <= source.cols()` and `to - from <= self.sx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    from: u32,
    to: u32,
    wrapped: bool,
}

impl Part {
    fn len(self) -> usize {
        (self.to - self.from) as usize
    }
}

/// One line of the copy.
#[derive(Clone, Debug, Default)]
struct Line {
    /// The used cells (`cellused`): trailing blanks nothing wrote with a
    /// colour or a link are dropped, so `row.cells.len()` is the count.
    /// Read from the source on first use.
    row: OnceCell<Row>,
    /// The source row `row` comes from while it is unread.
    src: Option<usize>,
    /// Which cells of `src` this line holds after a lazy reflow.
    part: Option<Part>,
    /// When it scrolled into history, 0 if never (`grid_line_time`).
    time: i64,
    /// `GRID_LINE_START_PROMPT` and `GRID_LINE_START_OUTPUT`: OSC 133
    /// marked the line. Reflow keeps them on a line's first part.
    prompt: bool,
    output: bool,
    /// The hyperlinks of a line restored from a snapshot (D27), by column:
    /// it has no entry copy to ask.
    links: Box<[(usize, String)]>,
    /// tmux's `cellused` of a line restored from a snapshot, which has no
    /// entry copy to ask ([`Grid::cellused`]).
    used: Option<usize>,
}

impl Line {
    /// The row of a line already read (e.g. after `read_one` or `read_all`).
    fn row(&self) -> &Row {
        self.row
            .get()
            .expect("only an eager reflow step reads rows this way, after reading the line")
    }

    fn row_mut(&mut self) -> &mut Row {
        if self.row.get().is_none() {
            let _ = self.row.set(Row::default());
        }
        self.row.get_mut().expect("line read")
    }
}

/// A cursor position counted along unwrapped lines (`grid_wrap_position`):
/// `x` is `None` at or past the end of the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrapPos {
    x: Option<usize>,
    y: usize,
}

/// A line as [`Grid::peek`] gives it.
pub enum RowRef<'a> {
    /// The line's own row, read before.
    Kept(&'a Row),
    /// Read from the entry copy for this look only.
    Read(Rc<Row>),
}

impl Deref for RowRef<'_> {
    type Target = Row;

    fn deref(&self) -> &Row {
        match self {
            Self::Kept(row) => row,
            Self::Read(row) => row,
        }
    }
}

/// Lines [`Grid::peek`] keeps read without keeping them in the copy: a
/// search looks at a line and the few it wraps onto several times over.
const PEEKED: usize = 4;

/// The copy: history first, then the screen rows.
#[derive(Clone, Debug)]
pub struct Grid {
    /// `hsize + sy` lines.
    lines: Vec<Line>,
    /// The pane's grid as it was on entry, which unread lines come from.
    source: Option<Rc<ScreenCopy>>,
    hsize: usize,
    /// History lines that scrolled there and were not cleared
    /// (`hscrolled`): a taller screen pulls these back first.
    hscrolled: usize,
    sx: usize,
    sy: usize,
    /// The last lines [`Grid::peek`] read from `source` (by line number;
    /// emptied when the lines move).
    peeked: RefCell<VecDeque<(usize, Rc<Row>)>>,
    /// The last source row read via [`ScreenCopy::used_row`] for lazy
    /// reflow slices, so consecutive split sub-lines of the same source
    /// row read from `source` once instead of once per piece.
    last_src: RefCell<Option<(usize, Row)>>,
    /// The last source row read via [`ScreenCopy::text`] for lazy reflow
    /// slices, so consecutive split sub-lines read from `source` once.
    last_text: RefCell<Option<(usize, String)>>,
}

static EMPTY: Row = Row {
    cells: Vec::new(),
    wrapped: false,
};

/// Drop the trailing cells nothing wrote (Ghostty's empty cells with the
/// default style), keeping written spaces and coloured blanks as tmux's
/// `cellused` does. The row keeps no room for the dropped cells: a copy
/// whose every line is read (a search, a reflow) holds only what tmux's
/// grid holds, not a pane width of cells per line.
fn used_cells(mut row: Row) -> Row {
    while row.cells.last().is_some_and(|c| {
        c.text.is_empty()
            && c.width == 1
            && c.link.is_none()
            && !c.acs
            && c.style == vtmux_vt::Style::default()
    }) {
        row.cells.pop();
    }
    row.cells.shrink_to_fit();
    row
}

/// Slice cells `part.from..part.to` of a source row, with `part.wrapped`.
fn slice_row(row: &Row, part: Part) -> Row {
    let to = (part.to as usize).min(row.cells.len());
    let from = (part.from as usize).min(to);
    Row {
        cells: row.cells[from..to].to_vec(),
        wrapped: part.wrapped,
    }
}

/// Line `y` of `lines` if it is at or after `from`.
fn lines_at(lines: &mut [Line], y: usize, from: usize) -> Option<&mut Line> {
    if y < from { None } else { lines.get_mut(y) }
}

impl Grid {
    /// `window_copy_clone_screen`: a copy of `src` for a view `sx` x `sy`
    /// and the cursor in it (column, line). `trim` drops trailing empty
    /// lines (`copy-mode -s`).
    #[must_use]
    pub fn clone_of(src: &PaneTerm, sx: usize, sy: usize, trim: bool) -> (Self, usize, usize) {
        let copy = src.copy_screen();
        let hsize = copy.history_size();
        let mut n = hsize + usize::from(src.rows());
        let mut tail = Vec::new();
        if trim {
            loop {
                // tmux trims the lines whose cellused is 0.
                let row = copy.used_row(n - 1);
                if n <= hsize + 1 || !row.cells.is_empty() {
                    tail.push(row);
                    break;
                }
                n -= 1;
            }
        }
        let mut lines: Vec<Line> = (0..n)
            .map(|y| Line {
                src: Some(y),
                time: copy.history_time(y),
                ..Line::default()
            })
            .collect();
        if let (Some(row), Some(line)) = (tail.pop(), lines.last_mut()) {
            line.row = OnceCell::from(row);
        }
        for &(y, mark) in copy.line_marks() {
            if let Some(line) = lines.get_mut(y) {
                match mark {
                    LineMark::Prompt => line.prompt = true,
                    LineMark::Output => line.output = true,
                }
            }
        }
        let gsy = n - hsize;
        let (scx, scy) = src.cursor();
        let (cx, cy) = if usize::from(scy) > gsy - 1 {
            (0, gsy - 1)
        } else {
            (usize::from(scx), usize::from(scy))
        };
        let mut grid = Self {
            lines,
            source: Some(Rc::new(copy)),
            hsize,
            hscrolled: hsize,
            sx: usize::from(src.cols()),
            sy: gsy,
            peeked: RefCell::default(),
            last_src: RefCell::default(),
            last_text: RefCell::default(),
        };
        let (cx, cy) = grid.resize_keeping(sx, sy, cx, hsize + cy);
        (grid, cx, cy)
    }

    /// The lines of `src` from line `from` on, read again over this copy's
    /// own (view mode's `window_copy_vadd`, which writes into the copy):
    /// `src` is the terminal the copy was taken from, at the copy's size,
    /// and only scrolled since, so the lines before `from` (above the
    /// cursor where it wrote) are as they were.
    pub fn extend_from(&mut self, src: &PaneTerm, from: usize) {
        self.clear_caches();
        let hsize = src.history_size();
        let n = hsize + usize::from(src.rows());
        let from = from.min(self.lines.len()).min(n);
        self.lines.truncate(from);
        #[cfg(test)]
        tests::ROWS_READ.with(|r| r.set(r.get() + (n - from)));
        // Each row stepped to from the one before (`PaneTerm::rows_in`):
        // `from` can be the top of a long history.
        self.lines
            .extend((from..n).zip(src.rows_in(from..n)).map(|(y, row)| Line {
                row: OnceCell::from(used_cells(row)),
                src: None,
                part: None,
                time: if y < hsize {
                    src.history_time(src.history_id(y))
                } else {
                    0
                },
                prompt: false,
                output: false,
                links: Box::default(),
                used: None,
            }));
        for (y, mark) in src.line_marks() {
            if let Some(line) = lines_at(&mut self.lines, y, from) {
                match mark {
                    LineMark::Prompt => line.prompt = true,
                    LineMark::Output => line.output = true,
                }
            }
        }
        // grid_scroll_history: each line scrolled is history scrolled.
        self.hscrolled += hsize.saturating_sub(self.hsize);
        self.hsize = hsize;
        self.sy = n - hsize;
        if self.lines.iter().all(|l| l.src.is_none()) {
            self.drop_source();
        }
    }

    #[must_use]
    pub fn hsize(&self) -> usize {
        self.hsize
    }

    #[must_use]
    pub fn sx(&self) -> usize {
        self.sx
    }

    /// The last line (`hsize + sy - 1`).
    #[must_use]
    pub fn last(&self) -> usize {
        self.hsize + self.sy - 1
    }

    /// Line `y`, empty past the end.
    #[must_use]
    pub fn row(&self, y: usize) -> &Row {
        self.lines.get(y).map_or(&EMPTY, |l| self.line_row(l))
    }

    /// Line `y` as [`Grid::row`] gives it, but a line not read yet is read
    /// without keeping it: a search over all of history (`search_marks`
    /// counts every match) would otherwise keep a row of cells for every
    /// line, several times what tmux's grid holds, and take as long again
    /// to allocate them.
    #[must_use]
    pub fn peek(&self, y: usize) -> RowRef<'_> {
        let Some(line) = self.lines.get(y) else {
            return RowRef::Kept(&EMPTY);
        };
        if let Some(row) = line.row.get() {
            return RowRef::Kept(row);
        }
        let (Some(src), Some(source)) = (line.src, &self.source) else {
            return RowRef::Kept(&EMPTY);
        };
        let mut peeked = self.peeked.borrow_mut();
        if let Some((_, row)) = peeked.iter().rev().find(|(py, _)| *py == y) {
            return RowRef::Read(Rc::clone(row));
        }
        let (row, read_source) = self.read_part(source, src, line.part);
        #[cfg(test)]
        if read_source {
            tests::ROWS_PEEKED.with(|r| r.set(r.get() + 1));
        }
        let _ = read_source;
        let row = Rc::new(row);
        if peeked.len() == PEEKED {
            peeked.pop_front();
        }
        peeked.push_back((y, Rc::clone(&row)));
        RowRef::Read(row)
    }

    /// Line `y` as the text a search reads, a character for each of the
    /// `sx` cells (ASCII exactly when it is `sx` bytes long), in `out`;
    /// whether it wraps onto the next line. `None` unless the line is
    /// still the entry copy's, unread, and made of characters of one
    /// column and blanks only, of any style ([`ScreenCopy::text`]): the
    /// line then has to be read as a [`Row`] with [`Grid::peek`].
    pub fn text(&self, y: usize, out: &mut String) -> Option<bool> {
        let line = self.lines.get(y)?;
        let (src, source) = (line.src?, self.source.as_ref()?);
        if line.row.get().is_some() {
            return None;
        }
        if let Some(part) = line.part {
            let mut last = self.last_text.borrow_mut();
            if !matches!(&*last, Some((cached, _)) if *cached == src) {
                let mut buf = last.take().map_or_else(String::new, |(_, s)| s);
                source.text(src, &mut buf)?;
                *last = Some((src, buf));
            }
            let full = &last.as_ref().expect("source text cached").1;
            let (from, to) = (part.from as usize, part.to as usize);
            out.clear();
            out.reserve(self.sx);
            if full.is_ascii() {
                out.push_str(&full[from..to]);
            } else {
                out.extend(full.chars().skip(from).take(to - from));
            }
            out.extend(std::iter::repeat_n(' ', self.sx.saturating_sub(to - from)));
            return Some(part.wrapped);
        }
        if source.cols() != self.sx {
            return None;
        }
        source.text(src, out)
    }

    /// Whether line `y` wraps onto the next line, without reading its cells.
    #[must_use]
    pub fn is_wrapped(&self, y: usize) -> bool {
        let Some(line) = self.lines.get(y) else {
            return false;
        };
        if let Some(row) = line.row.get() {
            return row.wrapped;
        }
        match (line.src, self.source.as_deref()) {
            (Some(src), Some(source)) => source.is_wrapped(src),
            _ => false,
        }
    }

    /// The hyperlink of the cell at `(x, y)`: from the pane's grid as it
    /// was on entry, while the line is still that grid's (a reflowed line
    /// has none).
    #[must_use]
    pub fn hyperlink(&self, x: usize, y: usize) -> Option<String> {
        let line = self.lines.get(y)?;
        if line.src.is_none() || line.part.is_some() {
            return line
                .links
                .iter()
                .find(|(col, _)| *col == x)
                .map(|(_, uri)| uri.clone());
        }
        self.source.as_ref()?.hyperlink(x, line.src?)
    }

    /// The copy as a snapshot carries it (D27): its lines as rows (time,
    /// OSC 133 marks and hyperlinks with them), `hsize` of them history;
    /// `hscrolled`, `sx` and `sy`.
    #[must_use]
    pub fn export(&self) -> (Vec<vtmux_snapshot::Row>, usize, usize, usize, usize) {
        let rows = (0..self.lines.len())
            .map(|y| {
                let line = &self.lines[y];
                let row = self.peek(y);
                let mut out =
                    crate::server::snapshot::rows::row_out(&row, |x| self.hyperlink(x, y));
                out.cells_used = u16::try_from(self.cellused(line)).unwrap_or(u16::MAX);
                out.time = line.time;
                let flags = if line.prompt { 0x8 } else { 0 } | if line.output { 0x40 } else { 0 };
                if flags != 0 {
                    out.mark = Some(vtmux_snapshot::Osc133 {
                        flags,
                        ..vtmux_snapshot::Osc133::default()
                    });
                }
                out
            })
            .collect();
        (rows, self.hsize, self.hscrolled, self.sx, self.sy)
    }

    /// A copy of the rows [`Self::export`] gave, `pane` the terminal it
    /// copies: a link's cells are drawn with the pane's link for its URI
    /// when it has just one, else with a new link per URI (the rows keep
    /// no link's id, D-068).
    #[must_use]
    pub fn import(
        rows: &[vtmux_snapshot::Row],
        (hsize, hscrolled, sx, sy): (usize, usize, usize, usize),
        pane: &PaneTerm,
    ) -> Self {
        let mut known: std::collections::HashMap<String, std::sync::Arc<vtmux_vt::Link>> =
            std::collections::HashMap::new();
        let mut link = |uri: &str| {
            let link = known.entry(uri.to_owned()).or_insert_with(|| {
                pane.drawn_link_of(uri)
                    .unwrap_or_else(|| pane.link_numbers().fresh(uri))
            });
            std::sync::Arc::clone(link)
        };
        let lines = rows
            .iter()
            .map(|r| {
                let (row, links) = crate::server::snapshot::rows::row_in(r, &mut link);
                let flags = r.mark.map_or(0, |m| m.flags);
                Line {
                    row: OnceCell::from(row),
                    src: None,
                    part: None,
                    time: r.time,
                    prompt: flags & 0x8 != 0,
                    output: flags & 0x40 != 0,
                    links: links.into_boxed_slice(),
                    used: Some(usize::from(r.cells_used)),
                }
            })
            .collect();
        Self {
            lines,
            source: None,
            hsize: hsize.min(rows.len()),
            hscrolled,
            sx,
            sy,
            peeked: RefCell::default(),
            last_src: RefCell::default(),
            last_text: RefCell::default(),
        }
    }

    fn clear_caches(&mut self) {
        self.peeked.get_mut().clear();
        *self.last_src.get_mut() = None;
        *self.last_text.get_mut() = None;
    }

    fn drop_source(&mut self) {
        self.source = None;
        self.clear_caches();
    }

    /// Read row `src` (sliced to `part` if set) from `source`, caching the
    /// last source row when slicing so consecutive split pieces of the
    /// same source row only read `source` once. Returns `(row, read_source)`.
    fn read_part(&self, source: &ScreenCopy, src: usize, part: Option<Part>) -> (Row, bool) {
        let Some(part) = part else {
            return (source.used_row(src), true);
        };
        let mut last = self.last_src.borrow_mut();
        let read_source = if matches!(&*last, Some((cached, _)) if *cached == src) {
            false
        } else {
            *last = Some((src, source.used_row(src)));
            true
        };
        let full = &last.as_ref().expect("source row cached").1;
        (slice_row(full, part), read_source)
    }

    fn line_row<'a>(&self, line: &'a Line) -> &'a Row {
        line.row.get_or_init(|| match (line.src, &self.source) {
            (Some(y), Some(source)) => self.read_part(source, y, line.part).0,
            _ => Row::default(),
        })
    }

    /// `cells.len()` of `line` without reading cells for plain unread lines
    /// or lazy reflow slices.
    fn used(&self, line: &Line) -> usize {
        if let Some(r) = line.row.get() {
            return r.cells.len();
        }
        if let Some(part) = line.part {
            return part.len();
        }
        if let (Some(y), Some(source)) = (line.src, self.source.as_deref())
            && let Some((used, _)) = source.measure(y)
        {
            return used;
        }
        self.line_row(line).cells.len()
    }

    /// The line's tmux `cellused`, which `capture-pane -M -J` (and `-T`)
    /// ends it at: the entry copy's row's own while the line is still that
    /// row (read or not, the line need not be read), the one a snapshot
    /// carried, else its cells (a reflowed line, view mode's), as
    /// [`Grid::used`] counts them.
    fn cellused(&self, line: &Line) -> usize {
        if let Some(part) = line.part {
            return part.len();
        }
        match (line.used, line.src, self.source.as_deref()) {
            (Some(used), _, _) => used,
            (None, Some(src), Some(source)) => source.line_used(src),
            _ => self.used(line),
        }
    }

    fn wrapped_line(&self, line: &Line) -> bool {
        if let Some(r) = line.row.get() {
            return r.wrapped;
        }
        if let Some(part) = line.part {
            return part.wrapped;
        }
        if let (Some(y), Some(source)) = (line.src, self.source.as_deref()) {
            return source.is_wrapped(y);
        }
        false
    }

    /// Materialize one unread line for an eager reflow step (a join or a
    /// non-plain split), clearing its source reference and reflow-dropped
    /// metadata.
    fn read_one(&self, line: &mut Line) {
        if line.row.get().is_none() {
            let row = match (line.src, self.source.as_deref()) {
                (Some(y), Some(source)) => self.read_part(source, y, line.part).0,
                _ => Row::default(),
            };
            let _ = line.row.set(row);
        }
        line.src = None;
        line.part = None;
        line.links = Box::default();
        line.used = None;
    }

    /// Read every unread line and drop the entry copy once no line
    /// references it.
    #[cfg(test)]
    fn read_all(&mut self) {
        let mut lines = std::mem::take(&mut self.lines);
        for line in &mut lines {
            self.read_one(line);
        }
        self.lines = lines;
        self.drop_source();
    }

    /// Try to move or split unread plain line `yy` lazily (keeping `src`
    /// and a cell range `Part`) without reading its cells. Returns `false`
    /// for already-read lines, joins, and non-plain rows.
    fn reflow_lazy(&mut self, target: &mut Vec<Line>, line: &mut Option<Line>, yy: usize) -> bool {
        let sx = self.sx;
        let Some(l) = line.as_ref() else {
            return false;
        };
        if l.row.get().is_some() {
            return false;
        }
        let (Some(y), Some(source)) = (l.src, self.source.as_deref()) else {
            return false;
        };
        // A line with `part` set was already verified plain on an earlier
        // lazy reflow; an un-reflowed line is checked via `source.measure`.
        let (from, used, wrapped) = if let Some(p) = l.part {
            (p.from, p.len(), p.wrapped)
        } else {
            let Some((used, wrapped)) = source.measure(y) else {
                return false;
            };
            (0, used, wrapped)
        };
        let Ok(used_u32) = u32::try_from(used) else {
            return false;
        };
        if from.checked_add(used_u32).is_none() {
            return false;
        }
        let part = |a: usize, b: usize, w: bool| {
            let a = u32::try_from(a).expect("a <= used <= u32::MAX");
            let b = u32::try_from(b).expect("b <= used <= u32::MAX");
            Some(Part {
                from: from + a,
                to: from + b,
                wrapped: w,
            })
        };
        // Fits without splitting or joining (`width == used` since plain).
        if used <= sx && (!wrapped || used == sx) {
            let mut l = line.take().expect("live");
            l.part = part(0, used, wrapped);
            l.links = Box::default();
            l.used = None;
            target.push(l);
            return true;
        }
        // Joins (`used < sx && wrapped`, or split whose wrapped last piece
        // has room for the next line) read their lines eagerly.
        if used <= sx || (wrapped && !used.is_multiple_of(sx)) {
            return false;
        }
        let mut l = line.take().expect("live");
        l.links = Box::default();
        l.used = None;
        l.part = part(0, sx, true);
        target.push(l);
        let lines = used.div_ceil(sx);
        for i in 1..lines {
            let last = i + 1 == lines;
            target.push(Line {
                src: Some(y),
                part: part(
                    i * sx,
                    ((i + 1) * sx).min(used),
                    if last { wrapped } else { true },
                ),
                ..Line::default()
            });
        }
        if yy <= self.hscrolled {
            self.hscrolled += lines - 1;
        }
        true
    }

    /// Lines whose row the copy keeps.
    #[cfg(test)]
    pub(in crate::mode) fn kept_lines(&self) -> usize {
        self.lines.iter().filter(|l| l.row.get().is_some()).count()
    }

    /// When line `y` scrolled into history (`grid_line_time`), 0 if never.
    #[must_use]
    pub fn time(&self, y: usize) -> i64 {
        self.lines.get(y).map_or(0, |l| l.time)
    }

    /// Whether OSC 133 marked line `y` as a prompt's start, or with
    /// `output` as command output's start.
    #[must_use]
    pub fn starts(&self, y: usize, output: bool) -> bool {
        self.lines
            .get(y)
            .is_some_and(|l| if output { l.output } else { l.prompt })
    }

    /// Resize to `sx` x `sy`, the cursor `(cx, cy)` (`cy` a line) kept on
    /// the same text when the lines reflow (`window_copy_resize`,
    /// window-copy.c:1212-1243). Returns the cursor's new place.
    pub fn resize_keeping(&mut self, sx: usize, sy: usize, cx: usize, cy: usize) -> (usize, usize) {
        let wrap = (sx.max(1) != self.sx).then(|| self.wrap_position(cx, cy));
        self.resize(sx, sy);
        wrap.map_or((cx, cy), |w| self.unwrap_position(w))
    }

    /// `screen_resize_cursor(s, sx, sy, 1, 0, 0)`.
    fn resize(&mut self, sx: usize, sy: usize) {
        self.clear_caches();
        let (sx, sy) = (sx.max(1), sy.max(1));
        let reflow = sx != self.sx;
        self.sx = sx;
        if sy != self.sy {
            self.resize_y(sy);
        }
        if reflow {
            self.reflow();
        }
    }

    /// `screen_resize_y` without eating empty lines, history on
    /// (screen.c:410-488): a shorter screen pushes its top lines into
    /// history; a taller one pulls lines back from history, then adds
    /// blank lines at the bottom.
    fn resize_y(&mut self, sy: usize) {
        if sy < self.sy {
            let needed = self.sy - sy;
            self.hscrolled += needed;
            self.hsize += needed;
        } else {
            let available = self.hscrolled.min(sy - self.sy);
            self.hscrolled -= available;
            self.hsize -= available;
        }
        self.sy = sy;
        self.lines.resize_with(self.hsize + sy, Line::default);
    }

    /// `grid_reflow` to the current `sx` (lazy for plain unread lines,
    /// falling back to eager split/join only where needed).
    fn reflow(&mut self) {
        let lazy = self.source.is_some();
        self.reflow_lines(lazy);
    }

    fn reflow_lines(&mut self, lazy: bool) {
        let sx = self.sx;
        let mut source: Vec<Option<Line>> = std::mem::take(&mut self.lines)
            .into_iter()
            .map(Some)
            .collect();
        let mut target: Vec<Line> = Vec::with_capacity(source.len());
        for yy in 0..source.len() {
            if source[yy].is_none() {
                continue;
            }
            if lazy && self.reflow_lazy(&mut target, &mut source[yy], yy) {
                continue;
            }
            self.read_one(source[yy].as_mut().expect("live line"));
            let line = source[yy].as_ref().expect("live line");
            // `at`: the first cell past the width; `width`: the whole width.
            let (mut at, mut width) = (0, 0);
            for (i, c) in line.row().cells.iter().enumerate() {
                let w = usize::from(c.width);
                if at == 0 && width + w > sx {
                    at = i;
                }
                width += w;
            }
            let wrapped = line.row().wrapped;
            if width > sx {
                self.reflow_split(&mut target, &mut source, yy, at);
            } else if width < sx && wrapped {
                self.reflow_join(&mut target, &mut source, yy, width, false);
            } else {
                target.push(source[yy].take().expect("live line"));
            }
        }
        if target.len() < self.sy {
            target.resize_with(self.sy, Line::default);
        }
        self.hsize = target.len() - self.sy;
        self.hscrolled = self.hscrolled.min(self.hsize);
        self.lines = target;
        if self.lines.iter().all(|l| l.src.is_none()) {
            self.drop_source();
        }
    }

    /// Reference eager resize+reflow oracle used in differential tests.
    #[cfg(test)]
    fn resize_keeping_eager(
        &mut self,
        sx: usize,
        sy: usize,
        cx: usize,
        cy: usize,
    ) -> (usize, usize) {
        let wrap = (sx.max(1) != self.sx).then(|| self.wrap_position_eager(cx, cy));
        self.clear_caches();
        let (sx, sy) = (sx.max(1), sy.max(1));
        let reflow = sx != self.sx;
        self.sx = sx;
        if sy != self.sy {
            self.resize_y(sy);
        }
        if reflow {
            self.read_all();
            self.reflow_lines(false);
        }
        wrap.map_or((cx, cy), |w| self.unwrap_position_eager(w))
    }

    #[cfg(test)]
    fn wrap_position_eager(&self, px: usize, py: usize) -> WrapPos {
        let (mut ax, mut ay) = (0, 0);
        for line in &self.lines[..py.min(self.lines.len())] {
            let row = self.line_row(line);
            if row.wrapped {
                ax += row.cells.len();
            } else {
                ax = 0;
                ay += 1;
            }
        }
        let used = self
            .lines
            .get(py)
            .map_or(0, |l| self.line_row(l).cells.len());
        WrapPos {
            x: (px < used).then_some(ax + px),
            y: ay,
        }
    }

    #[cfg(test)]
    fn unwrap_position_eager(&self, pos: WrapPos) -> (usize, usize) {
        let ey = self.lines.len() - 1;
        let wrapped = |y: usize| self.line_row(&self.lines[y]).wrapped;
        let mut yy = 0;
        let mut ay = 0;
        while yy < ey {
            if ay == pos.y {
                break;
            }
            if !wrapped(yy) {
                ay += 1;
            }
            yy += 1;
        }
        let Some(mut wx) = pos.x else {
            while yy < ey && wrapped(yy) {
                yy += 1;
            }
            return (self.line_row(&self.lines[yy]).cells.len(), yy);
        };
        while yy < ey && wrapped(yy) {
            let used = self.line_row(&self.lines[yy]).cells.len();
            if wx < used {
                break;
            }
            wx -= used;
            yy += 1;
        }
        (wx, yy)
    }

    /// `grid_reflow_join`: pull cells of the lines below onto line `yy`
    /// (moved to `target` first unless `already`, then it is the last
    /// target line) while they fit and the lines are wrapped.
    fn reflow_join(
        &mut self,
        target: &mut Vec<Line>,
        source: &mut [Option<Line>],
        yy: usize,
        mut width: usize,
        already: bool,
    ) {
        let sx = self.sx;
        if !already {
            target.push(source[yy].take().expect("live line"));
        }
        let to = target.len() - 1;
        let (mut lines, mut from, mut want, mut wrapped) = (0, None, 0, true);
        loop {
            let line = yy + 1 + lines;
            if line == source.len() {
                break;
            }
            if let Some(next) = source[line].as_mut() {
                self.read_one(next);
            }
            // A join empties only the lines below the one it joins onto,
            // and the reflow goes past those: the lines below are live.
            let Some(next) = source[line].as_ref() else {
                break;
            };
            if !next.row().wrapped {
                wrapped = false;
            }
            if next.row().cells.is_empty() {
                if !wrapped {
                    break;
                }
                lines += 1;
                continue;
            }
            if width + usize::from(next.row().cells[0].width) > sx {
                break;
            }
            want = 0;
            for c in &next.row().cells {
                if width + usize::from(c.width) > sx {
                    break;
                }
                width += usize::from(c.width);
                target[to].row_mut().cells.push(c.clone());
                want += 1;
            }
            from = Some(line);
            lines += 1;
            if !wrapped || want != next.row().cells.len() || width == sx {
                break;
            }
        }
        let Some(from) = from else { return };
        if lines == 0 {
            return;
        }
        let rest = source[from]
            .as_mut()
            .expect("line `from` was live when the loop above took its cells");
        if want == rest.row().cells.len() {
            if !wrapped {
                target[to].row_mut().wrapped = false;
            }
        } else {
            rest.row_mut().cells.drain(..want);
            lines -= 1;
        }
        for dead in &mut source[yy + 1..yy + 1 + lines] {
            *dead = None;
        }
        if self.hscrolled > to + lines {
            self.hscrolled -= lines;
        } else if self.hscrolled > to {
            self.hscrolled = to;
        }
    }

    /// `grid_reflow_split`: line `yy` is too wide; it keeps its first
    /// `at` cells and the rest go on new lines.
    fn reflow_split(
        &mut self,
        target: &mut Vec<Line>,
        source: &mut [Option<Line>],
        yy: usize,
        at: usize,
    ) {
        let sx = self.sx;
        let mut gl = source[yy].take().expect("live line");
        let was_wrapped = gl.row().wrapped;
        let mut lines = 2;
        let mut width = 0;
        for c in &gl.row().cells[at..] {
            let w = usize::from(c.width);
            if width + w > sx {
                lines += 1;
                width = 0;
            }
            width += w;
        }
        let first = target.len();
        target.resize_with(first + lines, Line::default);
        let mut line = first + 1;
        width = 0;
        for c in gl.row_mut().cells.drain(at..) {
            let w = usize::from(c.width);
            if width + w > sx {
                target[line].row_mut().wrapped = true;
                line += 1;
                width = 0;
            }
            width += w;
            target[line].row_mut().cells.push(c);
        }
        if was_wrapped {
            target[line].row_mut().wrapped = true;
        }
        gl.row_mut().wrapped = true;
        target[first] = gl;
        if yy <= self.hscrolled {
            self.hscrolled += lines - 1;
        }
        if width < sx && was_wrapped {
            // The last new line has room: the next lines join it.
            target.truncate(line + 1);
            self.reflow_join(target, source, yy, width, true);
        }
    }

    /// `grid_wrap_position`.
    #[must_use]
    pub fn wrap_position(&self, px: usize, py: usize) -> WrapPos {
        let (mut ax, mut ay) = (0, 0);
        for line in &self.lines[..py.min(self.lines.len())] {
            if self.wrapped_line(line) {
                ax += self.used(line);
            } else {
                ax = 0;
                ay += 1;
            }
        }
        let used = self.lines.get(py).map_or(0, |l| self.used(l));
        WrapPos {
            x: (px < used).then_some(ax + px),
            y: ay,
        }
    }

    /// `grid_unwrap_position`.
    #[must_use]
    pub fn unwrap_position(&self, pos: WrapPos) -> (usize, usize) {
        let ey = self.lines.len() - 1;
        let wrapped = |y: usize| self.wrapped_line(&self.lines[y]);
        let mut yy = 0;
        let mut ay = 0;
        while yy < ey {
            if ay == pos.y {
                break;
            }
            if !wrapped(yy) {
                ay += 1;
            }
            yy += 1;
        }
        let Some(mut wx) = pos.x else {
            while yy < ey && wrapped(yy) {
                yy += 1;
            }
            return (self.used(&self.lines[yy]), yy);
        };
        while yy < ey && wrapped(yy) {
            let used = self.used(&self.lines[yy]);
            if wx < used {
                break;
            }
            wx -= used;
            yy += 1;
        }
        (wx, yy)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use vtmux_vt::Cell;

    thread_local! {
        /// Rows [`Grid::extend_from`] read on this thread.
        pub(in crate::mode) static ROWS_READ: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
        /// Rows [`Grid::peek`] read as cells from the entry copy.
        pub(in crate::mode) static ROWS_PEEKED: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    fn texts(g: &Grid) -> Vec<(String, bool)> {
        g.lines
            .iter()
            .map(|l| (g.line_row(l).text(), g.line_row(l).wrapped))
            .collect()
    }

    fn line(s: &str, wrapped: bool) -> Line {
        let row = Row {
            cells: s
                .chars()
                .map(|c| Cell {
                    text: c.into(),
                    width: 1,
                    ..Cell::default()
                })
                .collect(),
            wrapped,
        };
        Line {
            row: OnceCell::from(row),
            ..Line::default()
        }
    }

    fn grid(sx: usize, sy: usize, hsize: usize, lines: Vec<Line>) -> Grid {
        Grid {
            lines,
            source: None,
            hsize,
            hscrolled: hsize,
            sx,
            sy,
            peeked: RefCell::default(),
            last_src: RefCell::default(),
            last_text: RefCell::default(),
        }
    }

    #[test]
    fn narrower_splits_and_wider_joins() {
        let mut g = grid(
            6,
            2,
            1,
            vec![line("abcdef", true), line("gh", false), line("xy", false)],
        );
        let pos = g.wrap_position(1, 1);
        assert_eq!(pos, WrapPos { x: Some(7), y: 0 });
        g.resize(4, 2);
        assert_eq!(
            texts(&g),
            [
                ("abcd".into(), true),
                ("efgh".into(), false),
                ("xy".into(), false)
            ]
        );
        assert_eq!(g.unwrap_position(pos), (3, 1));
        g.resize(10, 2);
        assert_eq!(
            texts(&g),
            [("abcdefgh".into(), false), ("xy".into(), false)]
        );
        assert_eq!(g.hsize, 0);
    }

    /// A shorter screen pushes lines into history; a taller one pulls
    /// them back before adding blanks.
    #[test]
    fn height_moves_the_history_boundary() {
        let mut g = grid(
            4,
            3,
            1,
            (0..4).map(|i| line(&i.to_string(), false)).collect(),
        );
        g.resize(4, 2);
        assert_eq!((g.hsize, g.lines.len()), (2, 4));
        g.resize(4, 6);
        assert_eq!((g.hsize, g.lines.len()), (0, 6));
        assert_eq!(g.row(3).text(), "3");
        assert_eq!(g.row(5).text(), "");
    }

    #[test]
    fn copy_keeps_rows_the_pane_drops() {
        let mut t = PaneTerm::new(10, 3, 5);
        for i in 0..8 {
            t.feed(format!("l{i}\r\n").as_bytes());
        }
        let (g, cx, cy) = Grid::clone_of(&t, 10, 3, false);
        let top = g.row(0).text();
        assert_eq!((cx, cy), (0, g.hsize + 2));
        for i in 0..5000 {
            t.feed(format!("m{i}\r\n").as_bytes());
        }
        assert_eq!(g.row(0).text(), top);
        assert!(g.time(0) > 0);
    }

    /// Rows are read on demand, from the copy taken on entry: a line first
    /// read after the pane cleared, overwrote or compressed its history
    /// still shows the entry's text, and the pane's compressed pages stay
    /// compressed.
    #[test]
    fn unread_lines_come_from_the_entry_copy() {
        let mut t = PaneTerm::new(40, 5, 5000);
        for i in 0..3000 {
            t.feed(format!("line {i} \x1b[31mred\x1b[m\r\n").as_bytes());
        }
        while t.compress_step() == vtmux_vt::Compression::Pending {}
        let compressed = t.compressed_pages();
        assert!(compressed > 0);
        let want: Vec<Row> = (0..t.history_size() + 5)
            .map(|y| used_cells(t.row(y)))
            .collect();
        // Reading the rows above restored the pane's pages: compress again.
        while t.compress_step() == vtmux_vt::Compression::Pending {}
        let compressed = t.compressed_pages().max(compressed);
        let (g, _, _) = Grid::clone_of(&t, 40, 5, false);
        assert_eq!(t.compressed_pages(), compressed, "entry decoded the pane");
        t.feed(b"\x1b[3J\x1b[2J\x1b[Hgone");
        for i in 0..100 {
            t.feed(format!("new {i}\r\n").as_bytes());
        }
        assert_eq!(g.last() + 1, want.len());
        for (y, row) in want.iter().enumerate() {
            assert_eq!(g.row(y), row, "line {y}");
        }
    }

    /// `capture-pane -M` of all of a copy writes unread lines from the entry
    /// copy without keeping a `Row` for any of them — including wide, tab,
    /// cluster, link and ACS rows, and under `-F`, `-H` and `-e` — and writes
    /// what it writes once every line is read.
    #[test]
    fn capture_of_the_copy_keeps_no_lines() {
        let mut t = PaneTerm::new(40, 5, 5000);
        for i in 0..3000 {
            let line = match i % 6 {
                0 => format!("line {i} \\ \x1b[31mred\x1b[m\r\n"),
                1 => format!("wide {i} \u{4e2d}\u{6587} \u{1f525}\r\n"),
                2 => format!("tab\t{i}\tb\r\n"),
                3 => format!("cluster {i} e\u{301} \u{1f468}\u{200d}\u{1f469}\r\n"),
                4 => format!("\x1b]8;;http://h/{i}\x1b\\link\x1b]8;;\x1b\\ {i}\r\n"),
                _ => format!("acs \x1b(0qqq\x1b(B {i}\r\n"),
            };
            t.feed(line.as_bytes());
        }
        let (g, _, _) = Grid::clone_of(&t, 40, 5, false);
        let cases = [
            vtmux_vt::CaptureOpts {
                start: vtmux_vt::LineRef::Start,
                end: vtmux_vt::LineRef::End,
                ..vtmux_vt::CaptureOpts::default()
            },
            vtmux_vt::CaptureOpts {
                escapes: true,
                start: vtmux_vt::LineRef::Start,
                end: vtmux_vt::LineRef::End,
                ..vtmux_vt::CaptureOpts::default()
            },
            vtmux_vt::CaptureOpts {
                flags: true,
                start: vtmux_vt::LineRef::Start,
                end: vtmux_vt::LineRef::End,
                ..vtmux_vt::CaptureOpts::default()
            },
            vtmux_vt::CaptureOpts {
                hyperlinks: true,
                start: vtmux_vt::LineRef::Start,
                end: vtmux_vt::LineRef::End,
                ..vtmux_vt::CaptureOpts::default()
            },
        ];
        let mut unread = Vec::new();
        for &opts in &cases {
            unread.push(vtmux_vt::capture_lines(&g, 40, opts));
            assert_eq!(g.kept_lines(), 0, "kept lines grew for {opts:?}");
        }
        for y in 0..=g.last() {
            let _ = g.row(y);
        }
        assert_eq!(g.kept_lines(), g.last() + 1);
        for (&opts, captured) in cases.iter().zip(&unread) {
            assert_eq!(
                vtmux_vt::capture_lines(&g, 40, opts),
                *captured,
                "unread vs read mismatch for {opts:?}"
            );
        }
        // Plain capture (without -e/-F/-H) matches the pane byte for byte.
        assert_eq!(unread[0], vtmux_vt::capture(&t, cases[0]));
    }

    /// A copy keeps each line's `cellused` (`grid_duplicate_lines`), cells
    /// written then erased included: `capture-pane -M -J` (and `-T`) ends
    /// a line there, as on the pane, whether the line is still the entry
    /// copy's or read, and copy mode -s trims only lines nothing wrote.
    /// Expected: tmux 3.8 (oracle `capture_saved_and_mode_keep_erased_cells`).
    #[test]
    fn the_copy_keeps_cells_written_then_erased() {
        let mut t = PaneTerm::new(20, 5, 100);
        t.feed(b"abc       \x1b[4G\x1b[K\r\nabcdef\x1b[3D\x1b[2X\r\n1\r\n2\r\n3\r\nend\r\nxyz\x1b[1K\r\n");
        let (g, _, _) = Grid::clone_of(&t, 20, 5, false);
        for join in [true, false] {
            let opts = vtmux_vt::CaptureOpts {
                join,
                used_only: !join,
                keep_spaces: !join,
                start: vtmux_vt::LineRef::Start,
                ..vtmux_vt::CaptureOpts::default()
            };
            let want = "abc       \nabc  f\n1\n2\n3\nend\n   \n\n";
            assert_eq!(String::from_utf8_lossy(&vtmux_vt::capture(&t, opts)), want);
            assert_eq!(
                String::from_utf8_lossy(&vtmux_vt::capture_lines(&g, 20, opts)),
                want
            );
        }
        assert_eq!(g.row(0).cells.len(), 10);
        let opts = vtmux_vt::CaptureOpts {
            join: true,
            start: vtmux_vt::LineRef::Start,
            ..vtmux_vt::CaptureOpts::default()
        };
        assert_eq!(
            vtmux_vt::capture_lines(&g, 20, opts),
            vtmux_vt::capture(&t, opts),
            "read lines"
        );
        // The line erased from its start keeps its cellused: -s trims the
        // empty line after it only.
        let (trimmed, _, _) = Grid::clone_of(&t, 20, 5, true);
        assert_eq!(trimmed.last(), g.last() - 1);
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Generate random terminal output across feature bitmasks:
    /// 1 ascii, 2 wide, 4 tab (including partly overwritten tabs),
    /// 8 erase/rewrite/colour, 16 clusters, 32 alternate screen,
    /// 64 OSC 133 marks + OSC 8 hyperlinks, 128 accented 1-col UTF-8.
    fn random_content(r: &mut Rng, kinds: u64, w: u64) -> Vec<u8> {
        use std::fmt::Write as _;
        let mut o = String::new();
        for _ in 0..(30 + r.next(60)) {
            for _ in 0..r.next(4) {
                let k = loop {
                    let k = 1 << r.next(8);
                    if k & kinds != 0 {
                        break k;
                    }
                };
                match k {
                    1 => {
                        for _ in 0..r.next(2 * w) {
                            o.push((b'a' + u8::try_from(r.next(26)).expect("< 26")) as char);
                            if r.next(9) == 0 {
                                o.push(' ');
                            }
                        }
                    }
                    2 => {
                        for _ in 0..r.next(w) {
                            o.push(if r.next(4) == 0 { 'x' } else { '中' });
                        }
                    }
                    4 => {
                        o.push('\t');
                        if r.next(4) == 0 {
                            let _ = write!(o, "\x1b[{}Gabc", 1 + r.next(4));
                        }
                    }
                    8 => match r.next(6) {
                        0 => o.push_str("\x1b[41m\x1b[K\x1b[m"),
                        1 => {
                            let _ = write!(o, "\x1b[{}G\x1b[K", 1 + r.next(w));
                        }
                        2 => {
                            let _ = write!(o, "\x1b[{}D\x1b[{}X", 1 + r.next(9), 1 + r.next(9));
                        }
                        3 => o.push_str("\x1b[1K"),
                        4 => o.push_str("\x1b[32mgreen\x1b[m"),
                        _ => o.push_str("     "),
                    },
                    16 => o.push_str("e\u{301}\u{1f469}\u{200d}\u{1f680}"),
                    64 => {
                        o.push_str(
                            "\x1b]133;A\x07$ \x1b]8;;http://x/\x07link\x1b]8;;\x07\x1b]133;C\x07",
                        );
                    }
                    128 => o.push_str("caf\u{e9} \u{fc}ber \u{2500} "),
                    _ => {}
                }
            }
            o.push_str("\r\n");
        }
        if kinds & 32 != 0 {
            o.push_str("\x1b[?1049h\x1b[Halt screen text that is rather long\r\nxx");
        }
        o.into_bytes()
    }

    type GridDump = (
        Vec<(Row, i64, bool, bool, usize)>,
        usize,
        usize,
        usize,
        usize,
    );

    fn dump(g: &Grid) -> GridDump {
        (
            g.lines
                .iter()
                .enumerate()
                .map(|(y, l)| {
                    (
                        (*g.peek(y)).clone(),
                        l.time,
                        l.prompt,
                        l.output,
                        g.cellused(l),
                    )
                })
                .collect(),
            g.hsize,
            g.hscrolled,
            g.sx,
            g.sy,
        )
    }

    /// Differential fuzz test: >= 1,600 randomized multi-resize cases
    /// comparing lazy reflow against the eager oracle across cells, wraps,
    /// times, OSC 133 marks, `cellused`, `hsize`, `hscrolled`, cursor,
    /// `text()`, `hyperlink()`, and `entry_row()`/`capture_lines()`.
    #[test]
    fn lazy_reflow_matches_eager_oracle() {
        use vtmux_vt::Lines as _;
        let kinds_list = [1, 3, 5, 9, 17, 33, 65, 255];
        let seeds_per_kind: u64 = 200; // 8 * 200 = 1,600 multi-step cases
        let mut total_cases = 0usize;
        for &kinds in &kinds_list {
            for seed in 1..=seeds_per_kind {
                total_cases += 1;
                let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ kinds | 1);
                let w = u16::try_from(8 + r.next(40)).expect("w fits u16");
                let h = u16::try_from(3 + r.next(10)).expect("h fits u16");
                let mut t = PaneTerm::new(w, h, 5000);
                t.feed(&random_content(&mut r, kinds, u64::from(w)));
                let trim = r.next(5) == 0;
                let (mut eager, cx, cy) = Grid::clone_of(&t, usize::from(w), usize::from(h), trim);
                let (mut lazy, cx2, cy2) = Grid::clone_of(&t, usize::from(w), usize::from(h), trim);
                assert_eq!((cx, cy), (cx2, cy2));
                let y0 = usize::try_from(r.next(eager.last() as u64 + 1)).expect("fits");
                let (mut ce, mut cl) = if r.next(2) == 0 {
                    ((cx, cy), (cx, cy))
                } else {
                    ((3, y0), (3, y0))
                };
                let mut sizes = Vec::new();
                for _ in 0..4 {
                    let nw = 5 + usize::try_from(r.next(60)).expect("fits");
                    let nh = if r.next(3) == 0 {
                        2 + usize::try_from(r.next(12)).expect("fits")
                    } else {
                        eager.sy
                    };
                    sizes.push((nw, nh));
                    ce = eager.resize_keeping_eager(nw, nh, ce.0, ce.1);
                    cl = lazy.resize_keeping(nw, nh, cl.0, cl.1);
                    assert_eq!(ce, cl, "kinds={kinds} seed={seed} sizes={sizes:?}: cursor");
                    let (mut s1, mut s2) = (String::new(), String::new());
                    for y in 0..lazy.lines.len() {
                        if lazy.lines[y].part.is_some() {
                            assert!(
                                lazy.entry_row(y).is_none(),
                                "reflowed line must not expose entry_row"
                            );
                        }
                        if let Some(wr) = lazy.text(y, &mut s2) {
                            let row = lazy.peek(y);
                            s1.clear();
                            for c in &row.cells {
                                s1.push_str(if c.text.is_empty() {
                                    " "
                                } else {
                                    c.text.as_str()
                                });
                            }
                            while s1.chars().count() < lazy.sx {
                                s1.push(' ');
                            }
                            assert_eq!(
                                (&s1, row.wrapped),
                                (&s2, wr),
                                "kinds={kinds} seed={seed} sizes={sizes:?} line {y}: text()"
                            );
                        }
                        for x in [0, 2, lazy.sx.saturating_sub(1)] {
                            assert_eq!(
                                lazy.hyperlink(x, y),
                                eager.hyperlink(x, y),
                                "kinds={kinds} seed={seed} sizes={sizes:?} ({x},{y}): hyperlink()"
                            );
                        }
                    }
                }
                assert_eq!(
                    dump(&lazy),
                    dump(&eager),
                    "kinds={kinds} seed={seed} {w}x{h} -> {sizes:?}"
                );
                if seed <= 5 {
                    let opts = vtmux_vt::CaptureOpts {
                        join: true,
                        start: vtmux_vt::LineRef::Start,
                        end: vtmux_vt::LineRef::End,
                        ..vtmux_vt::CaptureOpts::default()
                    };
                    assert_eq!(
                        vtmux_vt::capture_lines(&lazy, lazy.sx(), opts),
                        vtmux_vt::capture_lines(&eager, eager.sx(), opts),
                        "kinds={kinds} seed={seed}: capture_lines"
                    );
                }
            }
        }
        assert!(total_cases >= 1000, "{total_cases}");
    }

    /// Plain unread lines stay lazy across splitting and non-splitting
    /// resizes (including `wrap_position` / `unwrap_position`), consecutive
    /// split sub-lines read their source row only once via `last_src`, and
    /// `source` is dropped once no line retains a `src`.
    #[test]
    fn lazy_reflow_keeps_no_rows_and_caches_split_source_reads() {
        let mut t = PaneTerm::new(80, 5, 2000);
        for i in 0..500 {
            t.feed(format!("line {i:04} caf\u{e9} {}", "abcdefghij".repeat(6)).as_bytes());
            t.feed(b"\r\n");
        }
        let (mut g, cx, cy) = Grid::clone_of(&t, 80, 5, false);
        assert!(g.source.is_some());
        assert_eq!(g.kept_lines(), 0);

        // Splitting resize 80 -> 40 keeps zero materialized rows.
        let (cx, cy) = g.resize_keeping(40, 5, cx, cy);
        assert_eq!(g.kept_lines(), 0);
        assert!(g.source.is_some());

        // Peeking both split halves of the same source row reads from
        // `source` only once via `last_src`.
        let before = ROWS_PEEKED.with(std::cell::Cell::get);
        let first = g.peek(0);
        let second = g.peek(1);
        assert_eq!(g.lines[0].src, g.lines[1].src);
        assert_eq!(
            ROWS_PEEKED.with(std::cell::Cell::get) - before,
            1,
            "consecutive split pieces must share one source read"
        );
        assert!(first.wrapped);
        assert!(!second.wrapped);
        drop((first, second));

        // Non-ASCII UTF-8 `text()` works on split pieces too.
        let mut s = String::new();
        assert_eq!(g.text(0, &mut s), Some(true));
        assert!(s.contains("caf\u{e9}"));
        assert_eq!(s.chars().count(), 40);
        assert_eq!(g.text(1, &mut s), Some(false));
        assert_eq!(s.chars().count(), 40);

        // Widening resize 40 -> 80 joins every wrapped pair; with `trim`
        // there is no trailing blank line left unread, so `source` is
        // dropped automatically once no line retains a `src`.
        let (mut g_trim, tcx, tcy) = Grid::clone_of(&t, 80, 5, true);
        let (tcx, tcy) = g_trim.resize_keeping(40, 5, tcx, tcy);
        assert!(g_trim.source.is_some());
        let _ = g_trim.resize_keeping(80, 5, tcx, tcy);
        assert!(
            g_trim.lines.iter().all(|l| l.src.is_none()),
            "all lines joined"
        );
        assert!(g_trim.source.is_none(), "source dropped once unused");
        let _ = (cx, cy);

        // `read_all()` also drops `self.source`.
        let (mut g2, _, _) = Grid::clone_of(&t, 80, 5, false);
        assert!(g2.source.is_some());
        g2.read_all();
        assert!(g2.source.is_none());
    }

    /// A grid restored by live-upgrade (`Grid::import`, which has `source: None`)
    /// must clear restored `used` and `links` on width resize just like a
    /// directly cloned grid.
    #[test]
    fn imported_grid_clears_used_and_links_on_width_resize() {
        // 10 -> 40 join: trailing spaces and `cellused` must match direct reflow.
        let mut t1 = PaneTerm::new(10, 4, 100);
        t1.feed(b"0123456789abcde   \r\nnext");
        let (mut direct_join, cx1, cy1) = Grid::clone_of(&t1, 10, 4, false);
        let (imported_join, _, _) = Grid::clone_of(&t1, 10, 4, false);
        let (rows1, hsize1, scrolled1, sx1, sy1) = imported_join.export();
        let mut imported_join = Grid::import(&rows1, (hsize1, scrolled1, sx1, sy1), &t1);
        let _ = direct_join.resize_keeping(40, 4, cx1, cy1);
        let _ = imported_join.resize_keeping(40, 4, cx1, cy1);
        assert_eq!(
            imported_join.cellused(&imported_join.lines[0]),
            direct_join.cellused(&direct_join.lines[0]),
        );
        let opts = vtmux_vt::CaptureOpts {
            start: vtmux_vt::LineRef::Start,
            end: vtmux_vt::LineRef::End,
            join: true,
            ..vtmux_vt::CaptureOpts::default()
        };
        assert_eq!(
            vtmux_vt::capture_lines(&imported_join, 40, opts),
            vtmux_vt::capture_lines(&direct_join, 40, opts),
        );
        assert_eq!(
            imported_join.export().0[0].cells_used,
            direct_join.export().0[0].cells_used,
        );

        // 40 -> 10 split: `cellused` is recomputed and hyperlinks are cleared.
        let mut t2 = PaneTerm::new(40, 4, 100);
        t2.feed(b"0123456789abcdefghij\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\tail");
        let (mut direct_split, cx2, cy2) = Grid::clone_of(&t2, 40, 4, false);
        let (imported_split, _, _) = Grid::clone_of(&t2, 40, 4, false);
        let (rows2, hsize2, scrolled2, sx2, sy2) = imported_split.export();
        let mut imported_split = Grid::import(&rows2, (hsize2, scrolled2, sx2, sy2), &t2);
        let _ = direct_split.resize_keeping(10, 4, cx2, cy2);
        let _ = imported_split.resize_keeping(10, 4, cx2, cy2);
        for y in 0..direct_split.lines.len() {
            assert_eq!(
                imported_split.cellused(&imported_split.lines[y]),
                direct_split.cellused(&direct_split.lines[y]),
            );
            for x in 0..10 {
                assert_eq!(imported_split.hyperlink(x, y), direct_split.hyperlink(x, y));
            }
        }
    }
}
