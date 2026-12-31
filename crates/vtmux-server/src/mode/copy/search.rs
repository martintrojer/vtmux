//! Copy mode search (window-copy.c:4017-5128): plain and regular expression
//! matching over the copy's grid, the jump to a match, and the marks that
//! highlight the matches in view.

use std::time::{Duration, Instant};

use vtmux_core::regex::Regex;
use vtmux_vt::{Cell, CellText, Row};

use super::super::grid::{Grid, RowRef};
use super::{CopyMode, Env};

/// `WINDOW_COPY_SEARCH_TIMEOUT`: a search taking longer gives up.
const SEARCH_TIMEOUT: Duration = Duration::from_millis(10_000);
/// `WINDOW_COPY_SEARCH_ALL_TIMEOUT`: marking all of history taking longer
/// marks only the lines in view.
const SEARCH_ALL_TIMEOUT: Duration = Duration::from_millis(200);
/// `WINDOW_COPY_SEARCH_MAX_LINE`: how far a regular expression follows
/// wrapped lines.
const SEARCH_MAX_LINE: usize = 2000;
/// Maximum rows batched into a single `Vec<RowRef>` for non-plain literal
/// wrapped lines before falling back to per-row scanning with deadline checks.
const SEARCH_NON_PLAIN_BATCH_ROWS: usize = 256;

/// Why a search marking pass stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadlineHit {
    /// Exceeded `SEARCH_TIMEOUT` (10 s): abort and clear marks.
    Timeout,
    /// Exceeded `SEARCH_ALL_TIMEOUT` (200 ms): mark visible lines only.
    Stopped,
}

/// Time bounds enforced across and within logical lines during `search_marks`.
#[derive(Clone, Copy)]
struct SearchDeadline {
    timeout_at: Instant,
    stop_at: Option<Instant>,
}

impl SearchDeadline {
    fn check(self) -> Option<DeadlineHit> {
        let now = Instant::now();
        if now > self.timeout_at {
            return Some(DeadlineHit::Timeout);
        }
        if self.stop_at.is_some_and(|s| now > s) {
            return Some(DeadlineHit::Stopped);
        }
        None
    }
}

/// Optional limits for [`LogicalLine::load_from_bounded`].
#[derive(Clone, Copy, Default)]
struct LoadLimits {
    max_cells: Option<usize>,
    max_non_plain_rows: Option<usize>,
    deadline: Option<SearchDeadline>,
}

/// Outcome of loading a logical line forward from `start_y`.
enum LoadOutcome {
    Complete(usize),
    ExceedsCellLimit,
    ExceedsNonPlainLimit,
    Deadline(DeadlineHit),
}

/// Outcome of loading a logical line backward from `cur_y`.
enum RevLoad {
    Complete(usize),
    ExceedsCellLimit,
}

/// Whether a regex must be evaluated per physical row rather than across a
/// whole logical line: patterns with start/word-boundary anchors, capture
/// groups or backreferences (which can hit NFA capture-walk dead-ends or
/// backreference step limits on one row while matching a later row), or
/// patterns that can match the empty string (tmux skips an empty match for
/// one row and tries the next row).
fn regex_needs_per_row(re: &Regex) -> bool {
    re.has_start_anchor() || re.has_captures() || !matches!(re.span_with("", false), Ok(None))
}

/// Which way the last search went (`searchtype`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchKind {
    #[default]
    Off,
    Up,
    Down,
}

/// The search state (`data->search*`).
#[allow(clippy::struct_excessive_bools)] // tmux's independent flags
#[derive(Clone, Debug, Default)]
pub struct Search {
    pub kind: SearchKind,
    /// The next `search-again` is a regular expression (`searchregex`).
    pub regex: bool,
    /// `searchstr`.
    pub string: Option<String>,
    /// The last search went down (`searchdirection`).
    pub down: bool,
    /// Where an incremental search started: cursor and offset (`searchx`,
    /// `searchy`, `searcho`).
    pub origin: Option<(usize, usize, usize)>,
    /// The next search marks all of history (`searchall`).
    pub all: bool,
    /// One mark per cell in view, 0 for none, else the match's generation
    /// (`searchmark`, `searchgen`).
    pub marks: Option<Vec<u8>>,
    pub generation: u8,
    /// `searchcount`, -1 for unknown, and `searchmore`.
    pub count: i64,
    pub more: bool,
    /// `data->timeout`.
    pub timeout: bool,
    /// The cursor and offset a forward search left when it wrapped past the
    /// end of the grid to a cell above the view, the grid's first: the next
    /// search starts there ([`CopyMode::set_grid_cursor`]).
    pub past_end: Option<(usize, usize, usize)>,
}

/// The search string written into a one-line screen (`screen_write_nputs`):
/// a cell per character, a padding cell after a wide one.
pub(super) struct Pattern {
    cells: Vec<(String, u8)>,
    /// The string read back from those cells (`window_copy_stringify`).
    text: String,
    /// `window_copy_is_lowercase`: match ignoring case.
    cis: bool,
    /// The bytes of `text` when every cell is one character of one column
    /// other than a tab, and there is at least one: the pattern a line
    /// read as text ([`Grid::text`]) is searched for in.
    bytes: Option<Vec<u8>>,
}

impl Pattern {
    fn new(s: &str) -> Self {
        let mut cells: Vec<(String, u8)> = Vec::new();
        for c in s.chars() {
            if c.is_ascii() {
                // Only tabs and printable characters are written.
                if c == '\t' || (' '..='~').contains(&c) {
                    cells.push((c.to_string(), 1));
                }
                continue;
            }
            match vtmux_core::width::char_width(c) {
                0 => {
                    if let Some(last) = cells.iter_mut().rev().find(|(_, w)| *w != 0) {
                        last.0.push(c);
                    }
                }
                w => {
                    cells.push((c.to_string(), w));
                    if w == 2 {
                        cells.push((String::new(), 0));
                    }
                }
            }
        }
        let text: String = cells.iter().map(|(t, _)| t.as_str()).collect();
        let narrow = !cells.is_empty()
            && cells.iter().all(|(t, w)| {
                let mut chars = t.chars();
                *w == 1 && chars.next().is_some_and(|c| c != '\t') && chars.next().is_none()
            });
        Self {
            bytes: narrow.then(|| text.clone().into_bytes()),
            cells,
            text,
            cis: is_lowercase(s),
        }
    }

    /// Whether a line read as text ([`Grid::text`], every cell one
    /// character of one column or a blank; `ascii` when every one is
    /// ASCII) cannot hold this pattern as plain text: some cell of it is a
    /// tab, a padding cell or a cluster, or, in an ASCII line, a character
    /// past ASCII, which such a line has no cell to match
    /// (`window_copy_search_compare`).
    fn never_in_text(&self, ascii: bool) -> bool {
        !self.cells.is_empty() && self.bytes.as_ref().is_none_or(|b| ascii && !b.is_ascii())
    }

    /// `regcomp(REG_EXTENDED)`, `REG_ICASE` when matching ignoring case.
    fn regex(&self) -> Option<Regex> {
        Regex::new(&self.text, self.cis).ok()
    }
}

/// A cell's string and width as `window_copy_cellstring` gives them: a
/// space for a blank or past the line's end, `\t` for a TAB cell, nothing
/// for padding.
fn cell_data(cell: Option<&Cell>) -> (&str, u8) {
    match cell {
        None => (" ", 1),
        Some(c) if c.width == 0 => ("", 0),
        Some(c) if c.tab => ("\t", c.width),
        Some(c) if c.text.is_empty() => (" ", 1),
        Some(c) => (&c.text, c.width),
    }
}

/// `window_copy_is_lowercase` (window-copy.c:4509-4518): `*ptr !=
/// tolower((u_char)*ptr)` compares a `char`, which is signed on x86-64 and
/// on macOS, with an unsigned value, so a byte past ASCII is never equal to
/// itself and a search string with a character past ASCII is matched with
/// case (`é+` does not match `É`).
fn is_lowercase(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase())
}

/// Tests turn the paths that read a line's text, not its cells, off to
/// compare them with the cell path.
fn text_paths_off() -> bool {
    #[cfg(test)]
    return tests::NO_TEXT.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

/// Find the first byte offset in `lo..=hi_start` where `needle` matches
/// `hay`, ignoring ASCII case when `cis` (`needle` is guaranteed lowercase
/// ASCII when `cis` is true).
fn find_bytes_fwd(
    hay: &[u8],
    needle: &[u8],
    cis: bool,
    lo: usize,
    hi_start: usize,
) -> Option<usize> {
    let max_start = hay.len().checked_sub(needle.len())?.min(hi_start);
    if lo > max_start || needle.is_empty() {
        return None;
    }
    let first = needle[0];
    if cis {
        let mut i = lo;
        if first.is_ascii_lowercase() {
            while i <= max_start {
                let rel = hay[i..=max_start]
                    .iter()
                    .position(|&b| (b | 0x20) == first)?;
                i += rel;
                if hay[i..i + needle.len()]
                    .iter()
                    .zip(needle)
                    .all(|(&c, &p)| c.to_ascii_lowercase() == p)
                {
                    return Some(i);
                }
                i += 1;
            }
        } else {
            while i <= max_start {
                let rel = hay[i..=max_start].iter().position(|&b| b == first)?;
                i += rel;
                if hay[i..i + needle.len()]
                    .iter()
                    .zip(needle)
                    .all(|(&c, &p)| c.to_ascii_lowercase() == p)
                {
                    return Some(i);
                }
                i += 1;
            }
        }
        None
    } else {
        let mut i = lo;
        while i <= max_start {
            let rel = hay[i..=max_start].iter().position(|&b| b == first)?;
            i += rel;
            if &hay[i..i + needle.len()] == needle {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

/// Find the last byte offset in `lo..=hi_start` where `needle` matches
/// `hay`, ignoring ASCII case when `cis`.
fn find_bytes_rev(
    hay: &[u8],
    needle: &[u8],
    cis: bool,
    lo: usize,
    hi_start: usize,
) -> Option<usize> {
    let max_start = hay.len().checked_sub(needle.len())?.min(hi_start);
    if lo > max_start || needle.is_empty() {
        return None;
    }
    let first = needle[0];
    if cis {
        let mut hi = max_start;
        if first.is_ascii_lowercase() {
            loop {
                let rel = hay[lo..=hi].iter().rposition(|&b| (b | 0x20) == first)?;
                let i = lo + rel;
                if hay[i..i + needle.len()]
                    .iter()
                    .zip(needle)
                    .all(|(&c, &p)| c.to_ascii_lowercase() == p)
                {
                    return Some(i);
                }
                if i == lo {
                    return None;
                }
                hi = i - 1;
            }
        }
        loop {
            let rel = hay[lo..=hi].iter().rposition(|&b| b == first)?;
            let i = lo + rel;
            if hay[i..i + needle.len()]
                .iter()
                .zip(needle)
                .all(|(&c, &p)| c.to_ascii_lowercase() == p)
            {
                return Some(i);
            }
            if i == lo {
                return None;
            }
            hi = i - 1;
        }
    }
    let mut hi = max_start;
    loop {
        let rel = hay[lo..=hi].iter().rposition(|&b| b == first)?;
        let i = lo + rel;
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        if i == lo {
            return None;
        }
        hi = i - 1;
    }
}

/// One logical line (one physical row, or several joined by `wrapped`)
/// loaded once into a reusable buffer with exact cell-to-byte mapping.
struct LogicalLine {
    start_y: usize,
    end_y: usize,
    text: String,
    /// True iff every physical row in `start_y..=end_y` was read via
    /// [`Grid::text`] (every cell is 1 char of 1 column).
    all_plain_text: bool,
    /// True iff `all_plain_text` and `text.len() == ncells` (1 byte/cell).
    all_ascii: bool,
    /// Byte offset in `text` where each cell `0..ncells` starts. Empty when
    /// `all_ascii` is true, and populated lazily when `all_plain_text &&
    /// !all_ascii`.
    cell_offsets: Vec<usize>,
    row_buf: String,
}

impl LogicalLine {
    fn new() -> Self {
        Self {
            start_y: 0,
            end_y: 0,
            text: String::new(),
            all_plain_text: false,
            all_ascii: false,
            cell_offsets: Vec::new(),
            row_buf: String::new(),
        }
    }

    /// Load physical rows `start_y..=end_y` once into `self`. When
    /// `!need_text` (literal search), stops building `text` as soon as a
    /// non-plain row is encountered so the caller can read rows once.
    fn load(
        &mut self,
        grid: &Grid,
        start_y: usize,
        end_y: usize,
        skip_text: bool,
        need_text: bool,
    ) {
        let sx = grid.sx();
        self.start_y = start_y;
        self.end_y = end_y;
        self.text.clear();
        self.cell_offsets.clear();
        self.all_plain_text = true;

        for y in start_y..=end_y {
            let base_byte = self.text.len();
            if y == start_y && skip_text && grid.text(y, &mut self.text).is_some() {
                // Read directly into `self.text` with zero copy.
            } else if skip_text && grid.text(y, &mut self.row_buf).is_some() {
                self.text.push_str(&self.row_buf);
                if !self.all_plain_text {
                    for (b, _) in self.row_buf.char_indices() {
                        self.cell_offsets.push(base_byte + b);
                    }
                }
            } else {
                if !need_text {
                    self.all_plain_text = false;
                    self.all_ascii = false;
                    return;
                }
                if self.all_plain_text {
                    self.all_plain_text = false;
                    if base_byte > 0 {
                        self.cell_offsets.reserve((end_y - start_y + 1) * sx);
                        if base_byte == (y - start_y) * sx {
                            self.cell_offsets.extend(0..base_byte);
                        } else {
                            self.cell_offsets
                                .extend(self.text.char_indices().map(|(b, _)| b));
                        }
                    }
                }
                let row = grid.peek(y);
                for x in 0..sx {
                    self.cell_offsets.push(self.text.len());
                    self.text.push_str(cell_data(row.cells.get(x)).0);
                }
            }
        }
        self.all_ascii = self.all_plain_text && self.text.len() == (end_y - start_y + 1) * sx;
    }

    /// Load the logical line starting at `start_y`, following `wrapped` up to
    /// `max_y` (inclusive). Returns `end_y`.
    fn load_from(
        &mut self,
        grid: &Grid,
        start_y: usize,
        max_y: usize,
        skip_text: bool,
        need_text: bool,
    ) -> usize {
        match self.load_from_bounded(
            grid,
            start_y,
            max_y,
            skip_text,
            need_text,
            LoadLimits::default(),
        ) {
            LoadOutcome::Complete(end_y) => end_y,
            LoadOutcome::ExceedsCellLimit
            | LoadOutcome::ExceedsNonPlainLimit
            | LoadOutcome::Deadline(_) => unreachable!("unbounded load"),
        }
    }

    /// Load the logical line starting at `start_y`, enforcing optional cell,
    /// non-plain row, and wall-clock deadline limits during loading.
    fn load_from_bounded(
        &mut self,
        grid: &Grid,
        start_y: usize,
        max_y: usize,
        skip_text: bool,
        need_text: bool,
        limits: LoadLimits,
    ) -> LoadOutcome {
        let sx = grid.sx();
        self.start_y = start_y;
        self.text.clear();
        self.cell_offsets.clear();
        self.all_plain_text = true;

        let mut y = start_y;
        let mut rows_loaded = 0usize;
        loop {
            if let Some(limit) = limits.max_cells
                && (y - start_y + 1) * sx > limit
            {
                return LoadOutcome::ExceedsCellLimit;
            }
            if rows_loaded > 0
                && rows_loaded.is_multiple_of(64)
                && let Some(dl) = limits.deadline
                && let Some(hit) = dl.check()
            {
                return LoadOutcome::Deadline(hit);
            }
            let base_byte = self.text.len();
            let wrapped = if y == start_y
                && skip_text
                && let Some(w) = grid.text(y, &mut self.text)
            {
                w
            } else if skip_text && let Some(w) = grid.text(y, &mut self.row_buf) {
                self.text.push_str(&self.row_buf);
                if !self.all_plain_text {
                    for (b, _) in self.row_buf.char_indices() {
                        self.cell_offsets.push(base_byte + b);
                    }
                }
                w
            } else {
                if !need_text {
                    self.all_plain_text = false;
                    self.all_ascii = false;
                    if let Some(max_np) = limits.max_non_plain_rows
                        && y - start_y >= max_np
                    {
                        return LoadOutcome::ExceedsNonPlainLimit;
                    }
                    while y < max_y && grid.is_wrapped(y) {
                        y += 1;
                        if let Some(max_np) = limits.max_non_plain_rows
                            && y - start_y >= max_np
                        {
                            return LoadOutcome::ExceedsNonPlainLimit;
                        }
                        if (y - start_y).is_multiple_of(64)
                            && let Some(dl) = limits.deadline
                            && let Some(hit) = dl.check()
                        {
                            return LoadOutcome::Deadline(hit);
                        }
                    }
                    self.end_y = y;
                    return LoadOutcome::Complete(y);
                }
                if self.all_plain_text {
                    self.all_plain_text = false;
                    if base_byte > 0 {
                        if base_byte == (y - start_y) * sx {
                            self.cell_offsets.extend(0..base_byte);
                        } else {
                            self.cell_offsets
                                .extend(self.text.char_indices().map(|(b, _)| b));
                        }
                    }
                }
                let row = grid.peek(y);
                for x in 0..sx {
                    self.cell_offsets.push(self.text.len());
                    self.text.push_str(cell_data(row.cells.get(x)).0);
                }
                row.wrapped
            };
            rows_loaded += 1;
            if !wrapped || y >= max_y {
                self.end_y = y;
                break;
            }
            y += 1;
        }
        self.all_ascii = self.all_plain_text && self.text.len() == (self.end_y - start_y + 1) * sx;
        LoadOutcome::Complete(self.end_y)
    }

    /// True iff the very last cell of this loaded logical line is a padding
    /// cell (a wide character sitting in the last two columns of `end_y`).
    fn has_trailing_padding(&self) -> bool {
        !self.all_plain_text && self.cell_offsets.last() == Some(&self.text.len())
    }

    /// Exact tmux `window_copy_cstrtocellpos` lookup used only when
    /// [`Self::has_trailing_padding`] is true, preserving exact tmux 3.8a
    /// parity on trailing wide characters in the last column.
    fn cell_of_exact(&self, min_cell: usize, byte_pos: usize) -> usize {
        let ncells = self.cell_offsets.len();
        let bytes = self.text.as_bytes();
        let s = &bytes[byte_pos..];
        for cell in min_cell..ncells {
            let mut pos = 0;
            let mut matched = true;
            for c in cell..ncells {
                if pos >= s.len() {
                    matched = false;
                    break;
                }
                let start = self.cell_offsets[c];
                let end = self.cell_offsets.get(c + 1).copied().unwrap_or(bytes.len());
                let d = &bytes[start..end];
                let n = if d.len() == 1 {
                    1
                } else {
                    d.len().min(s.len() - pos)
                };
                if s[pos..pos + n] != d[..n] {
                    matched = false;
                    break;
                }
                pos += n;
            }
            if matched {
                return cell;
            }
        }
        ncells
    }

    fn ensure_cell_offsets(&mut self) {
        if !self.all_ascii && self.cell_offsets.is_empty() {
            self.cell_offsets
                .extend(self.text.char_indices().map(|(b, _)| b));
        }
    }

    fn cell_to_byte(&mut self, cell: usize) -> usize {
        if cell == 0 {
            return 0;
        }
        if self.all_ascii {
            return cell.min(self.text.len());
        }
        self.ensure_cell_offsets();
        self.cell_offsets
            .get(cell)
            .copied()
            .unwrap_or(self.text.len())
    }

    /// Cell index (at or after `min_cell`) where a match starting at
    /// `byte_pos` begins. Matches tmux's `window_copy_cstrtocellpos` for
    /// padding cells immediately preceding a match, while handling byte
    /// positions inside multi-byte combining clusters without misaligning.
    fn byte_to_start_cell_from(&mut self, min_cell: usize, byte_pos: usize) -> usize {
        if self.all_ascii {
            return byte_pos.max(min_cell).min(self.text.len());
        }
        self.ensure_cell_offsets();
        if self.has_trailing_padding() {
            return self.cell_of_exact(min_cell, byte_pos);
        }
        if byte_pos >= self.text.len() {
            return self.cell_offsets.len();
        }
        let slice = &self.cell_offsets[min_cell..];
        let rel = slice.partition_point(|&off| off < byte_pos);
        let idx = min_cell + rel;
        if rel > 0 && self.cell_offsets.get(idx).copied() != Some(byte_pos) {
            idx - 1
        } else {
            idx
        }
    }

    /// Exclusive end cell index (at or after `min_cell`) for a match ending
    /// at `byte_pos`.
    fn byte_to_end_cell_from(&mut self, min_cell: usize, byte_pos: usize) -> usize {
        if self.all_ascii {
            return byte_pos.max(min_cell).min(self.text.len());
        }
        self.ensure_cell_offsets();
        if self.has_trailing_padding() {
            return self.cell_of_exact(min_cell, byte_pos);
        }
        if byte_pos >= self.text.len() {
            return self.cell_offsets.len();
        }
        min_cell + self.cell_offsets[min_cell..].partition_point(|&off| off < byte_pos)
    }

    /// Last regex match starting in `first..last` on relative row `row_idx`
    /// of this logical line, returning `(start_x, width)`.
    fn search_rl_regex_on_row(
        &mut self,
        re: &Regex,
        row_idx: usize,
        first: usize,
        last: usize,
        sx: usize,
    ) -> Option<(usize, usize)> {
        if first >= last {
            return None;
        }
        let row_base = row_idx * sx;
        let limit = row_base + last;
        let mut pos_cell = row_base + first;
        let mut pos_byte = self.cell_to_byte(pos_cell);
        let not_bol = first != 0;
        let trailing_pad = self.has_trailing_padding();
        let mut save: Option<(usize, usize)> = None;
        while let Ok(Some(range)) = re.span_with(&self.text[pos_byte..], not_bol) {
            if range.is_empty() {
                break;
            }
            let start_cell = self.byte_to_start_cell_from(pos_cell, pos_byte + range.start);
            if start_cell >= limit {
                break;
            }
            let end_cell = self.byte_to_end_cell_from(start_cell, pos_byte + range.end);
            let width = end_cell - start_cell;
            if end_cell >= limit {
                return Some((start_cell - row_base, width));
            }
            save = (width > 0).then_some((start_cell - row_base, width));
            pos_cell = end_cell;
            pos_byte = if trailing_pad {
                pos_byte + range.end
            } else {
                self.cell_to_byte(pos_cell)
            };
        }
        save
    }

    /// Forward regex jump on this logical line for matches starting in
    /// `min_cell..=max_cell`.
    fn search_fwd_regex(
        &mut self,
        re: &Regex,
        per_row: bool,
        min_cell: usize,
        max_cell: usize,
        sx: usize,
    ) -> Option<(usize, usize)> {
        let per_row = per_row || self.has_trailing_padding();
        if !per_row {
            let start_byte = self.cell_to_byte(min_cell);
            let range = re
                .span_with(&self.text[start_byte..], !min_cell.is_multiple_of(sx))
                .ok()??;
            if range.is_empty() {
                return None;
            }
            let start_cell = self.byte_to_start_cell_from(min_cell, start_byte + range.start);
            return (start_cell <= max_cell)
                .then(|| (start_cell % sx, self.start_y + start_cell / sx));
        }
        let first_row = min_cell / sx;
        let last_row = max_cell / sx;
        for row_idx in first_row..=last_row {
            let row_first = if row_idx == first_row {
                min_cell % sx
            } else {
                0
            };
            let start_cell = row_idx * sx + row_first;
            let start_byte = self.cell_to_byte(start_cell);
            let Ok(Some(range)) = re.span_with(&self.text[start_byte..], row_first != 0) else {
                continue;
            };
            if range.is_empty() {
                continue;
            }
            let found_cell = self.byte_to_start_cell_from(start_cell, start_byte + range.start);
            if found_cell / sx == row_idx && found_cell <= max_cell {
                return Some((found_cell % sx, self.start_y + row_idx));
            }
        }
        None
    }

    /// Backward regex jump on this logical line for matches starting in
    /// `0..=max_cell` (including `search_back_overlap` semantics).
    fn search_rev_regex(
        &mut self,
        re: &Regex,
        per_row: bool,
        max_cell: usize,
        sx: usize,
    ) -> Option<(usize, usize)> {
        let per_row = per_row || self.has_trailing_padding();
        if !per_row {
            let mut pos_cell = 0;
            let mut pos_byte = 0;
            let mut best: Option<(usize, usize)> = None;
            let mut last_match: Option<(usize, usize)> = None;
            while let Ok(Some(range)) = re.span_with(&self.text[pos_byte..], false) {
                if range.is_empty() {
                    break;
                }
                let start_cell = self.byte_to_start_cell_from(pos_cell, pos_byte + range.start);
                if start_cell > max_cell {
                    break;
                }
                let end_cell = self.byte_to_end_cell_from(start_cell, pos_byte + range.end);
                let start_row = start_cell / sx;
                // `search_back_overlap` only steps back to `start_row - 1`
                // when the immediately preceding row's last match (including
                // suppressed overlaps) ends at the exact same cell.
                let is_overlap = start_cell.is_multiple_of(sx)
                    && start_row > 0
                    && last_match.is_some_and(|(prev_row, prev_end)| {
                        prev_row + 1 == start_row && prev_end == end_cell
                    });
                if !is_overlap {
                    best = Some((start_cell, end_cell));
                }
                last_match = Some((start_row, end_cell));
                let next_row_cell = (start_row + 1) * sx;
                if end_cell > next_row_cell && next_row_cell <= max_cell {
                    pos_cell = next_row_cell;
                    pos_byte = self.cell_to_byte(pos_cell);
                } else if end_cell > max_cell {
                    break;
                } else {
                    pos_cell = end_cell;
                    pos_byte = self.cell_to_byte(pos_cell);
                }
            }
            return best.map(|(c, _)| (c % sx, self.start_y + c / sx));
        }
        let last_row = max_cell / sx;
        for row_idx in (0..=last_row).rev() {
            let row_last = if row_idx == last_row {
                max_cell % sx + 1
            } else {
                sx
            };
            let Some((mut px, width)) = self.search_rl_regex_on_row(re, row_idx, 0, row_last, sx)
            else {
                continue;
            };
            let old_end = row_idx * sx + px + width;
            let mut best_row = row_idx;
            let mut best_x = px;
            let mut cur_row = row_idx;
            let mut cur_end = old_end;
            while px == 0 && cur_row > 0 && cur_end == old_end {
                cur_row -= 1;
                let Some((x, w)) = self.search_rl_regex_on_row(re, cur_row, 0, sx, sx) else {
                    break;
                };
                px = x;
                cur_end = cur_row * sx + x + w;
                if cur_end == old_end {
                    best_x = px;
                    best_row = cur_row;
                }
            }
            return Some((best_x, self.start_y + best_row));
        }
        None
    }

    /// Plain-text jump on an `all_plain_text` logical line for matches
    /// starting in `min_cell..=max_cell`.
    fn search_plain_text(
        &mut self,
        pat_bytes: &[u8],
        cis: bool,
        min_cell: usize,
        max_cell: usize,
        rev: bool,
        sx: usize,
    ) -> Option<(usize, usize)> {
        let lo = self.cell_to_byte(min_cell);
        let hi = self.cell_to_byte(max_cell);
        let found_byte = if rev {
            find_bytes_rev(self.text.as_bytes(), pat_bytes, cis, lo, hi)?
        } else {
            find_bytes_fwd(self.text.as_bytes(), pat_bytes, cis, lo, hi)?
        };
        let cell = if self.all_ascii {
            found_byte
        } else {
            self.byte_to_start_cell_from(min_cell, found_byte)
        };
        Some((cell % sx, self.start_y + cell / sx))
    }
}

/// `window_copy_search_compare` against an already-fetched [`Row`].
fn compare_row(row: &Row, x: usize, (text, width): &(String, u8), cis: bool) -> bool {
    let cell = row.cells.get(x);
    if text == "\t" && cell.is_some_and(|c| c.tab) {
        return true;
    }
    let (d, w) = match cell {
        Some(c) if c.width != 0 && c.tab => (c.text.as_str(), c.width),
        _ => cell_data(cell),
    };
    if d.len() != text.len() || w != *width {
        return false;
    }
    if cis && d.len() == 1 {
        return d.as_bytes()[0].to_ascii_lowercase() == text.as_bytes()[0];
    }
    d == text
}

/// Whether `pat` matches at column `ax` of `rows[row_idx]`, following
/// `wrapped` lines without re-peeking from [`Grid`].
fn matches_at_rows(
    rows: &[RowRef<'_>],
    sx: usize,
    pat: &Pattern,
    ax: usize,
    row_idx: usize,
) -> bool {
    let mut padding = 0;
    for (bx, cell) in pat.cells.iter().enumerate() {
        let (mut px, mut y) = (ax + bx + padding, row_idx);
        while px >= sx && y + 1 < rows.len() && rows[y].wrapped {
            px -= sx;
            y += 1;
        }
        if px - padding.min(px) >= sx {
            return false;
        }
        if let Some(c) = rows[y].cells.get(px)
            && c.tab
        {
            padding += usize::from(c.width) - 1;
        }
        if !compare_row(&rows[y], px, cell, pat.cis) {
            return false;
        }
    }
    true
}

/// tmux's `"^$*+()?[].\\"`: a search with none of these is plain text.
fn has_regex_chars(s: &str) -> bool {
    s.chars().any(|c| "^$*+()?[].\\".contains(c))
}

/// Reusable buffers for [`Grid::load_rev_unwrapped`].
#[derive(Default)]
struct RevScratch {
    pending_y: Option<usize>,
    pending_buf: String,
    rev_buf: String,
    rev_lens: Vec<usize>,
}

impl Grid {
    #[must_use]
    pub fn sy(&self) -> usize {
        self.last() + 1 - self.hsize()
    }

    /// [`cell_data`] of the cell at `(x, y)`.
    fn data(&self, x: usize, y: usize) -> (CellText, u8) {
        let row = self.peek(y);
        let (text, width) = cell_data(row.cells.get(x));
        (text.into(), width)
    }

    /// Whether `pat` matches at column `ax` of line `py`, following wrapped
    /// lines. A TAB cell in the text shifts the columns after it by the
    /// padding it brings (`window_copy_search_lr`).
    fn matches_at(&self, pat: &Pattern, ax: usize, py: usize) -> bool {
        let (sx, endline) = (self.sx(), self.last());
        let mut padding = 0;
        for (bx, cell) in pat.cells.iter().enumerate() {
            let (mut px, mut y) = (ax + bx + padding, py);
            while px >= sx && y < endline && self.peek(y).wrapped {
                px -= sx;
                y += 1;
            }
            if px - padding.min(px) >= sx {
                return false;
            }
            let row = self.peek(y);
            if let Some(c) = row.cells.get(px)
                && c.tab
            {
                padding += usize::from(c.width) - 1;
            }
            if !compare_row(&row, px, cell, pat.cis) {
                return false;
            }
        }
        true
    }

    /// `window_copy_search_lr`: the first match starting in
    /// `first..last` of line `py`.
    fn search_lr(&self, pat: &Pattern, py: usize, first: usize, last: usize) -> Option<usize> {
        (first..last).find(|&ax| self.matches_at(pat, ax, py))
    }

    /// `window_copy_search_rl`: the last one.
    fn search_rl(&self, pat: &Pattern, py: usize, first: usize, last: usize) -> Option<usize> {
        (first..last).rev().find(|&ax| self.matches_at(pat, ax, py))
    }

    /// `window_copy_search_lr_regex`: the first match starting in
    /// `first..last` of line `py`, and its width.
    fn search_lr_regex(
        &self,
        re: &Regex,
        py: usize,
        first: usize,
        last: usize,
    ) -> Option<(usize, usize)> {
        if first >= last || py > self.last() {
            return None;
        }
        let sx = self.sx();
        let max_rows = (SEARCH_MAX_LINE + first).div_ceil(sx).max(1);
        let max_y = self.last().min(py + max_rows - 1);
        let mut line = LogicalLine::new();
        line.load_from(self, py, max_y, !text_paths_off(), true);
        let start_byte = line.cell_to_byte(first);
        let range = re.span_with(&line.text[start_byte..], first != 0).ok()??;
        if range.is_empty() {
            return None;
        }
        let start_cell = line.byte_to_start_cell_from(first, start_byte + range.start);
        if start_cell >= last {
            return None;
        }
        let end_cell = line.byte_to_end_cell_from(start_cell, start_byte + range.end);
        Some((start_cell, end_cell - start_cell))
    }

    /// `window_copy_search_rl_regex` and `window_copy_last_regex`: the last
    /// match starting in `first..last` of line `py`, and its width. As
    /// tmux, every match after the first is looked for with the first's
    /// `REG_NOTBOL`.
    fn search_rl_regex(
        &self,
        re: &Regex,
        py: usize,
        first: usize,
        last: usize,
    ) -> Option<(usize, usize)> {
        if first >= last || py > self.last() {
            return None;
        }
        let sx = self.sx();
        let max_rows = (SEARCH_MAX_LINE + first).div_ceil(sx).max(1);
        let max_y = self.last().min(py + max_rows - 1);
        let mut line = LogicalLine::new();
        line.load_from(self, py, max_y, !text_paths_off(), true);
        line.search_rl_regex_on_row(re, 0, first, last, sx)
    }

    /// `window_copy_search_back_overlap`: a match found backwards at the
    /// start of a wrapped line may begin on the lines before; `(px, sx)`
    /// and `py` (one past the line) move to its start.
    fn search_back_overlap(
        &self,
        re: &Regex,
        (px0, sx0): (usize, usize),
        py0: usize,
        endline: usize,
    ) -> (usize, usize) {
        let sx = self.sx();
        let wrap = |mut x: usize, mut y: usize| {
            while x > sx - 1 {
                x -= sx;
                y += 1;
            }
            (x, y)
        };
        let old = wrap(px0 + sx0, py0 - 1);
        let (mut ppx, mut ppy) = (px0, py0);
        let (mut px, mut py, mut end) = (px0, py0, old);
        while px == 0 && py - 1 > endline && self.is_wrapped(py - 2) && end == old {
            py -= 1;
            let Some((x, w)) = self.search_rl_regex(re, py - 1, 0, sx) else {
                break;
            };
            px = x;
            end = wrap(x + w, py - 1);
            if end == old {
                (ppx, ppy) = (px, py);
            }
        }
        (ppx, ppy)
    }

    /// `window_copy_search_jump` without the jump: where the search for
    /// `pat` from `(fx, fy)` towards `endline` finds a match, wrapping
    /// round the grid once if `wrap`.
    fn search_from(
        &self,
        pat: &Pattern,
        re: Option<&Regex>,
        (fx, fy): (usize, usize),
        endline: usize,
        wrap: bool,
        down: bool,
    ) -> Option<(usize, usize)> {
        let found = if down {
            self.search_from_down(pat, re, (fx, fy), endline)
        } else {
            self.search_from_up(pat, re, (fx, fy), endline)
        };
        if found.is_some() || !wrap {
            return found;
        }
        let start = if down {
            (0, 0)
        } else {
            (self.sx() - 1, self.last())
        };
        self.search_from(pat, re, start, fy, false, down)
    }

    /// Per-row forward fallback over one wrapped logical line starting at `y`.
    fn search_down_per_row(
        &self,
        pat: &Pattern,
        re: Option<&Regex>,
        (mut cur_fx, mut py): (usize, usize),
        endline: usize,
    ) -> Result<(usize, usize), usize> {
        let sx = self.sx();
        loop {
            let found = match re {
                Some(re) => self.search_lr_regex(re, py, cur_fx, sx).map(|(px, _)| px),
                None => self.search_lr(pat, py, cur_fx, sx),
            };
            if let Some(px) = found {
                return Ok((px, py));
            }
            cur_fx = 0;
            let wrapped = py < self.last() && self.is_wrapped(py);
            py += 1;
            if !wrapped || py > endline {
                return Err(py);
            }
        }
    }

    fn search_from_down(
        &self,
        pat: &Pattern,
        re: Option<&Regex>,
        (mut fx, fy): (usize, usize),
        endline: usize,
    ) -> Option<(usize, usize)> {
        let sx = self.sx();
        let skip_text = !text_paths_off();
        let plain = re.is_none().then_some(pat.bytes.as_deref()).flatten();
        let per_row = re.is_some_and(regex_needs_per_row);
        let limits = LoadLimits {
            max_cells: re.is_some().then_some(SEARCH_MAX_LINE),
            max_non_plain_rows: re.is_none().then_some(SEARCH_NON_PLAIN_BATCH_ROWS),
            deadline: None,
        };
        let mut line = LogicalLine::new();
        let mut y = fy;
        while y <= endline {
            let end_y =
                match line.load_from_bounded(self, y, self.last(), skip_text, re.is_some(), limits)
                {
                    LoadOutcome::Complete(end_y) => end_y,
                    LoadOutcome::ExceedsCellLimit | LoadOutcome::ExceedsNonPlainLimit => {
                        match self.search_down_per_row(pat, re, (fx, y), endline) {
                            Ok(pos) => return Some(pos),
                            Err(next_y) => {
                                fx = 0;
                                y = next_y;
                                continue;
                            }
                        }
                    }
                    LoadOutcome::Deadline(_) => unreachable!("no deadline in search_from_down"),
                };
            let search_end_y = end_y.min(endline);
            let rows_in_range = search_end_y - y + 1;
            let max_cell = rows_in_range * sx - 1;
            let found = match re {
                Some(re) => {
                    let m = line.search_fwd_regex(re, per_row, fx, max_cell, sx);
                    #[cfg(test)]
                    if m.is_none() && line.all_plain_text && !per_row && fx == 0 {
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                    }
                    m
                }
                None if line.all_plain_text => {
                    if pat.never_in_text(line.all_ascii) {
                        #[cfg(test)]
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                        None
                    } else if let Some(pat_bytes) = plain {
                        line.search_plain_text(pat_bytes, pat.cis, fx, max_cell, false, sx)
                    } else {
                        None
                    }
                }
                None => {
                    let rows: Vec<_> = (y..=end_y).map(|r| self.peek(r)).collect();
                    let mut cur_fx = fx;
                    (0..rows_in_range).find_map(|row_idx| {
                        let res = (cur_fx..sx)
                            .find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                            .map(|px| (px, y + row_idx));
                        cur_fx = 0;
                        res
                    })
                }
            };
            if found.is_some() {
                return found;
            }
            fx = 0;
            y = end_y + 1;
        }
        None
    }

    /// Walk `start_y` backwards across wrapped rows down to `endline`,
    /// returning `None` if the logical line `start_y..=end_y` exceeds
    /// `max_cells`.
    fn walk_wrapped_start(
        &self,
        mut start_y: usize,
        end_y: usize,
        endline: usize,
        max_cells: Option<usize>,
    ) -> Option<usize> {
        let sx = self.sx();
        if max_cells.is_some_and(|limit| (end_y - start_y + 1) * sx > limit) {
            return None;
        }
        while start_y > endline && self.is_wrapped(start_y - 1) {
            start_y -= 1;
            if max_cells.is_some_and(|limit| (end_y - start_y + 1) * sx > limit) {
                return None;
            }
        }
        Some(start_y)
    }

    /// Load the logical line ending at `cur_y` (known unwrapped) going
    /// backwards down to `endline`, using a 1-row lookahead in `scratch` so
    /// every physical row is read from [`Grid::text`] at most once in
    /// strictly monotonic reverse order.
    fn load_rev_unwrapped(
        &self,
        line: &mut LogicalLine,
        (cur_y, endline): (usize, usize),
        (skip_text, need_text): (bool, bool),
        max_cells: Option<usize>,
        scratch: &mut RevScratch,
    ) -> RevLoad {
        let sx = self.sx();
        if max_cells.is_some_and(|limit| sx > limit) {
            scratch.pending_y = None;
            return RevLoad::ExceedsCellLimit;
        }
        let finish_single = |line: &mut LogicalLine| {
            line.start_y = cur_y;
            line.end_y = cur_y;
            line.cell_offsets.clear();
            line.all_plain_text = true;
            line.all_ascii = line.text.len() == sx;
            RevLoad::Complete(cur_y)
        };
        let cur_is_plain = if scratch.pending_y == Some(cur_y) {
            scratch.pending_y = None;
            std::mem::swap(&mut line.text, &mut scratch.pending_buf);
            true
        } else {
            skip_text && self.text(cur_y, &mut line.text).is_some()
        };

        if !cur_is_plain {
            let Some(start_y) = self.walk_wrapped_start(cur_y, cur_y, endline, max_cells) else {
                return RevLoad::ExceedsCellLimit;
            };
            line.load(self, start_y, cur_y, skip_text, need_text);
            return RevLoad::Complete(start_y);
        }
        if cur_y == endline {
            return finish_single(line);
        }

        match self.text(cur_y - 1, &mut scratch.pending_buf) {
            Some(false) => {
                scratch.pending_y = Some(cur_y - 1);
                finish_single(line)
            }
            Some(true) => self.load_rev_wrapped_plain(
                line,
                (cur_y, endline),
                (skip_text, need_text),
                max_cells,
                scratch,
            ),
            None => {
                if self.is_wrapped(cur_y - 1) {
                    let Some(start_y) =
                        self.walk_wrapped_start(cur_y - 1, cur_y, endline, max_cells)
                    else {
                        return RevLoad::ExceedsCellLimit;
                    };
                    line.load(self, start_y, cur_y, skip_text, need_text);
                    RevLoad::Complete(start_y)
                } else {
                    finish_single(line)
                }
            }
        }
    }

    fn load_rev_wrapped_plain(
        &self,
        line: &mut LogicalLine,
        (cur_y, endline): (usize, usize),
        (skip_text, need_text): (bool, bool),
        max_cells: Option<usize>,
        scratch: &mut RevScratch,
    ) -> RevLoad {
        let sx = self.sx();
        if max_cells.is_some_and(|limit| 2 * sx > limit) {
            scratch.pending_y = None;
            return RevLoad::ExceedsCellLimit;
        }
        scratch.rev_buf.clear();
        scratch.rev_lens.clear();
        scratch.rev_buf.push_str(&line.text);
        scratch.rev_lens.push(line.text.len());
        scratch.rev_buf.push_str(&scratch.pending_buf);
        scratch.rev_lens.push(scratch.pending_buf.len());
        let mut start_y = cur_y - 1;
        let mut all_plain = true;
        while start_y > endline {
            let prev = start_y - 1;
            match self.text(prev, &mut scratch.pending_buf) {
                Some(true) => {
                    if max_cells.is_some_and(|limit| (cur_y - prev + 1) * sx > limit) {
                        scratch.pending_y = None;
                        return RevLoad::ExceedsCellLimit;
                    }
                    scratch.rev_buf.push_str(&scratch.pending_buf);
                    scratch.rev_lens.push(scratch.pending_buf.len());
                    start_y = prev;
                }
                Some(false) => {
                    scratch.pending_y = Some(prev);
                    break;
                }
                None => {
                    if !self.is_wrapped(prev) {
                        break;
                    }
                    all_plain = false;
                    let Some(sy) = self.walk_wrapped_start(prev, cur_y, endline, max_cells) else {
                        scratch.pending_y = None;
                        return RevLoad::ExceedsCellLimit;
                    };
                    start_y = sy;
                    break;
                }
            }
        }
        if all_plain {
            line.text.clear();
            line.text.reserve(scratch.rev_buf.len());
            let mut end = scratch.rev_buf.len();
            for &len in scratch.rev_lens.iter().rev() {
                let start = end - len;
                line.text.push_str(&scratch.rev_buf[start..end]);
                end = start;
            }
            line.start_y = start_y;
            line.end_y = cur_y;
            line.cell_offsets.clear();
            line.all_plain_text = true;
            line.all_ascii = line.text.len() == (cur_y - start_y + 1) * sx;
        } else {
            line.load(self, start_y, cur_y, skip_text, need_text);
        }
        RevLoad::Complete(start_y)
    }

    /// Per-row backward regex fallback over one wrapped logical line ending
    /// at or past `cur_y`.
    fn search_up_per_row_regex(
        &self,
        re: &Regex,
        (mut cur_fx, mut py): (usize, usize),
        endline: usize,
    ) -> Result<(usize, usize), usize> {
        let sx = self.sx();
        loop {
            if let Some(m) = self.search_rl_regex(re, py, 0, cur_fx + 1) {
                let (px, ppy) = self.search_back_overlap(re, m, py + 1, endline);
                return Ok((px, ppy - 1));
            }
            cur_fx = sx - 1;
            if py == endline || !self.is_wrapped(py - 1) {
                return Err(py);
            }
            py -= 1;
        }
    }

    fn search_from_up(
        &self,
        pat: &Pattern,
        re: Option<&Regex>,
        (mut fx, fy): (usize, usize),
        endline: usize,
    ) -> Option<(usize, usize)> {
        let sx = self.sx();
        let skip_text = !text_paths_off();
        let plain = re.is_none().then_some(pat.bytes.as_deref()).flatten();
        let per_row = re.is_some_and(regex_needs_per_row);
        let max_cells = re.is_some().then_some(SEARCH_MAX_LINE);
        let mut line = LogicalLine::new();
        let mut scratch = RevScratch::default();
        let mut y_plus_1 = fy + 1;
        let mut first_iter = true;
        while endline < y_plus_1 {
            let cur_y = y_plus_1 - 1;
            let mut end_y = cur_y;
            let mut exceeds = max_cells.is_some_and(|limit| sx > limit);
            if first_iter {
                first_iter = false;
                while !exceeds && end_y < self.last() && self.is_wrapped(end_y) {
                    end_y += 1;
                    exceeds = max_cells.is_some_and(|limit| (end_y - cur_y + 1) * sx > limit);
                }
            }
            let start_y = if exceeds {
                None
            } else if end_y == cur_y {
                match self.load_rev_unwrapped(
                    &mut line,
                    (cur_y, endline),
                    (skip_text, re.is_some()),
                    max_cells,
                    &mut scratch,
                ) {
                    RevLoad::Complete(sy) => Some(sy),
                    RevLoad::ExceedsCellLimit => None,
                }
            } else {
                self.walk_wrapped_start(cur_y, end_y, endline, max_cells)
                    .inspect(|&sy| line.load(self, sy, end_y, skip_text, re.is_some()))
            };
            let Some(start_y) = start_y else {
                let re = re.expect("cell limit only set for regex");
                match self.search_up_per_row_regex(re, (fx, cur_y), endline) {
                    Ok(pos) => return Some(pos),
                    Err(next_y_plus_1) => {
                        y_plus_1 = next_y_plus_1;
                        fx = sx - 1;
                        continue;
                    }
                }
            };
            let rows_in_range = cur_y - start_y + 1;
            let max_cell = (cur_y - start_y) * sx + fx;
            let found = match re {
                Some(re) => {
                    let m = line.search_rev_regex(re, per_row, max_cell, sx);
                    #[cfg(test)]
                    if m.is_none() && line.all_plain_text && !per_row {
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                    }
                    m
                }
                None if line.all_plain_text => {
                    if pat.never_in_text(line.all_ascii) {
                        #[cfg(test)]
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                        None
                    } else if let Some(pat_bytes) = plain {
                        line.search_plain_text(pat_bytes, pat.cis, 0, max_cell, true, sx)
                    } else {
                        None
                    }
                }
                None if end_y - start_y >= SEARCH_NON_PLAIN_BATCH_ROWS => {
                    let mut cur_fx = fx;
                    (start_y..=cur_y).rev().find_map(|py| {
                        let res = self.search_rl(pat, py, 0, cur_fx + 1).map(|px| (px, py));
                        cur_fx = sx - 1;
                        res
                    })
                }
                None => {
                    let rows: Vec<_> = (start_y..=end_y).map(|r| self.peek(r)).collect();
                    let mut cur_fx = fx;
                    (0..rows_in_range).rev().find_map(|row_idx| {
                        let res = (0..=cur_fx)
                            .rev()
                            .find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                            .map(|px| (px, start_y + row_idx));
                        cur_fx = sx - 1;
                        res
                    })
                }
            };
            if found.is_some() {
                return found;
            }
            fx = sx - 1;
            y_plus_1 = start_y;
        }
        None
    }
}

impl CopyMode {
    /// `window_copy_search_mark_at`: the index of `(px, py)` in the marks,
    /// `None` off the screen.
    fn mark_at(&self, px: usize, py: usize) -> Option<usize> {
        let top = self.hsize() - self.oy;
        let sy = self.backing.sy();
        (py >= top && py < top + sy).then(|| (py - top) * self.backing.sx() + px)
    }

    fn mark(&self, at: usize) -> u8 {
        self.search
            .marks
            .as_ref()
            .and_then(|m| m.get(at))
            .copied()
            .unwrap_or(0)
    }

    /// `window_copy_move_left` on the grid.
    fn move_left(&self, (x, y): (usize, usize), wrap: bool) -> (usize, usize) {
        let sx = self.backing.sx();
        match (x, y) {
            (0, 0) if wrap => (sx - 1, self.last_row()),
            (0, 0) => (0, 0),
            (0, y) => (sx - 1, y - 1),
            (x, y) => (x - 1, y),
        }
    }

    /// `window_copy_move_right` on the grid.
    fn move_right(&self, (x, y): (usize, usize), wrap: bool) -> (usize, usize) {
        let sx = self.backing.sx();
        if x == sx - 1 {
            if y == self.last_row() {
                return if wrap { (0, 0) } else { (x, y) };
            }
            return (0, y + 1);
        }
        (x + 1, y)
    }

    /// `window_copy_move_after_search_mark`: past the mark under `pos`.
    fn after_mark(&self, mut pos: (usize, usize), wrap: bool) -> (usize, usize) {
        let Some(start) = self.mark_at(pos.0, pos.1) else {
            return pos;
        };
        let id = self.mark(start);
        if id == 0 {
            return pos;
        }
        while let Some(at) = self.mark_at(pos.0, pos.1) {
            if self.mark(at) != id {
                break;
            }
            if !wrap && pos.0 == self.backing.sx() - 1 && pos.1 == self.last_row() {
                break;
            }
            pos = self.move_right(pos, wrap);
        }
        pos
    }

    /// The cursor's grid position, as the search sees it: the grid's first
    /// cell after a match that ended at its last.
    fn grid_cursor(&self) -> (usize, usize) {
        if self.is_past_end() {
            return (0, 0);
        }
        (self.cx, self.abs(self.cy))
    }

    /// The last search wrapped past the end of the grid, and the cursor and
    /// the view are still where it left them.
    pub(super) fn is_past_end(&self) -> bool {
        self.search.past_end == Some((self.cx, self.cy, self.oy))
    }

    /// Put the cursor at grid position `(x, y)` without scrolling.
    ///
    /// With emacs keys and `wrap-search`, the cell after a match that ends
    /// at the grid's last is its first (`window_copy_move_right`), above
    /// the view when there is history. tmux's `data->cy` (`u_int`) wraps
    /// below 0 there (window-copy.c:4771-4777): it draws the cursor on the
    /// last row (`screen_write_cursormove`), searches on from the first
    /// cell, and crashes on a command that moves the cursor (`cursor-left`).
    /// So the cursor is on the last row here, and only the search knows.
    fn set_grid_cursor(&mut self, (x, y): (usize, usize)) {
        self.cx = x;
        if let Some(cy) = (y + self.oy).checked_sub(self.hsize()) {
            self.cy = cy;
            self.search.past_end = None;
        } else {
            self.cy = self.sy - 1;
            self.search.past_end = Some((self.cx, self.cy, self.oy));
        }
    }

    /// `window_copy_clear_marks`.
    pub(super) fn clear_marks(&mut self) {
        self.search.count = -1;
        self.search.more = false;
        self.search.marks = None;
    }

    /// The marks follow the view (`window_copy_search_marks(..., 1)` after
    /// a scroll).
    pub(super) fn refresh_marks(&mut self) {
        if self.search.marks.is_some() && !self.search.timeout {
            self.search_marks(None, self.search.regex, true);
        }
    }

    /// `window_copy_search` (window-copy.c:4667-4807): search up or down
    /// for `searchstr`, then mark the matches. Whether one was found.
    pub(super) fn search(&mut self, env: &Env, down: bool, mut regex: bool) -> bool {
        let Some(s) = self.search.string.clone() else {
            return false;
        };
        if regex && !has_regex_chars(&s) {
            regex = false;
        }
        self.search.down = down;
        if self.search.timeout {
            return false;
        }
        let visible_only =
            if self.search.all || self.pane_search.as_ref().is_none_or(|(_, r)| *r != regex) {
                self.search.all = false;
                false
            } else {
                self.pane_search.as_ref().is_some_and(|(p, _)| *p == s)
            };
        if !visible_only && self.search.marks.is_some() {
            self.clear_marks();
        }
        self.pane_search = Some((s.clone(), regex));

        let pat = Pattern::new(&s);
        if pat.cells.is_empty() {
            return false;
        }
        let wrap = env.wrap_search;
        let mut from = self.grid_cursor();
        let endline = if down {
            // Emacs keys leave the cursor after a match, vi keys on it: vi
            // starts after the match under the cursor.
            if env.vi {
                from = if self.search.marks.is_some() {
                    self.after_mark(from, wrap)
                } else {
                    self.move_right(from, wrap)
                };
            }
            self.last_row()
        } else {
            from = self.move_left(from, wrap);
            0
        };
        // regcomp failing finds nothing.
        let re = if regex {
            match pat.regex() {
                Some(re) => Some(re),
                None => return false,
            }
        } else {
            None
        };
        let Some((px, py)) = self
            .backing
            .search_from(&pat, re.as_ref(), from, endline, wrap, down)
        else {
            return false;
        };
        self.search.past_end = None;
        self.scroll_to_pos(env, px, py, true);
        self.search_marks(Some(&pat), regex, visible_only);
        let mut at_cursor = self.grid_cursor();
        // Searching down from inside a match: on to the next.
        if down
            && let Some(at) = self.mark_at(at_cursor.0, at_cursor.1)
            && at > 0
            && self.search.marks.is_some()
            && self.mark(at) == self.mark(at - 1)
        {
            let from = self.after_mark(at_cursor, wrap);
            if let Some((px, py)) =
                self.backing
                    .search_from(&pat, re.as_ref(), from, endline, wrap, down)
            {
                self.scroll_to_pos(env, px, py, true);
            }
            at_cursor = self.grid_cursor();
        }
        if down {
            if !env.vi {
                let after = self.after_mark(at_cursor, wrap);
                self.set_grid_cursor(after);
            }
        } else if let Some(start) = self.mark_at(at_cursor.0, at_cursor.1) {
            // Back to the start of the match.
            let id = self.mark(start);
            let mut pos = at_cursor;
            while let Some(at) = self.mark_at(pos.0, pos.1) {
                if self.search.marks.is_none() || self.mark(at) != id {
                    break;
                }
                self.set_grid_cursor(pos);
                if at == 0 {
                    break;
                }
                pos = self.move_left(pos, false);
            }
        }
        true
    }

    /// `window_copy_visible_lines`: the lines in view, from the start of
    /// the wrapped line at the top.
    fn visible_lines(&self) -> (usize, usize) {
        let top = self.hsize() - self.oy;
        let mut start = top;
        while start > 0 && self.backing.wrapped(start - 1) {
            start -= 1;
        }
        (start, top + self.backing.sy())
    }

    /// `window_copy_search_mark_match`: mark `width` cells from
    /// `(px, py)` with the next generation; how many cells it covers. A
    /// plain-text match over a TAB cell covers all the columns of the tab.
    fn mark_match(&mut self, px: usize, py: usize, width: usize, regex: bool) -> usize {
        let Some(b) = self.mark_at(px, py) else {
            return width;
        };
        let total = self.backing.sx() * self.backing.sy();
        let clip = |w: usize| w.min(total.saturating_sub(b));
        let mut w = clip(width);
        let generation = self.search.generation;
        let mut i = b;
        while i < b + w {
            if !regex {
                let c = self.backing.cell(px + (i - b), py);
                if c.tab {
                    w = clip(w + usize::from(c.width) - 1);
                }
            }
            if let Some(m) = self.search.marks.as_mut().and_then(|m| m.get_mut(i))
                && *m == 0
            {
                *m = generation;
            }
            i += 1;
        }
        self.search.generation = if generation == u8::MAX {
            1
        } else {
            generation + 1
        };
        w
    }

    /// `window_copy_search_marks`: mark the matches in view, counting them
    /// over all of history unless `visible_only`. False if the expression
    /// does not compile.
    pub(super) fn search_marks(
        &mut self,
        pat: Option<&Pattern>,
        regex: bool,
        visible_only: bool,
    ) -> bool {
        self.search_marks_with_timeouts(
            pat,
            regex,
            visible_only,
            SEARCH_ALL_TIMEOUT,
            SEARCH_TIMEOUT,
        )
    }

    fn search_marks_pass(
        &mut self,
        line: &mut LogicalLine,
        pat: &Pattern,
        re: Option<&Regex>,
        (start, end, shown_from, shown_to): (usize, usize, usize, usize),
        (skip_text, per_row): (bool, bool),
        deadline: SearchDeadline,
    ) -> (usize, Option<DeadlineHit>) {
        let (sx, sy) = (self.backing.sx(), self.backing.sy());
        self.search.marks = Some(vec![0; sx * sy]);
        self.search.generation = 1;
        let limits = LoadLimits {
            max_cells: re.is_some().then_some(SEARCH_MAX_LINE),
            max_non_plain_rows: re.is_none().then_some(SEARCH_NON_PLAIN_BATCH_ROWS),
            deadline: Some(deadline),
        };
        let mut nfound = 0usize;
        let mut py = start;
        while py < end {
            let hit = match line.load_from_bounded(
                &self.backing,
                py,
                self.backing.last(),
                skip_text,
                re.is_some(),
                limits,
            ) {
                LoadOutcome::Complete(end_y) => {
                    let visible = py < shown_to && end_y >= shown_from;
                    let search_end_y = end_y.min(end - 1);
                    let (count, line_hit) = self.mark_logical_line(
                        line,
                        pat,
                        re,
                        (py, search_end_y, end_y),
                        (per_row, visible),
                        deadline,
                    );
                    nfound += count;
                    py = end_y + 1;
                    line_hit.or_else(|| deadline.check())
                }
                LoadOutcome::ExceedsCellLimit => {
                    let re = re.expect("cell limit only set for regex");
                    let (count, next_y, line_hit) = self.mark_rows_regex_fallback(
                        re,
                        (py, end),
                        (shown_from, shown_to),
                        deadline,
                    );
                    nfound += count;
                    py = next_y;
                    line_hit
                }
                LoadOutcome::ExceedsNonPlainLimit => {
                    let (count, next_y, line_hit) = self.mark_rows_plain_fallback(
                        pat,
                        (py, end),
                        (shown_from, shown_to),
                        deadline,
                    );
                    nfound += count;
                    py = next_y;
                    line_hit
                }
                LoadOutcome::Deadline(dl_hit) => Some(dl_hit),
            };
            if hit.is_some() {
                return (nfound, hit);
            }
        }
        (nfound, None)
    }

    fn search_marks_with_timeouts(
        &mut self,
        pat: Option<&Pattern>,
        regex: bool,
        visible_only: bool,
        all_timeout: Duration,
        hard_timeout: Duration,
    ) -> bool {
        let owned;
        let pat = if let Some(p) = pat {
            p
        } else {
            owned = Pattern::new(self.search.string.as_deref().unwrap_or_default());
            &owned
        };
        let re = if regex {
            let Some(re) = pat.regex() else {
                self.search.marks = None;
                return false;
            };
            Some(re)
        } else {
            None
        };
        let sy = self.backing.sy();
        let start_time = Instant::now();
        let (mut start, mut end, mut stop) = if visible_only {
            let (s, e) = self.visible_lines();
            (s, e, None)
        } else {
            (0, self.hsize() + sy, Some(start_time + all_timeout))
        };
        let mut nfound = 0usize;
        let mut stopped = false;
        let (shown_from, shown_to) = self.visible_lines();
        let skip_text = !text_paths_off();
        let per_row = re.as_ref().is_some_and(regex_needs_per_row);
        let mut line = LogicalLine::new();
        loop {
            let deadline = SearchDeadline {
                timeout_at: start_time + hard_timeout,
                stop_at: stop,
            };
            let (count, hit) = self.search_marks_pass(
                &mut line,
                pat,
                re.as_ref(),
                (start, end, shown_from, shown_to),
                (skip_text, per_row),
                deadline,
            );
            nfound += count;
            match hit {
                Some(DeadlineHit::Timeout) => {
                    self.search.timeout = true;
                    self.clear_marks();
                    return true;
                }
                Some(DeadlineHit::Stopped) if stop.is_some() => {
                    stopped = true;
                    // Too slow for all of history: just what is in view.
                    (start, end) = self.visible_lines();
                    stop = None;
                }
                Some(DeadlineHit::Stopped) => {
                    stopped = true;
                    break;
                }
                None => break,
            }
        }
        if !visible_only {
            self.set_count(nfound, stopped);
        }
        true
    }

    /// Per-row regex marking fallback for logical lines exceeding
    /// `SEARCH_MAX_LINE`, checking `deadline` within and after every row.
    fn mark_rows_regex_fallback(
        &mut self,
        re: &Regex,
        (py, end): (usize, usize),
        (shown_from, shown_to): (usize, usize),
        deadline: SearchDeadline,
    ) -> (usize, usize, Option<DeadlineHit>) {
        let sx = self.backing.sx();
        let mut nfound = 0usize;
        let mut row_y = py;
        while row_y < end {
            let visible = (shown_from..shown_to).contains(&row_y);
            let mut px = 0;
            let mut row_matches = 0usize;
            while px < sx {
                let Some((x, width)) = self.backing.search_lr_regex(re, row_y, px, sx) else {
                    break;
                };
                nfound += 1;
                row_matches += 1;
                let w = if visible {
                    self.mark_match(x, row_y, width, true)
                } else {
                    width
                };
                if w == 0 {
                    break;
                }
                px = x + w;
                if row_matches.is_multiple_of(16)
                    && let Some(hit) = deadline.check()
                {
                    return (nfound, row_y + 1, Some(hit));
                }
            }
            let wrapped = row_y < self.backing.last() && self.backing.is_wrapped(row_y);
            row_y += 1;
            if let Some(hit) = deadline.check() {
                return (nfound, row_y, Some(hit));
            }
            if !wrapped {
                break;
            }
        }
        (nfound, row_y, None)
    }

    /// Per-row literal marking fallback for very long non-plain wrapped lines,
    /// checking `deadline` within and after every row.
    fn mark_rows_plain_fallback(
        &mut self,
        pat: &Pattern,
        (py, end): (usize, usize),
        (shown_from, shown_to): (usize, usize),
        deadline: SearchDeadline,
    ) -> (usize, usize, Option<DeadlineHit>) {
        let sx = self.backing.sx();
        let mut nfound = 0usize;
        let mut row_y = py;
        while row_y < end {
            let visible = (shown_from..shown_to).contains(&row_y);
            let mut px = 0;
            let mut row_matches = 0usize;
            while px < sx {
                let Some(x) = self.backing.search_lr(pat, row_y, px, sx) else {
                    break;
                };
                nfound += 1;
                row_matches += 1;
                let w = if visible {
                    self.mark_match(x, row_y, pat.cells.len(), false)
                } else {
                    pat.cells.len()
                };
                if w == 0 {
                    break;
                }
                px = x + w;
                if row_matches.is_multiple_of(16)
                    && let Some(hit) = deadline.check()
                {
                    return (nfound, row_y + 1, Some(hit));
                }
            }
            let wrapped = row_y < self.backing.last() && self.backing.is_wrapped(row_y);
            row_y += 1;
            if let Some(hit) = deadline.check() {
                return (nfound, row_y, Some(hit));
            }
            if !wrapped {
                break;
            }
        }
        (nfound, row_y, None)
    }

    /// Count (and mark, when `visible`) all matches starting in
    /// `py..=search_end_y` of the loaded logical line `py..=end_y`.
    fn mark_logical_line(
        &mut self,
        line: &mut LogicalLine,
        pat: &Pattern,
        re: Option<&Regex>,
        (py, search_end_y, end_y): (usize, usize, usize),
        (per_row, visible): (bool, bool),
        deadline: SearchDeadline,
    ) -> (usize, Option<DeadlineHit>) {
        let sx = self.backing.sx();
        let rows_in_range = search_end_y - py + 1;
        let max_start_cell = rows_in_range * sx;

        match re {
            Some(re) => {
                #[cfg(test)]
                if !visible && line.all_plain_text {
                    tests::TEXT_COUNTED.with(|n| n.set(n.get() + rows_in_range));
                }
                self.mark_logical_regex(
                    line,
                    re,
                    per_row,
                    (py, rows_in_range, max_start_cell),
                    visible,
                    deadline,
                )
            }
            None if line.all_plain_text => {
                #[cfg(test)]
                if !visible {
                    tests::TEXT_COUNTED.with(|n| n.set(n.get() + rows_in_range));
                }
                self.mark_logical_plain(line, pat, py, max_start_cell, visible, deadline)
            }
            None => {
                let top = self.hsize() - self.oy;
                let bottom = top + self.backing.sy();
                let mut nfound = 0usize;
                let mut hit = None;
                let mut to_mark: Vec<(usize, usize)> = Vec::new();
                {
                    let rows: Vec<_> = (py..=end_y).map(|r| self.backing.peek(r)).collect();
                    for row_idx in 0..rows_in_range {
                        if row_idx > 0
                            && row_idx.is_multiple_of(16)
                            && let Some(dl_hit) = deadline.check()
                        {
                            hit = Some(dl_hit);
                            break;
                        }
                        let row_y = py + row_idx;
                        let on_screen = visible && (top..bottom).contains(&row_y);
                        let mut px = 0;
                        while px < sx {
                            let Some(x) =
                                (px..sx).find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                            else {
                                break;
                            };
                            nfound += 1;
                            let mut w = pat.cells.len();
                            if on_screen {
                                to_mark.push((x, row_y));
                                let mut i = 0;
                                while i < w && x + i < sx {
                                    if let Some(c) = rows[row_idx].cells.get(x + i)
                                        && c.tab
                                    {
                                        w += usize::from(c.width) - 1;
                                    }
                                    i += 1;
                                }
                            }
                            if w == 0 {
                                break;
                            }
                            px = x + w;
                        }
                    }
                }
                for (x, row_y) in to_mark {
                    self.mark_match(x, row_y, pat.cells.len(), false);
                }
                (nfound, hit)
            }
        }
    }

    fn mark_logical_plain(
        &mut self,
        line: &mut LogicalLine,
        pat: &Pattern,
        py: usize,
        max_start_cell: usize,
        visible: bool,
        deadline: SearchDeadline,
    ) -> (usize, Option<DeadlineHit>) {
        if pat.never_in_text(line.all_ascii) {
            return (0, None);
        }
        let Some(pat_bytes) = pat.bytes.as_deref() else {
            return (0, None);
        };
        let sx = self.backing.sx();
        let width = pat.cells.len();
        let mut nfound = 0usize;
        let mut pos_cell = 0;
        let mut pos_byte = 0;
        while pos_cell < max_start_cell {
            let Some(found_byte) = find_bytes_fwd(
                line.text.as_bytes(),
                pat_bytes,
                pat.cis,
                pos_byte,
                line.text.len(),
            ) else {
                break;
            };
            let start_cell = if line.all_ascii {
                found_byte
            } else {
                line.byte_to_start_cell_from(pos_cell, found_byte)
            };
            if start_cell >= max_start_cell {
                break;
            }
            let start_row = start_cell / sx;
            nfound += 1;
            if visible {
                self.mark_match(start_cell % sx, py + start_row, width, false);
            }
            if width == 0 {
                break;
            }
            let end_cell = start_cell + width;
            let next_row_cell = (start_row + 1) * sx;
            if end_cell > next_row_cell {
                pos_cell = next_row_cell;
                pos_byte = line.cell_to_byte(pos_cell);
            } else {
                pos_cell = end_cell;
                pos_byte = found_byte + pat_bytes.len();
            }
            if nfound.is_multiple_of(256)
                && let Some(hit) = deadline.check()
            {
                return (nfound, Some(hit));
            }
        }
        (nfound, None)
    }

    fn mark_logical_regex(
        &mut self,
        line: &mut LogicalLine,
        re: &Regex,
        per_row: bool,
        (py, rows_in_range, max_start_cell): (usize, usize, usize),
        visible: bool,
        deadline: SearchDeadline,
    ) -> (usize, Option<DeadlineHit>) {
        let sx = self.backing.sx();
        let per_row = per_row || line.has_trailing_padding();
        let mut nfound = 0usize;
        if per_row {
            for row_idx in 0..rows_in_range {
                let row_base = row_idx * sx;
                let row_limit = row_base + sx;
                let mut pos_cell = row_base;
                let mut pos_byte = line.cell_to_byte(pos_cell);
                while pos_cell < row_limit {
                    let Ok(Some(range)) =
                        re.span_with(&line.text[pos_byte..], pos_cell != row_base)
                    else {
                        break;
                    };
                    if range.is_empty() {
                        break;
                    }
                    let start_cell = line.byte_to_start_cell_from(pos_cell, pos_byte + range.start);
                    if start_cell >= row_limit {
                        break;
                    }
                    let end_cell = line.byte_to_end_cell_from(start_cell, pos_byte + range.end);
                    let width = end_cell - start_cell;
                    nfound += 1;
                    if visible {
                        self.mark_match(start_cell - row_base, py + row_idx, width, true);
                    }
                    if width == 0 || end_cell >= row_limit {
                        break;
                    }
                    pos_cell = end_cell;
                    pos_byte = line.cell_to_byte(pos_cell);
                    if nfound.is_multiple_of(64)
                        && let Some(hit) = deadline.check()
                    {
                        return (nfound, Some(hit));
                    }
                }
                if (row_idx + 1).is_multiple_of(16)
                    && let Some(hit) = deadline.check()
                {
                    return (nfound, Some(hit));
                }
            }
        } else {
            let mut pos_cell = 0;
            let mut pos_byte = 0;
            while pos_cell < max_start_cell {
                let Ok(Some(range)) =
                    re.span_with(&line.text[pos_byte..], !pos_cell.is_multiple_of(sx))
                else {
                    break;
                };
                if range.is_empty() {
                    break;
                }
                let start_cell = line.byte_to_start_cell_from(pos_cell, pos_byte + range.start);
                if start_cell >= max_start_cell {
                    break;
                }
                let end_cell = line.byte_to_end_cell_from(start_cell, pos_byte + range.end);
                let start_row = start_cell / sx;
                let width = end_cell - start_cell;
                nfound += 1;
                if visible {
                    self.mark_match(start_cell % sx, py + start_row, width, true);
                }
                if width == 0 {
                    break;
                }
                let next_row_cell = (start_row + 1) * sx;
                pos_cell = if end_cell > next_row_cell {
                    next_row_cell
                } else {
                    end_cell
                };
                pos_byte = line.cell_to_byte(pos_cell);
                if nfound.is_multiple_of(64)
                    && let Some(hit) = deadline.check()
                {
                    return (nfound, Some(hit));
                }
            }
        }
        (nfound, None)
    }

    /// `searchcount` and `searchmore` once all of history was looked at:
    /// `stopped` when it ran out of time, so only a lower bound is known.
    fn set_count(&mut self, nfound: usize, stopped: bool) {
        if stopped {
            self.search.count = match nfound {
                n if n > 1000 => 1000,
                n if n > 100 => 100,
                n if n > 10 => 10,
                _ => -1,
            };
            self.search.more = true;
        } else {
            self.search.count = i64::try_from(nfound).unwrap_or(i64::MAX);
            self.search.more = false;
        }
    }

    /// `window_copy_match_start_end`: the run of cells with the mark at
    /// `at`.
    fn match_start_end(&self, at: usize) -> (usize, usize) {
        let last = self.backing.sx() * self.backing.sy() - 1;
        let id = self.mark(at);
        let (mut start, mut end) = (at, at);
        while start != 0 && self.mark(start) == id {
            start -= 1;
        }
        if self.mark(start) != id {
            start += 1;
        }
        while end != last && self.mark(end) == id {
            end += 1;
        }
        if self.mark(end) != id {
            end -= 1;
        }
        (start, end)
    }

    /// `#{search_match}` (`window_copy_match_at_cursor`): the match under
    /// the cursor or just before it.
    #[must_use]
    pub fn search_match(&self) -> String {
        self.search_match_at().unwrap_or_default()
    }

    pub(super) fn search_match_at(&self) -> Option<String> {
        self.search.marks.as_ref()?;
        let (cx, cy) = self.grid_cursor();
        let mut at = self.mark_at(cx, cy)?;
        if self.mark(at) == 0 {
            if at == 0 || self.mark(at - 1) == 0 {
                return None;
            }
            at -= 1;
        }
        let (start, end) = self.match_start_end(at);
        let sx = self.backing.sx();
        let top = self.hsize() - self.oy;
        let mut buf = String::new();
        for at in start..=end {
            let (x, y) = (at % sx, top + at / sx);
            if !self.backing.padding(x, y) {
                buf.push_str(&self.backing.data(x, y).0);
            }
        }
        Some(buf)
    }

    /// How a cell in view is drawn for the search (`window_copy_update_style`
    /// after the mark): `None` outside a match, else whether it is in the
    /// current match. `vi` is `mode-keys` now.
    pub(super) fn match_paint(&self, fx: usize, fy: usize, vi: bool) -> Option<bool> {
        self.search.marks.as_ref()?;
        let current = self.mark_at(fx, fy)?;
        let id = self.mark(current);
        if id == 0 {
            return None;
        }
        let (cx, cy) = self.grid_cursor();
        if let Some(mut cursor) = self.mark_at(cx, cy) {
            let found = if cursor != 0 && !vi && self.search.down {
                let f = self.mark(cursor - 1) == id;
                if f {
                    cursor -= 1;
                }
                f
            } else {
                self.mark(cursor) == id
            };
            if found {
                let (start, end) = self.match_start_end(cursor);
                if (start..=end).contains(&current) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::copy::CopyMode;
    use vtmux_vt::PaneTerm;

    thread_local! {
        /// Count every line the slow way.
        pub(super) static NO_TEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Lines counted from their text ([`CopyMode::count_text`]).
        pub(super) static TEXT_COUNTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Lines the jump passed from their text ([`Grid::search_from`]).
        pub(super) static TEXT_SKIPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// `repeat` blocks of one line of each kind on a 40x6 pane: plain,
    /// coloured and accented (counted from the text), and lines that have
    /// to be read as cells: wide, with a tab, wrapped (a 100 character line
    /// is two full rows and a short one). The second value is how many of
    /// each block's eight lines count from the text.
    fn mixed(repeat: usize) -> (PaneTerm, usize) {
        let mut t = PaneTerm::new(40, 6, 2000);
        for i in 0..repeat {
            let long = format!("{i} {}", "some filler text here ".repeat(5));
            for line in [
                format!("plain line {i} with some filler"),
                format!("caf\u{e9} au lait {i} some filler"),
                format!("\u{4e2d}\u{6587} wide {i} some"),
                format!("\x1b[41mred bg {i} some filler\x1b[0m"),
                format!("tab\there {i} some"),
                long,
                format!("Some CAPS {i} and some more"),
                String::new(),
            ] {
                t.feed(format!("{line}\r\n").as_bytes());
            }
        }
        (t, 5)
    }

    fn count(
        t: &PaneTerm,
        command: &str,
        pattern: &str,
        slow: bool,
    ) -> (Option<(i64, bool)>, usize, (usize, usize)) {
        let env = Env {
            vi: false,
            line_numbers: 0,
            separators: String::new(),
            wrap_search: true,
            mouse: false,
            slider: None,
            dragging: false,
        };
        NO_TEXT.with(|f| f.set(slow));
        let before = TEXT_COUNTED.with(std::cell::Cell::get);
        let size = (usize::from(t.cols()), usize::from(t.rows()));
        let mut m = CopyMode::new(t, size, false, (false, false), false, None);
        m.command(&env, command, &[pattern.to_owned()], false)
            .unwrap();
        let info = m.search_info().2;
        NO_TEXT.with(|f| f.set(false));
        (
            info,
            TEXT_COUNTED.with(std::cell::Cell::get) - before,
            m.cursor(),
        )
    }

    /// Counting a line out of view from its text gives the count the cells
    /// give, for plain text (with and without case) and regular
    /// expressions (anchors, an empty match, a match to the end of the
    /// line), and it is what counts the plain and coloured ASCII lines.
    #[test]
    fn counting_from_text_agrees_with_counting_cells() {
        let (t, fast_lines) = mixed(12);
        let mut taken = 0;
        for (command, pattern) in [
            ("search-backward-text", "some"),
            ("search-backward-text", "Some"),
            ("search-backward-text", "e"),
            ("search-backward-text", " "),
            ("search-backward-text", "filler text"),
            ("search-backward-text", "\u{e9}"),
            // Patterns no ASCII line can hold (a character past ASCII, a
            // wide one, a tab): counted as none, from the text.
            ("search-backward-text", "caf\u{e9}"),
            ("search-backward-text", "\u{e9}t"),
            ("search-backward-text", "\u{4e2d}"),
            ("search-backward-text", "\u{4e2d}\u{6587} wide"),
            ("search-backward-text", "\t"),
            ("search-backward-text", "tab\there"),
            ("search-forward-text", "\u{e9} au"),
            ("search-forward", "\u{e9}+"),
            ("search-forward", "\\<fill"),
            ("search-forward", "^[a-z]+ "),
            ("search-forward", "x*"),
            ("search-forward", "z+$"),
            ("search-backward", "e. au"),
            ("search-forward", "\u{4e2d}"),
            ("search-backward", "^plain"),
            ("search-backward", "^."),
            ("search-backward", "^[a-z]+ "),
            ("search-backward", "some$"),
            ("search-backward", "so.e"),
            ("search-backward", "e+"),
            ("search-backward", " *$"),
            ("search-backward", "x*"),
            ("search-backward", "(some|more)"),
            ("search-backward", "[0-9]+ "),
            ("search-backward", "\\bsome\\b"),
        ] {
            let (want, none, want_at) = count(&t, command, pattern, true);
            assert_eq!(none, 0);
            let (got, n, got_at) = count(&t, command, pattern, false);
            assert_eq!(got, want, "{command} {pattern}");
            assert_eq!(got_at, want_at, "{command} {pattern}: where it jumped");
            assert!(want.is_some_and(|(c, more)| c >= 0 && !more), "{want:?}");
            taken = taken.max(n);
        }
        // Every plain, coloured and accented line out of view was counted
        // from its text (the pane shows the last six).
        assert!(taken >= fast_lines * 12 - 6, "{taken}");
    }

    /// Random styled lines on a pane `cols` wide, most of them characters
    /// of one column (coloured, bold, linked, with characters past ASCII)
    /// and between them every kind a search reads from cells: wide
    /// characters, clusters, tabs, line drawing, lines that wrap.
    fn styled(seed: u64, lines: usize, cols: u16) -> PaneTerm {
        use std::fmt::Write as _;
        let mut x = seed;
        let mut below = |n: u64| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
        };
        let mut t = PaneTerm::new(cols, 6, 2000);
        let mut out = String::new();
        for i in 0..lines {
            for _ in 0..=below(5) {
                let _ = match below(22) {
                    0 => write!(out, "\x1b[3{}m", below(8)),
                    1 => write!(out, "\x1b[1;38;5;{}m", below(256)),
                    2 => write!(out, "\x1b[m"),
                    3 => write!(out, "\x1b[4{}m\x1b[K\x1b[m", below(8)),
                    4 => write!(out, "caf\u{e9} "),
                    5 => write!(out, "Caf\u{e9}s "),
                    6 => write!(out, "\u{2500}\u{2500} "),
                    7 => write!(out, "\u{fc}ber{} ", below(10)),
                    8 => write!(out, "\u{2022}x "),
                    9 => write!(out, "\x1b]8;;http://h/{i}\x1b\\l\u{e9}n\x1b]8;;\x1b\\ "),
                    10 if below(4) == 0 => write!(out, "\u{4e2d}\u{6587} "),
                    11 if below(4) == 0 => write!(out, "e\u{301} "),
                    12 if below(4) == 0 => write!(out, "a\tb "),
                    13 if below(4) == 0 => write!(out, "\x1b(0qx\x1b(B "),
                    14 if below(4) == 0 => write!(out, "{:\u{e9}<1$}", "", usize::from(cols)),
                    _ => write!(out, "w{} ", below(30)),
                };
            }
            out.push_str("\x1b[m\r\n");
        }
        t.feed(out.as_bytes());
        t
    }

    /// The search state after each step: `#{search_count}` and
    /// `#{search_count_partial}`, the cursor and `#{search_match}`.
    type Seen = Vec<(Option<(i64, bool)>, (usize, usize), String)>;

    /// `command pattern`, then `search-again` and `search-reverse` twice
    /// each, from a copy mode entered on `t`; with `slow` every line is
    /// read as cells.
    fn steps(t: &PaneTerm, command: &str, pattern: &str, slow: bool) -> Seen {
        let env = Env {
            vi: false,
            line_numbers: 0,
            separators: String::new(),
            wrap_search: true,
            mouse: false,
            slider: None,
            dragging: false,
        };
        NO_TEXT.with(|f| f.set(slow));
        let size = (usize::from(t.cols()), usize::from(t.rows()));
        let mut m = CopyMode::new(t, size, false, (false, false), false, None);
        let mut seen = Vec::new();
        for (cmd, args) in [
            (command, vec![pattern.to_owned()]),
            ("search-again", vec![]),
            ("search-again", vec![]),
            ("search-reverse", vec![]),
            ("search-reverse", vec![]),
        ] {
            m.command(&env, cmd, &args, false).unwrap();
            seen.push((m.search_info().2, m.cursor(), m.search_match()));
        }
        NO_TEXT.with(|f| f.set(false));
        seen
    }

    /// Lines of styled characters of one column, past ASCII or not, are
    /// searched from their text (task `perf_search_styled_history`: a
    /// coloured log line with an `\u{e9}` was read as cells, which made a
    /// search over 1M of them 3.4x tmux's time), and every search finds,
    /// counts and jumps to what reading every line as cells does: plain
    /// patterns with and without case, past ASCII, wide, clusters, tabs,
    /// and regular expressions, up and down, again and reversed, over
    /// random styled content.
    #[test]
    fn styled_lines_search_from_text_as_from_cells() {
        let patterns = [
            ("search-backward-text", "caf\u{e9}"),
            ("search-forward-text", "caf\u{e9}"),
            ("search-backward-text", "Caf\u{e9}"),
            ("search-backward-text", "caf"),
            ("search-forward-text", "\u{e9} "),
            ("search-backward-text", "\u{e9}"),
            ("search-backward-text", "\u{e9}\u{e9}\u{e9}"),
            ("search-forward-text", "\u{2500}"),
            ("search-backward-text", "\u{2022}x w"),
            ("search-backward-text", "\u{fc}ber1"),
            ("search-forward-text", "w1"),
            ("search-backward-text", "W2"),
            ("search-backward-text", "l\u{e9}n"),
            ("search-backward-text", "\u{4e2d}"),
            ("search-forward-text", "e\u{301}"),
            ("search-backward-text", "\t"),
            ("search-backward-text", "q"),
            ("search-backward-text", "nowhere"),
            ("search-backward", "caf\u{e9}s?"),
            ("search-forward", "\u{e9}+"),
            ("search-backward", "[\u{e9}\u{fc}]"),
            ("search-backward", "^.\u{2500}"),
            ("search-forward", "\u{2500} .$"),
            ("search-backward", "\u{e9} *$"),
            ("search-backward", "(\u{e9}|\u{fc})b"),
            ("search-forward", "\\<caf"),
            ("search-backward", "x*"),
            ("search-backward", "[^ ]+\u{e9}"),
            ("search-backward", "w[0-9]+ C"),
            ("search-forward", "\u{4e2d}."),
        ];
        let mut counted = 0;
        for (seed, cols) in [(1, 30), (7, 41), (99, 17)] {
            let t = styled(seed, 150, cols);
            for (command, pattern) in patterns {
                let want = steps(&t, command, pattern, true);
                let before = TEXT_COUNTED.with(std::cell::Cell::get);
                let got = steps(&t, command, pattern, false);
                counted = counted.max(TEXT_COUNTED.with(std::cell::Cell::get) - before);
                assert_eq!(got, want, "seed {seed}: {command} {pattern:?}");
                assert!(
                    want[0].0.is_some_and(|(c, more)| c >= 0 && !more),
                    "{want:?}"
                );
            }
        }
        // Most lines out of view were counted from their text (fewer than
        // half are ASCII).
        assert!(counted > 100, "{counted}");
    }

    /// A styled history of characters of one column, some past ASCII, is
    /// passed by a jump and counted without reading a line as cells.
    #[test]
    fn a_styled_history_is_searched_without_reading_cells() {
        let peeked = || crate::mode::grid::tests::ROWS_PEEKED.with(std::cell::Cell::get);
        let mut t = PaneTerm::new(60, 4, 1000);
        for i in 0..500 {
            t.feed(
                format!("\x1b[32m2026\x1b[m \x1b[1;34mINFO\x1b[m w[{i}] caf\u{e9} \u{2500}\x1b[44m\x1b[K\x1b[m\r\n")
                    .as_bytes(),
            );
        }
        let g = Grid::clone_of(&t, 60, 4, false).0;
        let last = g.last();
        let before = peeked();
        for (pattern, regex) in [
            ("nowhere", false),
            ("caf\u{e9}s", false),
            ("\u{e9}x+", true),
        ] {
            let pat = Pattern::new(pattern);
            let re = regex.then(|| Regex::new(pattern, false).unwrap());
            assert_eq!(
                g.search_from(&pat, re.as_ref(), (59, last), 0, false, false),
                None
            );
            assert_eq!(
                g.search_from(&pat, re.as_ref(), (0, 0), last, false, true),
                None
            );
        }
        let pat = Pattern::new("w[123] caf\u{e9} \u{2500}");
        assert_eq!(
            g.search_from(&pat, None, (59, last), 0, false, false),
            Some((10, 123))
        );
        assert!(
            peeked() - before < 10,
            "{} lines read as cells",
            peeked() - before
        );
        let (got, counted, _) = count(&t, "search-backward-text", "caf\u{e9} \u{2500}", false);
        assert_eq!(got, Some((500, false)));
        assert!(counted >= 490, "{counted} lines counted from their text");
        assert_eq!(g.kept_lines(), 0);
    }

    /// A plain pattern with a character past ASCII (task
    /// `low_history_bytes_width_search_nonascii`: over 100000 ASCII lines it
    /// counted nothing after the 200 ms, where tmux counts in 0.12 s): the
    /// ASCII lines are counted none from their text and passed by the jump
    /// without being read, and the lines it can match are still found.
    #[test]
    fn a_pattern_past_ascii_skips_ascii_lines_unread() {
        let (t, fast_lines) = mixed(12);
        for pattern in ["\u{e9}", "\u{4e2d}", "caf\u{e9} au", "\t"] {
            let (want, _, _) = count(&t, "search-backward-text", pattern, true);
            let (got, n, _) = count(&t, "search-backward-text", pattern, false);
            assert_eq!(got, want, "{pattern:?}");
            assert!(n >= fast_lines * 12 - 6, "{pattern:?}: {n} lines from text");
        }
        let mut t = PaneTerm::new(40, 4, 1000);
        for i in 0..500 {
            let line = if i == 123 {
                "un \u{e9}t\u{e9}".to_owned()
            } else {
                format!("line {i} plain")
            };
            t.feed(format!("{line}\r\n").as_bytes());
        }
        let g = Grid::clone_of(&t, 40, 4, false).0;
        let last = g.last();
        let pat = Pattern::new("\u{e9}t");
        assert!(pat.never_in_text(true));
        let skipped = || TEXT_SKIPPED.with(std::cell::Cell::get);
        let start = skipped();
        assert_eq!(
            g.search_from(&pat, None, (0, last), 0, false, false),
            Some((3, 123))
        );
        // Lines 124..=last were passed on the way up from the last.
        assert_eq!(skipped() - start, last - 123);
        let before = skipped();
        assert_eq!(
            g.search_from(&pat, None, (0, 0), last, false, true),
            Some((3, 123))
        );
        assert_eq!(skipped() - before, 123);
        // A regular expression the ASCII lines have no match in: the same.
        let re = Regex::new("\u{e9}t.", true).unwrap();
        let before = skipped();
        assert_eq!(
            g.search_from(&pat, Some(&re), (0, last), 0, false, false),
            Some((3, 123))
        );
        assert_eq!(skipped() - before, last - 123);
        let before = skipped();
        assert_eq!(
            g.search_from(&pat, Some(&re), (0, 0), last, false, true),
            Some((3, 123))
        );
        assert_eq!(skipped() - before, 123);
        let pat = Pattern::new("nowhere\u{e9}");
        let before = skipped();
        assert_eq!(g.search_from(&pat, None, (0, 0), last, false, true), None);
        assert_eq!(
            skipped() - before,
            last,
            "all but the last, which is in view"
        );
        assert_eq!(g.kept_lines(), 0);
    }

    /// A plain ASCII pattern looks for itself in the text of the ASCII lines
    /// that do not wrap and reads none of them as cells (task
    /// `audit_perf_hotpaths`: a search over 100k such lines took 3.4x
    /// tmux's time, reading every line's cells at every column), and finds
    /// what the cells find, with and without case, at the line's edges.
    #[test]
    fn a_plain_ascii_pattern_reads_ascii_lines_as_text() {
        let peeked = || crate::mode::grid::tests::ROWS_PEEKED.with(std::cell::Cell::get);
        let mut t = PaneTerm::new(40, 4, 1000);
        for i in 0..500 {
            let line = match i {
                123 => "edge at the end of this full row: Needle".to_owned(),
                321 => "needle at the start".to_owned(),
                _ => format!("line {i} plain \x1b[31mred\x1b[m text"),
            };
            t.feed(format!("{line}\r\n").as_bytes());
        }
        let g = Grid::clone_of(&t, 40, 4, false).0;
        let last = g.last();
        let before = peeked();
        let pat = Pattern::new("nowhere");
        assert_eq!(g.search_from(&pat, None, (0, last), 0, false, false), None);
        assert_eq!(g.search_from(&pat, None, (0, 0), last, false, true), None);
        assert!(
            peeked() - before < 10,
            "{} lines read as cells",
            peeked() - before
        );
        for (pattern, down, want) in [
            ("needle", false, Some((0, 321))),
            ("needle", true, Some((34, 123))),
            ("Needle", false, Some((34, 123))),
            ("Needle", true, Some((34, 123))),
            ("ne 7 pl", false, Some((2, 7))),
            ("red text", true, Some((13, 0))),
            // Blanks past the text are spaces.
            ("start  ", false, Some((14, 321))),
            ("plain  ", false, None),
        ] {
            let pat = Pattern::new(pattern);
            let from = if down { (0, 0) } else { (39, last) };
            let end = if down { last } else { 0 };
            let got = g.search_from(&pat, None, from, end, false, down);
            NO_TEXT.with(|f| f.set(true));
            let cells = g.search_from(&pat, None, from, end, false, down);
            NO_TEXT.with(|f| f.set(false));
            assert_eq!(got, cells, "{pattern} down={down}");
            assert_eq!(got, want, "{pattern} down={down}");
        }
    }

    fn grid(text: &str, cols: u16) -> Grid {
        let mut t = PaneTerm::new(cols, 4, 100);
        t.feed(text.as_bytes());
        Grid::clone_of(&t, usize::from(cols), 4, false).0
    }

    #[test]
    fn plain_search_follows_wrapped_lines_and_case() {
        let g = grid("abcdefgh\r\nxyz ABC", 6);
        // abcdef / gh (wrapped) / xyz ABC
        let pat = Pattern::new("fg");
        assert_eq!(g.search_lr(&pat, 0, 0, 6), Some(5));
        let pat = Pattern::new("abc");
        assert_eq!(g.search_rl(&pat, 2, 0, 6), Some(4));
        assert!(Pattern::new("abc").cis && !Pattern::new("Abc").cis);
        assert_eq!(g.search_lr(&Pattern::new("Abc"), 2, 0, 6), None);
        // A character past ASCII makes the search case-sensitive, as
        // `window_copy_is_lowercase` does on a signed `char`.
        assert!(!Pattern::new("\u{e9}").cis && !Pattern::new("a\u{e9}").cis);
    }

    /// A search over all of history reads every line but keeps none
    /// (task `low_copy_mode_entry_clone_keeps_full`: copy mode kept a pane
    /// width of cells for each line a search passed, 25 -> 153 MB for
    /// 10000 short lines at 200 columns, tmux 7 -> 10 MB).
    #[test]
    fn searching_history_keeps_no_lines() {
        let mut t = PaneTerm::new(40, 4, 1000);
        for i in 0..500 {
            t.feed(format!("line {i}\x1b[31m red\x1b[m\tx\r\n").as_bytes());
        }
        let g = Grid::clone_of(&t, 40, 4, false).0;
        let last = g.last();
        assert_eq!(g.kept_lines(), 0);
        let pat = Pattern::new("nowhere");
        assert_eq!(g.search_from(&pat, None, (0, 0), last, false, true), None);
        let re = Regex::new("^line 4.*red", false).unwrap();
        let found = g.search_from(&pat, Some(&re), (0, last), 0, false, false);
        assert_eq!(found, Some((0, 499)));
        assert_eq!(g.row(499).text().trim_end(), "line 499 red\tx");
        assert_eq!(g.kept_lines(), 1, "only the line read for itself is kept");
    }

    #[test]
    fn regex_positions_are_cells() {
        let g = grid("a\u{4e16}bc bc", 12);
        let re = Regex::new("b+c", false).unwrap();
        // a 世(2 cells) b c ' ' b c. As tmux, `window_copy_cstrtocellpos`
        // matches 世's padding cell as empty text, so the first match
        // starts there (tmux 3.8: search-forward 'b+c' from the start
        // leaves emacs keys' cursor at 5).
        assert_eq!(g.search_lr_regex(&re, 0, 0, 12), Some((2, 3)));
        assert_eq!(g.search_rl_regex(&re, 0, 0, 12), Some((6, 2)));
        assert_eq!(g.search_lr_regex(&re, 0, 4, 12), Some((6, 2)));
        // ^ does not match after the start of the line.
        let re = Regex::new("^b", false).unwrap();
        assert_eq!(g.search_lr_regex(&re, 0, 3, 12), None);
    }

    /// Searching after a splitting lazy resize (80 -> 40) agrees with the
    /// cell-by-cell slow path on plain, wrap-crossing, non-ASCII and regex
    /// patterns without reading out-of-view plain split lines as cells.
    #[test]
    fn search_after_splitting_resize_agrees_with_cells_and_avoids_peeks() {
        let peeked = || crate::mode::grid::tests::ROWS_PEEKED.with(std::cell::Cell::get);
        let mut t = PaneTerm::new(80, 6, 2000);
        for i in 0..300 {
            let line = if i == 42 {
                format!("{}CROSS_WRAP_NEEDLE caf\u{e9} tail {i}", "a".repeat(35))
            } else {
                format!(
                    "row {i:04} \x1b[32mINFO\x1b[m payload {} end {i}",
                    "0123456789".repeat(5)
                )
            };
            t.feed(format!("{line}\r\n").as_bytes());
        }
        let env = Env {
            vi: false,
            line_numbers: 0,
            separators: String::new(),
            wrap_search: true,
            mouse: false,
            slider: None,
            dragging: false,
        };
        let run = |cmd: &str, pat: &str, slow: bool| {
            NO_TEXT.with(|f| f.set(slow));
            let before = peeked();
            let mut m = CopyMode::new(&t, (80, 6), false, (false, false), false, None);
            m.resize(40, 6);
            m.command(&env, cmd, &[pat.to_owned()], false).unwrap();
            let res = (
                m.search_info().2,
                m.cursor(),
                m.search_match(),
                peeked() - before,
            );
            NO_TEXT.with(|f| f.set(false));
            res
        };
        for (cmd, pat) in [
            ("search-backward", "cross_wrap_needle"),
            ("search-backward", "CROSS_WRAP_NEEDLE"),
            ("search-forward", "cross_wrap_needle"),
            ("search-backward-text", "caf\u{e9} tail"),
            ("search-backward", "row 004.*end"),
            ("search-backward", "payload [0-9]+"),
            ("search-backward", "nowhere_at_all"),
            ("search-backward-text", "7890123"),
        ] {
            let (want_info, want_cur, want_match, _) = run(cmd, pat, true);
            let (got_info, got_cur, got_match, peeks) = run(cmd, pat, false);
            assert_eq!(got_info, want_info, "{cmd} {pat:?}: info");
            assert_eq!(got_cur, want_cur, "{cmd} {pat:?}: cursor");
            assert_eq!(got_match, want_match, "{cmd} {pat:?}: match");
            assert!(
                peeks < 20,
                "{cmd} {pat:?}: read {peeks} source rows as cells on plain split history"
            );
        }
    }

    #[test]
    fn combining_mark_partial_regex_match_stays_on_cluster_cell() {
        // Previously `cell_of` failed to match a suffix starting mid-cluster
        // and stretched the match width to the end of the entire wrapped line.
        let g = grid("e\u{301}xyz1234567890", 8);
        let re_base = Regex::new("e", false).unwrap();
        assert_eq!(g.search_lr_regex(&re_base, 0, 0, 8), Some((0, 1)));
        let re_mark = Regex::new("\u{301}", false).unwrap();
        assert_eq!(g.search_lr_regex(&re_mark, 0, 0, 8), Some((0, 1)));
        let re_full = Regex::new("e\u{301}x", false).unwrap();
        assert_eq!(g.search_lr_regex(&re_full, 0, 0, 8), Some((0, 2)));
    }

    #[test]
    fn wrapped_logical_lines_w1_w2_w16_match_coordinates_and_order() {
        let cols_u16 = 10u16;
        let cols = usize::from(cols_u16);
        let mut t = PaneTerm::new(cols_u16, 6, 500);
        // W=1 unwrapped line (row 0)
        t.feed(b"hit01_____\r\n");
        // W=2 wrapped line (rows 1..=2) with match spanning boundary at col 8..12
        t.feed(b"aaaaaaaaSPANbbbb\r\n");
        // Empty row (row 3)
        t.feed(b"\r\n");
        // W=16 wrapped ASCII line (rows 4..=19): 160 chars, matches on row 0,
        // middle row (row 7), spanning boundary (row 10->11), and last row (row 15).
        let mut w16 = vec![b'.'; 16 * cols - 2];
        w16[2..6].copy_from_slice(b"M001"); // rel row 0, col 2 (abs row 4)
        w16[7 * cols + 3..7 * cols + 7].copy_from_slice(b"M002"); // rel row 7, col 3 (abs row 11)
        w16[10 * cols + 8..10 * cols + 12].copy_from_slice(b"M003"); // rel row 10, col 8..11 col 2 (abs row 14)
        w16[15 * cols + 1..15 * cols + 5].copy_from_slice(b"M004"); // rel row 15, col 1 (abs row 19)
        t.feed(&w16);
        t.feed(b"\r\n");

        let g = Grid::clone_of(&t, cols, 6, false).0;
        let last = g.last();

        for (pattern, is_regex, expected_fwd, expected_rev) in [
            ("SPAN", false, Some((8, 1)), Some((8, 1))),
            ("SP.N", true, Some((8, 1)), Some((8, 1))),
            ("M001", false, Some((2, 4)), Some((2, 4))),
            ("M002", false, Some((3, 11)), Some((3, 11))),
            ("M003", false, Some((8, 14)), Some((8, 14))),
            ("M004", false, Some((1, 19)), Some((1, 19))),
            ("M00[0-9]", true, Some((2, 4)), Some((1, 19))),
        ] {
            let pat = Pattern::new(pattern);
            let re = is_regex.then(|| Regex::new(pattern, pat.cis).unwrap());
            for slow in [false, true] {
                NO_TEXT.with(|f| f.set(slow));
                assert_eq!(
                    g.search_from(&pat, re.as_ref(), (0, 0), last, false, true),
                    expected_fwd,
                    "fwd {pattern} slow={slow}"
                );
                assert_eq!(
                    g.search_from(&pat, re.as_ref(), (cols - 1, last), 0, false, false),
                    expected_rev,
                    "rev {pattern} slow={slow}"
                );
            }
            NO_TEXT.with(|f| f.set(false));
        }

        // Cursor starting in the middle of the W=16 wrapped logical line:
        // forward from (0, 12) finds M003 at (8, 14), then from (9, 14) finds M004 at (1, 19).
        // backward from (0, 15) finds M003 at (8, 14), then from (7, 14) finds M002 at (3, 11).
        let pat = Pattern::new("M00[0-9]");
        let re = Regex::new("M00[0-9]", false).unwrap();
        for slow in [false, true] {
            NO_TEXT.with(|f| f.set(slow));
            assert_eq!(
                g.search_from(&pat, Some(&re), (0, 12), last, false, true),
                Some((8, 14))
            );
            assert_eq!(
                g.search_from(&pat, Some(&re), (9, 14), last, false, true),
                Some((1, 19))
            );
            assert_eq!(
                g.search_from(&pat, Some(&re), (0, 15), 0, false, false),
                Some((8, 14))
            );
            assert_eq!(
                g.search_from(&pat, Some(&re), (7, 14), 0, false, false),
                Some((3, 11))
            );
        }
        NO_TEXT.with(|f| f.set(false));

        // CopyMode count & stepping agree between fast and slow paths.
        for (cmd, pattern) in [
            ("search-forward", "M00[0-9]"),
            ("search-backward", "M00[0-9]"),
            ("search-forward-text", "M003"),
            ("search-backward-text", "SPAN"),
        ] {
            assert_eq!(
                steps(&t, cmd, pattern, false),
                steps(&t, cmd, pattern, true)
            );
        }
    }

    #[test]
    fn wrapped_utf8_wide_combining_and_tabs() {
        let mut t = PaneTerm::new(12, 6, 200);
        // Wrapped multi-byte 1-col UTF-8 (W=3)
        t.feed("caf\u{e9}________caf\u{e9}________caf\u{e9}\r\n".as_bytes());
        // Wrapped wide CJK + emoji spanning boundary
        t.feed("aa\u{4e2d}\u{6587}bb\u{4e2d}\u{6587}cc\u{1f600}dd\u{4e2d}\u{6587}\r\n".as_bytes());
        // Wrapped combining marks + tab
        t.feed("x\te\u{301}____e\u{301}____e\u{301}\r\n".as_bytes());

        for (cmd, pattern) in [
            ("search-forward-text", "caf\u{e9}"),
            ("search-backward-text", "caf\u{e9}"),
            ("search-forward", "caf\u{e9}"),
            ("search-backward", "caf\u{e9}"),
            ("search-forward-text", "\u{4e2d}\u{6587}"),
            ("search-backward-text", "\u{4e2d}\u{6587}"),
            ("search-forward", "\u{4e2d}."),
            ("search-backward", "\u{4e2d}."),
            ("search-forward", "\u{1f600}dd"),
            ("search-backward", "\u{1f600}dd"),
            ("search-forward-text", "e\u{301}"),
            ("search-backward-text", "e\u{301}"),
            ("search-forward", "e\u{301}_+"),
            ("search-backward", "e\u{301}_+"),
            ("search-forward-text", "\t"),
            ("search-backward-text", "\t"),
        ] {
            let fast = steps(&t, cmd, pattern, false);
            let slow = steps(&t, cmd, pattern, true);
            assert_eq!(fast, slow, "{cmd} {pattern:?}");
            assert!(
                fast[0].0.is_some_and(|(c, more)| c > 0 && !more),
                "{cmd} {pattern:?}: {:?}",
                fast[0].0
            );
        }
    }

    #[test]
    fn wrapped_regex_anchors_and_word_boundaries() {
        let mut t = PaneTerm::new(8, 6, 200);
        // Row 0 (wrapped): "alpha be"
        // Row 1 (wrapped): "ta gamma"
        // Row 2 (unwrapped): " delta  "
        t.feed(b"alpha beta gamma delta\r\n");
        // Row 3 (wrapped): "aaaaaaaa"
        // Row 4 (unwrapped): "aaaa    "
        t.feed(b"aaaaaaaaaaaa\r\n");

        for (cmd, pattern) in [
            ("search-forward", "^alpha"),
            ("search-backward", "^alpha"),
            ("search-forward", "^ta"),
            ("search-backward", "^ta"),
            ("search-forward", "delta *$"),
            ("search-backward", "delta *$"),
            ("search-forward", "\\b(alpha|beta|gamma|delta)\\b"),
            ("search-backward", "\\b(alpha|beta|gamma|delta)\\b"),
            ("search-forward", "\\<gamma"),
            ("search-backward", "\\<gamma"),
            ("search-forward", "a+"),
            ("search-backward", "a+"),
        ] {
            let fast = steps(&t, cmd, pattern, false);
            let slow = steps(&t, cmd, pattern, true);
            assert_eq!(fast, slow, "{cmd} {pattern:?}");
        }
    }

    #[test]
    fn wrapped_w16_search_scans_each_row_at_most_once() {
        let peeked = || crate::mode::grid::tests::ROWS_PEEKED.with(std::cell::Cell::get);

        // 1. Plain W=16 wrapped lines: 0 rows peeked as cells!
        let mut t = PaneTerm::new(80, 6, 4000);
        let line = "a".repeat(16 * 80 - 4);
        for _ in 0..50 {
            t.feed(format!("{line}\r\n").as_bytes());
        }
        let g = Grid::clone_of(&t, 80, 6, false).0;
        let last = g.last();
        let before = peeked();
        let pat = Pattern::new("zzzz.*yyyy");
        let re = Regex::new("zzzz.*yyyy", true).unwrap();
        assert_eq!(
            g.search_from(&pat, Some(&re), (0, 0), last, false, true),
            None
        );
        assert_eq!(
            g.search_from(&pat, Some(&re), (79, last), 0, false, false),
            None
        );
        assert_eq!(g.search_from(&pat, None, (0, 0), last, false, true), None);
        assert_eq!(g.search_from(&pat, None, (79, last), 0, false, false), None);
        assert_eq!(
            peeked() - before,
            0,
            "plain W=16 wrapped lines should never be decoded as cells"
        );

        // 2. Wide UTF-8 W=16 wrapped lines: at most ~1 peek per physical row
        //    (previously O(W^2) = ~136 peeks per 16-row logical line!).
        let mut tw = PaneTerm::new(80, 6, 4000);
        let wide_line = "\u{4e2d}".repeat(16 * 40 - 2);
        for _ in 0..20 {
            tw.feed(format!("{wide_line}\r\n").as_bytes());
        }
        let gw = Grid::clone_of(&tw, 80, 6, false).0;
        let last_w = gw.last();
        let total_rows = last_w + 1;
        let before_w = peeked();
        assert_eq!(
            gw.search_from(&pat, Some(&re), (0, 0), last_w, false, true),
            None
        );
        let fwd_peeks = peeked() - before_w;
        assert!(
            fwd_peeks <= total_rows + 16,
            "wide W=16 forward regex peeked {fwd_peeks} times for {total_rows} rows"
        );
    }

    /// Genuine per-row reference `search_from` (no `LogicalLine` multi-row
    /// batching and no `Grid::text` fast path).
    fn ref_search_from(
        grid: &Grid,
        pat: &Pattern,
        re: Option<&Regex>,
        (mut fx, fy): (usize, usize),
        endline: usize,
        wrap: bool,
        down: bool,
    ) -> Option<(usize, usize)> {
        let sx = grid.sx();
        let mut found = None;
        if down {
            for i in fy..=endline {
                found = match re {
                    Some(re) => grid.search_lr_regex(re, i, fx, sx).map(|(px, _)| (px, i)),
                    None => grid.search_lr(pat, i, fx, sx).map(|px| (px, i)),
                };
                if found.is_some() {
                    break;
                }
                fx = 0;
            }
        } else {
            let mut i = fy + 1;
            while endline < i {
                found = match re {
                    Some(re) => grid
                        .search_rl_regex(re, i - 1, 0, fx + 1)
                        .map(|m| grid.search_back_overlap(re, m, i, endline))
                        .map(|(px, py)| (px, py - 1)),
                    None => grid.search_rl(pat, i - 1, 0, fx + 1).map(|px| (px, i - 1)),
                };
                if found.is_some() {
                    break;
                }
                fx = sx - 1;
                i -= 1;
            }
        }
        if found.is_some() || !wrap {
            return found;
        }
        let start = if down { (0, 0) } else { (sx - 1, grid.last()) };
        ref_search_from(grid, pat, re, start, fy, false, down)
    }

    /// Genuine per-row reference `search_marks`.
    fn ref_search_marks(m: &mut CopyMode, pat: &Pattern, regex: bool, visible_only: bool) {
        let re = if regex {
            let Some(re) = pat.regex() else {
                m.search.marks = None;
                return;
            };
            Some(re)
        } else {
            None
        };
        let (sx, sy) = (m.backing.sx(), m.backing.sy());
        let (start, end) = if visible_only {
            m.visible_lines()
        } else {
            (0, m.hsize() + sy)
        };
        m.search.marks = Some(vec![0; sx * sy]);
        m.search.generation = 1;
        let mut nfound = 0usize;
        for py in start..end {
            let mut px = 0;
            loop {
                let found = match &re {
                    Some(re) => m.backing.search_lr_regex(re, py, px, sx),
                    None => m
                        .backing
                        .search_lr(pat, py, px, sx)
                        .map(|x| (x, pat.cells.len())),
                };
                let Some((x, width)) = found else { break };
                nfound += 1;
                let w = m.mark_match(x, py, width, re.is_some());
                if w == 0 {
                    break;
                }
                px = x + w;
            }
        }
        if !visible_only {
            m.set_count(nfound, false);
        }
    }

    /// Genuine per-row reference `CopyMode::search`.
    fn ref_search_step(m: &mut CopyMode, env: &Env, down: bool, mut regex: bool) -> bool {
        let Some(s) = m.search.string.clone() else {
            return false;
        };
        if regex && !has_regex_chars(&s) {
            regex = false;
        }
        m.search.down = down;
        if m.search.timeout {
            return false;
        }
        let visible_only =
            if m.search.all || m.pane_search.as_ref().is_none_or(|(_, r)| *r != regex) {
                m.search.all = false;
                false
            } else {
                m.pane_search.as_ref().is_some_and(|(p, _)| *p == s)
            };
        if !visible_only && m.search.marks.is_some() {
            m.clear_marks();
        }
        m.pane_search = Some((s.clone(), regex));

        let pat = Pattern::new(&s);
        if pat.cells.is_empty() {
            return false;
        }
        let wrap = env.wrap_search;
        let mut from = m.grid_cursor();
        let endline = if down {
            if env.vi {
                from = if m.search.marks.is_some() {
                    m.after_mark(from, wrap)
                } else {
                    m.move_right(from, wrap)
                };
            }
            m.last_row()
        } else {
            from = m.move_left(from, wrap);
            0
        };
        let re = if regex {
            let Some(re) = pat.regex() else {
                return false;
            };
            Some(re)
        } else {
            None
        };
        let Some((px, py)) =
            ref_search_from(&m.backing, &pat, re.as_ref(), from, endline, wrap, down)
        else {
            return false;
        };
        m.scroll_to_pos(env, px, py, true);
        ref_search_marks(m, &pat, regex, visible_only);
        let mut at_cursor = m.grid_cursor();
        if down
            && let Some(at) = m.mark_at(at_cursor.0, at_cursor.1)
            && at > 0
            && m.search.marks.is_some()
            && m.mark(at) == m.mark(at - 1)
        {
            let from = m.after_mark(at_cursor, wrap);
            if let Some((px, py)) =
                ref_search_from(&m.backing, &pat, re.as_ref(), from, endline, wrap, down)
            {
                m.scroll_to_pos(env, px, py, true);
            }
            at_cursor = m.grid_cursor();
        }
        if down {
            if !env.vi {
                let after = m.after_mark(at_cursor, wrap);
                m.set_grid_cursor(after);
            }
        } else if let Some(start) = m.mark_at(at_cursor.0, at_cursor.1) {
            let id = m.mark(start);
            let mut pos = at_cursor;
            while let Some(at) = m.mark_at(pos.0, pos.1) {
                if m.search.marks.is_none() || m.mark(at) != id {
                    break;
                }
                m.set_grid_cursor(pos);
                if at == 0 {
                    break;
                }
                pos = m.move_left(pos, false);
            }
        }
        true
    }

    #[derive(Debug, PartialEq, Eq)]
    struct SearchSnapshot {
        info: Option<(i64, bool)>,
        cursor: (usize, usize),
        oy: usize,
        matched: String,
        marks: Option<Vec<u8>>,
    }

    fn snapshot_of(m: &CopyMode) -> SearchSnapshot {
        SearchSnapshot {
            info: m.search_info().2,
            cursor: m.cursor(),
            oy: m.oy,
            matched: m.search_match(),
            marks: m.search.marks.clone(),
        }
    }

    fn test_env(vi: bool, wrap_search: bool) -> Env {
        Env {
            vi,
            line_numbers: 0,
            separators: String::new(),
            wrap_search,
            mouse: false,
            slider: None,
            dragging: false,
        }
    }

    /// Run `init_cmds` then `cmd pattern`, `search-again` x2, `search-reverse`
    /// x2 on both the production fast path and the genuine per-row reference
    /// oracle, asserting full state parity at every step.
    fn assert_matches_per_row_reference(
        t: &PaneTerm,
        env: &Env,
        init_cmds: &[&str],
        cmd: &str,
        pattern: &str,
        ctx: &str,
    ) -> Vec<SearchSnapshot> {
        let size = (usize::from(t.cols()), usize::from(t.rows()));
        let mut fast = CopyMode::new(t, size, false, (false, false), false, None);
        let mut oracle = CopyMode::new(t, size, false, (false, false), false, None);
        for &ic in init_cmds {
            fast.command(env, ic, &[], false).unwrap();
            oracle.command(env, ic, &[], false).unwrap();
        }

        let down = cmd.starts_with("search-forward");
        let regex = !cmd.ends_with("-text");
        oracle.search.string = Some(pattern.to_owned());
        oracle.search.kind = if down {
            SearchKind::Down
        } else {
            SearchKind::Up
        };
        oracle.search.regex = regex;
        oracle.search.timeout = false;

        let mut fast_snaps = Vec::with_capacity(5);
        for (step_idx, (c, args)) in [
            (cmd, vec![pattern.to_owned()]),
            ("search-again", vec![]),
            ("search-again", vec![]),
            ("search-reverse", vec![]),
            ("search-reverse", vec![]),
        ]
        .into_iter()
        .enumerate()
        {
            NO_TEXT.with(|f| f.set(false));
            fast.command(env, c, &args, false).unwrap();
            NO_TEXT.with(|f| f.set(true));
            if step_idx == 0 {
                ref_search_step(&mut oracle, env, down, regex);
            } else {
                let reverse = c == "search-reverse";
                let step_down = match oracle.search.kind {
                    SearchKind::Off => continue,
                    SearchKind::Down => !reverse,
                    SearchKind::Up => reverse,
                };
                let step_regex = oracle.search.regex;
                ref_search_step(&mut oracle, env, step_down, step_regex);
            }
            NO_TEXT.with(|f| f.set(false));

            let fs = snapshot_of(&fast);
            let os = snapshot_of(&oracle);
            assert_eq!(
                fs, os,
                "{ctx} step {step_idx} ({c} {pattern:?} vi={} wrap={})",
                env.vi, env.wrap_search
            );
            fast_snaps.push(fs);
        }
        fast_snaps
    }

    /// B1: Patterns that can match the empty string (e.g. `x*`, `[0-9]*`) on
    /// wrapped lines skip the empty match for one row and still find matches
    /// on subsequent rows.
    #[test]
    fn b1_empty_matchable_regex_on_wrapped_line() {
        let mut t = PaneTerm::new(10, 4, 100);
        t.feed(b"abcdefghijxxxdef\r\n");
        let env = test_env(false, true);

        let snaps = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-backward",
            "x*",
            "b1 x* backward",
        );
        assert_eq!(snaps[0].info, Some((1, false)));
        assert_eq!(snaps[0].cursor, (0, 1));
        assert_eq!(snaps[0].matched, "xxx");

        let snaps_fwd = assert_matches_per_row_reference(
            &t,
            &env,
            &["cursor-up", "start-of-line"],
            "search-forward",
            "x*",
            "b1 x* forward",
        );
        assert_eq!(snaps_fwd[0].info, Some((1, false)));
        assert_eq!(snaps_fwd[0].matched, "xxx");

        let mut t2 = PaneTerm::new(10, 4, 100);
        t2.feed(b"abcdefghij123def\r\n");
        let snaps_digits = assert_matches_per_row_reference(
            &t2,
            &env,
            &[],
            "search-backward",
            "[0-9]*",
            "b1 [0-9]* backward",
        );
        assert_eq!(snaps_digits[0].info, Some((1, false)));
        assert_eq!(snaps_digits[0].cursor, (0, 1));
        assert_eq!(snaps_digits[0].matched, "123");
    }

    /// B2: Backward regex overlap suppression only steps back when the row
    /// directly above (`start_row - 1`) has a match ending at the same cell.
    #[test]
    fn b2_backward_regex_overlap_requires_adjacent_row() {
        let mut t = PaneTerm::new(6, 4, 100);
        t.feed(b"   b1abxBBaabb  aaB bba1x\r\n\r\n");
        let env = test_env(true, true);
        let init = [
            "cursor-up",
            "cursor-up",
            "cursor-up",
            "cursor-right",
            "cursor-right",
            "cursor-right",
        ];
        let snaps = assert_matches_per_row_reference(
            &t,
            &env,
            &init,
            "search-backward",
            "x.+",
            "b2 x.+ repeat",
        );
        // First search lands on the first `x` (row 1, col 1) with scroll oy=3.
        assert_eq!(snaps[0].info, Some((2, false)));
        assert_eq!(snaps[0].cursor, (1, 1));
        assert_eq!(snaps[0].oy, 3);
        // `search-again` must move from (1, 1) scroll 3 to (1, 0) scroll 2
        // (matching tmux 3.8a, not getting stuck!).
        assert_eq!(snaps[1].cursor, (1, 0));
        assert_eq!(snaps[1].oy, 2);

        // Multi-row continuous overlap (every row has a match ending at the
        // same cell) must still collapse back to the earliest row.
        let mut t_cont = PaneTerm::new(6, 4, 100);
        t_cont.feed(b"bbxaaaaaaaaaaaaaaaaaaa\r\n");
        assert_matches_per_row_reference(
            &t_cont,
            &env,
            &[],
            "search-backward",
            "x.+|a+",
            "b2 continuous overlap",
        );
    }

    /// B3: A match crossing the bottom of the visible viewport must advance
    /// using the unclipped end cell so matches on subsequent off-screen rows
    /// are still counted.
    #[test]
    fn b3_match_crossing_bottom_of_screen_counts_correctly() {
        let env = test_env(true, true);

        // Regex repro: 2x4 pane, vi keys, `a 1Bbaabbba`, cursor up 1 & right 1,
        // `search-forward '[ab]+'` must count 6.
        let mut t1 = PaneTerm::new(2, 4, 100);
        t1.feed(b"a 1Bbaabbba\r\n");
        let snaps = assert_matches_per_row_reference(
            &t1,
            &env,
            &["cursor-up", "cursor-right"],
            "search-forward",
            "[ab]+",
            "b3 [ab]+",
        );
        assert_eq!(snaps[0].info, Some((6, false)));

        // Plain-text repro: literal `aa` crossing the bottom of a 2x4 viewport
        // into off-screen rows below must count all 3 occurrences.
        let mut t2 = PaneTerm::new(2, 4, 100);
        t2.feed(b"x1Bbaaaaaa\r\n");
        let snaps_lit = assert_matches_per_row_reference(
            &t2,
            &env,
            &["cursor-up", "cursor-right"],
            "search-forward-text",
            "aa",
            "b3 literal aa",
        );
        assert_eq!(snaps_lit[0].info, Some((3, false)));
    }

    /// B4: Both the 200 ms `SEARCH_ALL_TIMEOUT` and the 10 s `SEARCH_TIMEOUT`
    /// are enforced WITHIN a single very long wrapped logical line (both
    /// during loading and during regex/plain marking loops).
    #[test]
    fn b4_long_wrapped_line_respects_deadline() {
        // Build a 3,000-row wrapped logical line (240,000 cells >> SEARCH_MAX_LINE)
        // followed by a few short visible rows.
        let mut t = PaneTerm::new(80, 6, 4000);
        let chunk = "a".repeat(80 * 500);
        for _ in 0..6 {
            t.feed(chunk.as_bytes());
        }
        t.feed(b"\r\nvisible1\r\nvisible2\r\nvisible3\r\nvisible4\r\nvisible5\r\n");
        let size = (usize::from(t.cols()), usize::from(t.rows()));

        // 1. Off-screen long wrapped line with regex: tight `all_timeout` (10 ms)
        //    must stop well before finishing all 3,000 rows, then mark visible lines.
        let mut m = CopyMode::new(&t, size, false, (false, false), false, None);
        m.search.string = Some("a+".to_owned());
        let pat = Pattern::new("a+");
        let t0 = Instant::now();
        assert!(m.search_marks_with_timeouts(
            Some(&pat),
            true,
            false,
            Duration::from_millis(10),
            Duration::from_secs(5),
        ));
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "off-screen wrapped regex blew past all_timeout: {elapsed:?}"
        );
        assert!(m.search.more, "expected partial count (stopped=true)");
        assert!(!m.search.timeout);

        // 2. On-screen long wrapped line (viewport at tail of the wrapped line,
        //    so `visible_lines()` starts at row 0): tight `hard_timeout` (20 ms)
        //    must abort within the single logical line and set `search.timeout`.
        let mut t_on = PaneTerm::new(80, 6, 4000);
        for _ in 0..6 {
            t_on.feed(chunk.as_bytes());
        }
        let mut m_on = CopyMode::new(&t_on, size, false, (false, false), false, None);
        m_on.search.string = Some("a+".to_owned());
        let t1 = Instant::now();
        assert!(m_on.search_marks_with_timeouts(
            Some(&pat),
            true,
            true,
            Duration::from_millis(10),
            Duration::from_millis(20),
        ));
        let elapsed_on = t1.elapsed();
        assert!(
            elapsed_on < Duration::from_millis(500),
            "on-screen wrapped regex blew past hard_timeout: {elapsed_on:?}"
        );
        assert!(m_on.search.timeout, "expected hard timeout flag");
        assert!(m_on.search.marks.is_none(), "marks cleared on timeout");

        // 3. Plain-text search on a long wrapped line with 0 ms deadline must
        //    also break cleanly inside loading/marking.
        let mut m_plain = CopyMode::new(&t, size, false, (false, false), false, None);
        m_plain.search.string = Some("a".to_owned());
        let pat_plain = Pattern::new("a");
        let t2 = Instant::now();
        assert!(m_plain.search_marks_with_timeouts(
            Some(&pat_plain),
            false,
            false,
            Duration::from_micros(1),
            Duration::from_secs(5),
        ));
        assert!(t2.elapsed() < Duration::from_millis(500));
        assert!(m_plain.search.more);
    }

    /// B5: When a regex match ends mid-cluster on a combining mark
    /// (`abe\u{301}cd`, `search-backward '.'`), `pos_byte` advances to the
    /// start of `end_cell` so the rest of the row (`c`, `d`, spaces) is marked
    /// and searchable.
    #[test]
    fn b5_combining_mark_mid_cluster_match_marks_entire_row() {
        let mut t = PaneTerm::new(10, 4, 100);
        t.feed("abe\u{301}cd\r\n".as_bytes());
        let env = test_env(false, true);

        let snaps = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-backward",
            ".",
            "b5 abe\\u{301}cd backward .",
        );
        // Every cell across the 10x4 screen (40 cells) is marked and counted,
        // including `c`, `d`, and the trailing spaces after `e\u{301}`.
        assert_eq!(snaps[0].info, Some((40, false)));
        let marks = snaps[0].marks.as_ref().expect("marks present");
        assert!(
            marks[..10].iter().all(|&m| m != 0),
            "entire row 0 must be marked: {:?}",
            &marks[..10]
        );

        // Also test multi-combining-mark cluster across a wrapped line.
        let mut t2 = PaneTerm::new(6, 4, 100);
        t2.feed("abe\u{301}\u{302}cdxyz\r\n".as_bytes());
        let snaps2 = assert_matches_per_row_reference(
            &t2,
            &env,
            &[],
            "search-backward",
            ".",
            "b5 multi-mark wrapped .",
        );
        assert_eq!(snaps2[0].info, Some((24, false)));
        let marks2 = snaps2[0].marks.as_ref().expect("marks present");
        assert!(marks2[..12].iter().all(|&m| m != 0));
    }

    /// N1: Exact tmux 3.8a parity when a wide character occupies the last two
    /// columns of a logical line (`bbbbaaxx中` at 10 cols).
    #[test]
    fn n1_trailing_wide_char_last_column_matches_tmux_3_8a() {
        let mut t = PaneTerm::new(10, 4, 100);
        t.feed("bbbbaaxx\u{4e2d}\r\n".as_bytes());
        let env = test_env(false, true);

        // search-backward 'a+': tmux 3.8a finds nothing (width 0 discarded by rl_regex).
        let back_a = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-backward",
            "a+",
            "n1 backward a+",
        );
        assert_eq!(back_a[0].info, Some((0, false)));
        assert_eq!(back_a[0].cursor, (0, 1));

        // search-forward 'a+': tmux 3.8a jumps to col 9, row 0, count=1, match="".
        let fwd_a = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-forward",
            "a+",
            "n1 forward a+",
        );
        assert_eq!(fwd_a[0].info, Some((1, false)));
        assert_eq!(fwd_a[0].cursor, (9, 0));
        assert_eq!(fwd_a[0].matched, "");

        // search-backward '中+': tmux 3.8a jumps to col 9, row 0, count=1.
        let back_wide = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-backward",
            "\u{4e2d}+",
            "n1 backward 中+",
        );
        assert_eq!(back_wide[0].info, Some((1, false)));
        assert_eq!(back_wide[0].cursor, (9, 0));

        // Plain-text search-backward-text 'aa' still finds (4, 0).
        let plain_aa = assert_matches_per_row_reference(
            &t,
            &env,
            &[],
            "search-backward-text",
            "aa",
            "n1 plain aa",
        );
        assert_eq!(plain_aa[0].info, Some((1, false)));
        assert_eq!(plain_aa[0].cursor, (4, 0));
        assert_eq!(plain_aa[0].matched, "aa");

        // Wrapped line ending in trailing wide char: matches tmux 3.8a (no match).
        let mut t_wrap = PaneTerm::new(10, 4, 100);
        t_wrap.feed("aaaaaaaaaabbbbbbbb\u{4e2d}\r\n".as_bytes());
        let wrap_a = assert_matches_per_row_reference(
            &t_wrap,
            &env,
            &[],
            "search-backward",
            "a+",
            "n1 wrapped trailing wide a+",
        );
        assert_eq!(wrap_a[0].info, Some((0, false)));

        // Wide char NOT at the end of the logical line: normal match at (4, 0).
        let mut t_mid = PaneTerm::new(10, 4, 100);
        t_mid.feed("bbbbaaxx\u{4e2d}hello\r\n".as_bytes());
        let mid_a = assert_matches_per_row_reference(
            &t_mid,
            &env,
            &[],
            "search-backward",
            "a+",
            "n1 non-trailing wide a+",
        );
        assert_eq!(mid_a[0].info, Some((1, false)));
        assert_eq!(mid_a[0].cursor, (4, 0));
        assert_eq!(mid_a[0].matched, "aa");
    }

    /// N2: Differential fuzz test comparing the production logical-line fast
    /// path against the genuine per-row baseline reference across 1,600 random
    /// screens (wrapped lines, wide chars, trailing wide chars, combining
    /// marks, tabs, styled text, vi/emacs keys, scroll positions, empty-match
    /// regexes, anchors, overlaps, bottom-of-screen clipping).
    #[test]
    fn differential_fuzz_against_per_row_reference() {
        let dims: &[(u16, u16)] = &[(2, 4), (4, 3), (6, 4), (8, 4), (10, 4), (12, 5)];
        let tokens: &[&str] = &[
            "a",
            "b",
            "A",
            "B",
            "x",
            "1",
            " ",
            "aa",
            "bb",
            "ab",
            "xa",
            "\u{e9}",
            "caf\u{e9}",
            "\u{4e2d}",
            "\u{6587}",
            "e\u{301}",
            "\t",
            "\x1b[31ma\x1b[m",
        ];
        let queries: &[(&str, &str)] = &[
            ("search-forward", "[ab]+"),
            ("search-backward", "[ab]+"),
            ("search-forward", "x.+"),
            ("search-backward", "x.+"),
            ("search-forward", "x*"),
            ("search-backward", "x*"),
            ("search-backward", "[0-9]*"),
            ("search-forward", "a?"),
            ("search-backward", "a+"),
            ("search-forward", "a+"),
            ("search-backward", "."),
            ("search-forward", "^[ab]+"),
            ("search-backward", "^[ab]+"),
            ("search-backward", "a+$"),
            ("search-forward", "\\ba"),
            ("search-backward", "\\<a"),
            ("search-backward", "a\\>"),
            ("search-forward", "\u{4e2d}."),
            ("search-backward", "\u{e9}+"),
            ("search-forward", "e\u{301}."),
            ("search-forward-text", "aa"),
            ("search-backward-text", "aa"),
            ("search-forward-text", "Aa"),
            ("search-backward-text", "ab"),
            ("search-backward-text", "caf\u{e9}"),
            ("search-forward-text", "\u{4e2d}"),
            ("search-backward-text", "e\u{301}"),
            ("search-forward-text", "\t"),
            ("search-backward", "zzz+"),
            ("search-forward", "(a*|ab|)*x"),
            ("search-backward", "(a*|ab|)*x"),
            ("search-forward", "((a*|b)|)+x"),
            ("search-backward", "((a*|b)|)+x"),
            ("search-forward", "([ab]+)\\1"),
            ("search-backward", "([ab]+)\\1"),
        ];

        for seed in 1u64..=1600 {
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xbf58_476d_1ce4_e5b9;
            let mut next = |n: usize| -> usize {
                rng ^= rng >> 12;
                rng ^= rng << 25;
                rng ^= rng >> 27;
                usize::try_from(rng.wrapping_mul(0x2545_f491_4f6c_dd1d) % u64::try_from(n).unwrap())
                    .unwrap()
            };

            let (cols, rows) = dims[next(dims.len())];
            let mut t = PaneTerm::new(cols, rows, 200);
            let nlines = 1 + next(8);
            let mut out = String::new();
            for _ in 0..nlines {
                let ntoks = next(22);
                for _ in 0..ntoks {
                    out.push_str(tokens[next(tokens.len())]);
                }
                out.push_str("\r\n");
            }
            t.feed(out.as_bytes());

            let (cmd, pattern) = queries[next(queries.len())];
            let vi = next(2) == 0;
            let wrap = next(2) == 0;
            let env = test_env(vi, wrap);

            let mut init_cmds: Vec<&str> = Vec::new();
            init_cmds.extend(std::iter::repeat_n("cursor-up", next(6)));
            init_cmds.extend(std::iter::repeat_n("cursor-right", next(usize::from(cols))));

            assert_matches_per_row_reference(
                &t,
                &env,
                &init_cmds,
                cmd,
                pattern,
                &format!("fuzz seed={seed} dims={cols}x{rows}"),
            );
        }
    }

    /// Emacs keys, `wrap-search`, history, and a match that ends at the
    /// grid's last cell: the cell after it is the grid's first, above the
    /// view. The view stays, the cursor is drawn on the last row, and the
    /// next search goes on from the first cell (tmux 3.8: `search-again`
    /// finds the first `Z`, `search-reverse` the last again).
    #[test]
    fn a_match_at_the_last_cell_wraps_the_next_search_to_the_top() {
        let mut t = PaneTerm::new(20, 5, 100);
        t.feed(b"Zfirst\r\n");
        for i in 0..20 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        t.feed(format!("{:19}Z", "").as_bytes());
        let env = test_env(false, true);
        let at_last = || {
            let mut m = CopyMode::new(&t, (20, 5), false, (false, false), false, None);
            let hsize = m.hsize();
            assert!(hsize > 0);
            m.command(&env, "start-of-line", &[], false).unwrap();
            m.command(&env, "search-forward-text", &["Z".to_owned()], false)
                .unwrap();
            assert_eq!((m.cursor(), m.scroll_position()), ((0, 4), 0));
            m
        };
        let run = |m: &mut CopyMode, name: &str| {
            m.command(&env, name, &[], false).unwrap();
            (m.cursor(), m.scroll_position())
        };

        let mut m = at_last();
        let hsize = m.hsize();
        assert_eq!(run(&mut m, "search-again"), ((1, 0), hsize));
        assert_eq!(run(&mut m, "search-again"), ((0, 4), 0));
        assert_eq!(run(&mut at_last(), "search-reverse"), ((19, 4), 0));

        // Any other command moves the cursor from where it is drawn, and a
        // search after it starts there: at the last `Z` once more.
        let mut m = at_last();
        assert_eq!(run(&mut m, "cursor-up"), ((0, 3), 0));
        assert_eq!(run(&mut m, "cursor-down"), ((0, 4), 0));
        assert_eq!(run(&mut m, "search-again"), ((0, 4), 0));
        for name in crate::mode::copy::TMUX_COMMANDS {
            let _ = at_last().command(&env, name, &[], false);
        }
        at_last().resize(10, 3);

        // A live upgrade between the two searches changes neither.
        let upgraded = |m: &CopyMode| {
            let now = std::time::Instant::now();
            CopyMode::import(&m.export(now), now, &t).unwrap()
        };
        let mut m = upgraded(&at_last());
        assert_eq!(run(&mut m, "search-again"), ((1, 0), hsize));
        let mut m = at_last();
        run(&mut m, "cursor-up");
        run(&mut m, "cursor-down");
        assert_eq!(run(&mut upgraded(&m), "search-again"), ((0, 4), 0));
    }

    /// Exercise the `> SEARCH_MAX_LINE` (2000 cells) regex fallback and the
    /// `> SEARCH_NON_PLAIN_BATCH_ROWS` (256 rows) non-plain literal fallback
    /// against the genuine per-row reference oracle.
    #[test]
    fn long_wrapped_fallbacks_match_per_row_reference() {
        let env = test_env(true, true);

        // 1. Regex fallback: 20 cols x 120 wrapped rows = 2,400 cells > SEARCH_MAX_LINE.
        let mut t_re = PaneTerm::new(20, 4, 300);
        let mut long_re = "a".repeat(20 * 119);
        long_re.replace_range(5..8, "xbb");
        long_re.replace_range(1200..1204, "xccc");
        long_re.replace_range(2350..2354, "xddd");
        t_re.feed(long_re.as_bytes());
        t_re.feed(b"\r\n");
        for (cmd, pat) in [
            ("search-forward", "x[b-d]+"),
            ("search-backward", "x[b-d]+"),
            ("search-backward", "x*"),
            ("search-forward", "^a+"),
        ] {
            assert_matches_per_row_reference(&t_re, &env, &[], cmd, pat, "long regex fallback");
        }

        // 2. Non-plain literal fallback: 10 cols x 270 wrapped rows with wide
        //    chars & tabs (> SEARCH_NON_PLAIN_BATCH_ROWS = 256).
        let mut t_np = PaneTerm::new(10, 4, 400);
        let mut long_np = String::new();
        for i in 0..270 {
            if i == 10 || i == 260 {
                long_np.push_str("\u{4e2d}aa\tbb");
            } else {
                long_np.push_str("cccccccc\u{4e2d}");
            }
        }
        t_np.feed(long_np.as_bytes());
        t_np.feed(b"\r\n");
        for (cmd, pat) in [
            ("search-forward-text", "aa"),
            ("search-backward-text", "aa"),
            ("search-forward-text", "\u{4e2d}"),
            ("search-backward-text", "\t"),
        ] {
            assert_matches_per_row_reference(
                &t_np,
                &env,
                &[],
                cmd,
                pat,
                "long non-plain literal fallback",
            );
        }
    }

    /// Grouped and backreference regexes that hit NFA capture-walk dead-ends
    /// or backreference step limits on one physical row of a wrapped line must
    /// still match later rows, matching the per-row tmux behaviour.
    #[test]
    fn grouped_and_backref_regexes_match_per_row_reference() {
        let env = test_env(true, true);

        let mut t1 = PaneTerm::new(10, 4, 50);
        t1.feed(b"babxccccccax\r\n");
        for cmd in ["search-forward", "search-backward"] {
            assert_matches_per_row_reference(
                &t1,
                &env,
                &[],
                cmd,
                "(a*|ab|)*x",
                "grouped capture dead-end 1",
            );
        }

        let mut t2 = PaneTerm::new(10, 4, 50);
        t2.feed(b"bxccccccccax\r\n");
        for cmd in ["search-forward", "search-backward"] {
            assert_matches_per_row_reference(
                &t2,
                &env,
                &[],
                cmd,
                "((a*|b)|)+x",
                "grouped capture dead-end 2",
            );
        }

        let mut t3 = PaneTerm::new(40, 20, 50);
        let mut s = "a".repeat(80);
        s.push_str(&"-".repeat(40));
        s.push_str("foo foo\r\n");
        t3.feed(s.as_bytes());
        for cmd in ["search-forward", "search-backward"] {
            assert_matches_per_row_reference(
                &t3,
                &env,
                &[],
                cmd,
                "([a-z]+).*\\1",
                "backref step-limit fallback",
            );
        }
    }
}
