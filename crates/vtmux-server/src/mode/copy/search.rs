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
        let sx = grid.sx();
        self.start_y = start_y;
        self.text.clear();
        self.cell_offsets.clear();
        self.all_plain_text = true;

        let mut y = start_y;
        loop {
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
                    while y < max_y && grid.is_wrapped(y) {
                        y += 1;
                    }
                    self.end_y = y;
                    return y;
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
            if !wrapped || y >= max_y {
                self.end_y = y;
                break;
            }
            y += 1;
        }
        self.all_ascii = self.all_plain_text && self.text.len() == (self.end_y - start_y + 1) * sx;
        self.end_y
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
            save = Some((start_cell - row_base, width));
            pos_cell = end_cell;
            pos_byte += range.end;
        }
        save
    }

    /// Forward regex jump on this logical line for matches starting in
    /// `min_cell..=max_cell`.
    fn search_fwd_regex(
        &mut self,
        re: &Regex,
        anchored: bool,
        min_cell: usize,
        max_cell: usize,
        sx: usize,
    ) -> Option<(usize, usize)> {
        if !anchored {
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
        anchored: bool,
        max_cell: usize,
        sx: usize,
    ) -> Option<(usize, usize)> {
        if !anchored {
            let mut pos_cell = 0;
            let mut pos_byte = 0;
            let mut best: Option<(usize, usize)> = None;
            while let Ok(Some(range)) = re.span_with(&self.text[pos_byte..], false) {
                if range.is_empty() {
                    break;
                }
                let start_cell = self.byte_to_start_cell_from(pos_cell, pos_byte + range.start);
                if start_cell > max_cell {
                    break;
                }
                let end_cell = self.byte_to_end_cell_from(start_cell, pos_byte + range.end);
                // If this match starts at col 0 of a continuation row and ends
                // at the exact same cell as a previous match that crossed into
                // this row, keep the earlier start (`search_back_overlap`).
                let is_overlap = start_cell.is_multiple_of(sx)
                    && start_cell > 0
                    && best.is_some_and(|(_, prev_end)| prev_end == end_cell);
                if !is_overlap {
                    best = Some((start_cell, end_cell));
                }
                let start_row = start_cell / sx;
                let next_row_cell = (start_row + 1) * sx;
                if end_cell > next_row_cell && next_row_cell <= max_cell {
                    pos_cell = next_row_cell;
                    pos_byte = self.cell_to_byte(pos_cell);
                } else if end_cell > max_cell {
                    break;
                } else {
                    pos_cell = end_cell;
                    pos_byte += range.end;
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
    #[cfg(test)]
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
    #[cfg(test)]
    fn search_lr(&self, pat: &Pattern, py: usize, first: usize, last: usize) -> Option<usize> {
        (first..last).find(|&ax| self.matches_at(pat, ax, py))
    }

    /// `window_copy_search_rl`: the last one.
    #[cfg(test)]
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

    /// Line `y` and any lines it wraps onto (up to `max_cells` cells, at
    /// least `sx`) concatenated in `out`, when every line in the chain
    /// reads as text ([`Grid::text`]). Returns `(first_bytes, total_cells)`
    /// where `first_bytes` is the byte length of line `y`'s own text in
    /// `out`. Returns `None` if any line in the chain cannot be read as
    /// text, or if `need_full` is set and the wrapped chain continues past
    /// `max_cells`.
    fn wrapped_plain_text(
        &self,
        y: usize,
        max_cells: usize,
        need_full: bool,
        out: &mut String,
        scratch: &mut String,
    ) -> Option<(usize, usize)> {
        let wrapped = self.text(y, out)?;
        let first_bytes = out.len();
        let sx = self.sx();
        let mut cells = sx;
        if !wrapped {
            return Some((first_bytes, cells));
        }
        let last = self.last();
        let mut cur = y;
        let mut cur_wrapped = true;
        while cur_wrapped && cur < last && cells < max_cells {
            cur += 1;
            cur_wrapped = self.text(cur, scratch)?;
            out.push_str(scratch);
            cells += sx;
        }
        if need_full && cur_wrapped && cur < last {
            return None;
        }
        Some((first_bytes, cells))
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
        let anchored = re.is_some_and(Regex::has_start_anchor);
        let mut line = LogicalLine::new();
        let mut y = fy;
        while y <= endline {
            let end_y = line.load_from(self, y, self.last(), skip_text, re.is_some());
            let search_end_y = end_y.min(endline);
            let rows_in_range = search_end_y - y + 1;
            let max_cell = rows_in_range * sx - 1;
            let total_cells = (end_y - y + 1) * sx;
            let found = match re {
                Some(re) if total_cells <= SEARCH_MAX_LINE => {
                    let m = line.search_fwd_regex(re, anchored, fx, max_cell, sx);
                    #[cfg(test)]
                    if m.is_none() && line.all_plain_text && !anchored && fx == 0 {
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                    }
                    m
                }
                Some(re) => {
                    let mut cur_fx = fx;
                    let mut res = None;
                    for py in y..=search_end_y {
                        if let Some((px, _)) = self.search_lr_regex(re, py, cur_fx, sx) {
                            res = Some((px, py));
                            break;
                        }
                        cur_fx = 0;
                    }
                    res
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
                    let mut res = None;
                    for row_idx in 0..rows_in_range {
                        if let Some(px) =
                            (cur_fx..sx).find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                        {
                            res = Some((px, y + row_idx));
                            break;
                        }
                        cur_fx = 0;
                    }
                    res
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

    /// Load the logical line ending at `cur_y` (known unwrapped) going
    /// backwards down to `endline`, using a 1-row lookahead in `scratch` so
    /// every physical row is read from [`Grid::text`] at most once in
    /// strictly monotonic reverse order.
    fn load_rev_unwrapped(
        &self,
        line: &mut LogicalLine,
        (cur_y, endline): (usize, usize),
        (skip_text, need_text): (bool, bool),
        scratch: &mut RevScratch,
    ) -> usize {
        let sx = self.sx();
        let finish_single = |line: &mut LogicalLine| {
            line.start_y = cur_y;
            line.end_y = cur_y;
            line.cell_offsets.clear();
            line.all_plain_text = true;
            line.all_ascii = line.text.len() == sx;
            cur_y
        };
        let cur_is_plain = if scratch.pending_y == Some(cur_y) {
            scratch.pending_y = None;
            std::mem::swap(&mut line.text, &mut scratch.pending_buf);
            true
        } else {
            skip_text && self.text(cur_y, &mut line.text).is_some()
        };

        if !cur_is_plain {
            let mut start_y = cur_y;
            while start_y > endline && self.is_wrapped(start_y - 1) {
                start_y -= 1;
            }
            line.load(self, start_y, cur_y, skip_text, need_text);
            return start_y;
        }
        if cur_y == endline {
            return finish_single(line);
        }

        match self.text(cur_y - 1, &mut scratch.pending_buf) {
            Some(false) => {
                scratch.pending_y = Some(cur_y - 1);
                finish_single(line)
            }
            Some(true) => {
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
                            start_y = prev;
                            while start_y > endline && self.is_wrapped(start_y - 1) {
                                start_y -= 1;
                            }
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
                start_y
            }
            None => {
                if self.is_wrapped(cur_y - 1) {
                    let mut start_y = cur_y - 1;
                    while start_y > endline && self.is_wrapped(start_y - 1) {
                        start_y -= 1;
                    }
                    line.load(self, start_y, cur_y, skip_text, need_text);
                    start_y
                } else {
                    finish_single(line)
                }
            }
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
        let anchored = re.is_some_and(Regex::has_start_anchor);
        let mut line = LogicalLine::new();
        let mut scratch = RevScratch::default();
        let mut y_plus_1 = fy + 1;
        let mut first_iter = true;
        while endline < y_plus_1 {
            let cur_y = y_plus_1 - 1;
            let mut end_y = cur_y;
            if first_iter {
                first_iter = false;
                while end_y < self.last() && self.is_wrapped(end_y) {
                    end_y += 1;
                }
            }
            let start_y = if end_y == cur_y {
                self.load_rev_unwrapped(
                    &mut line,
                    (cur_y, endline),
                    (skip_text, re.is_some()),
                    &mut scratch,
                )
            } else {
                let mut sy = cur_y;
                while sy > endline && self.is_wrapped(sy - 1) {
                    sy -= 1;
                }
                line.load(self, sy, end_y, skip_text, re.is_some());
                sy
            };
            let rows_in_range = cur_y - start_y + 1;
            let max_cell = (cur_y - start_y) * sx + fx;
            let total_cells = (end_y - start_y + 1) * sx;
            let found = match re {
                Some(re) if total_cells <= SEARCH_MAX_LINE => {
                    let m = line.search_rev_regex(re, anchored, max_cell, sx);
                    #[cfg(test)]
                    if m.is_none() && line.all_plain_text && !anchored {
                        tests::TEXT_SKIPPED.with(|n| n.set(n.get() + rows_in_range));
                    }
                    m
                }
                Some(re) => {
                    let mut cur_fx = fx;
                    let mut res = None;
                    for py in (start_y..=cur_y).rev() {
                        if let Some(m) = self.search_rl_regex(re, py, 0, cur_fx + 1) {
                            let (px, ppy) = self.search_back_overlap(re, m, py + 1, endline);
                            res = Some((px, ppy - 1));
                            break;
                        }
                        cur_fx = sx - 1;
                    }
                    res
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
                None => {
                    let rows: Vec<_> = (start_y..=end_y).map(|r| self.peek(r)).collect();
                    let mut cur_fx = fx;
                    let mut res = None;
                    for row_idx in (0..rows_in_range).rev() {
                        if let Some(px) = (0..=cur_fx)
                            .rev()
                            .find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                        {
                            res = Some((px, start_y + row_idx));
                            break;
                        }
                        cur_fx = sx - 1;
                    }
                    res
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

    /// The cursor's grid position.
    fn grid_cursor(&self) -> (usize, usize) {
        (self.cx, self.abs(self.cy))
    }

    /// Put the cursor at grid position `(x, y)` without scrolling.
    fn set_grid_cursor(&mut self, (x, y): (usize, usize)) {
        self.cx = x;
        self.cy = y + self.oy - self.hsize();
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
        let (sx, sy) = (self.backing.sx(), self.backing.sy());
        let start_time = Instant::now();
        let (mut start, mut end, mut stop) = if visible_only {
            let (s, e) = self.visible_lines();
            (s, e, None)
        } else {
            (0, self.hsize() + sy, Some(start_time + SEARCH_ALL_TIMEOUT))
        };
        let mut nfound = 0usize;
        let mut stopped = false;
        let (shown_from, shown_to) = self.visible_lines();
        let skip_text = !text_paths_off();
        let anchored = re.as_ref().is_some_and(Regex::has_start_anchor);
        let mut line = LogicalLine::new();
        loop {
            self.search.marks = Some(vec![0; sx * sy]);
            self.search.generation = 1;
            let mut py = start;
            while py < end {
                let end_y = line.load_from(
                    &self.backing,
                    py,
                    self.backing.last(),
                    skip_text,
                    re.is_some(),
                );
                let visible = py < shown_to && end_y >= shown_from;
                let search_end_y = end_y.min(end - 1);
                nfound += self.mark_logical_line(
                    &mut line,
                    pat,
                    re.as_ref(),
                    anchored,
                    (py, search_end_y, end_y),
                    visible,
                );
                py = end_y + 1;
                let now = Instant::now();
                if now - start_time > SEARCH_TIMEOUT {
                    self.search.timeout = true;
                    break;
                }
                if stop.is_some_and(|s| now > s) {
                    stopped = true;
                    break;
                }
            }
            if self.search.timeout {
                self.clear_marks();
                return true;
            }
            if stopped && stop.is_some() {
                // Too slow for all of history: just what is in view.
                (start, end) = self.visible_lines();
                stop = None;
                continue;
            }
            break;
        }
        if !visible_only {
            self.set_count(nfound, stopped);
        }
        true
    }

    /// Count (and mark, when `visible`) all matches starting in
    /// `py..=search_end_y` of the loaded logical line `py..=end_y`.
    fn mark_logical_line(
        &mut self,
        line: &mut LogicalLine,
        pat: &Pattern,
        re: Option<&Regex>,
        anchored: bool,
        (py, search_end_y, end_y): (usize, usize, usize),
        visible: bool,
    ) -> usize {
        let sx = self.backing.sx();
        let rows_in_range = search_end_y - py + 1;
        let max_start_cell = rows_in_range * sx;
        let total_cells = (end_y - py + 1) * sx;
        let mut nfound = 0;

        match re {
            Some(re) if total_cells <= SEARCH_MAX_LINE => {
                #[cfg(test)]
                if !visible && line.all_plain_text {
                    tests::TEXT_COUNTED.with(|n| n.set(n.get() + rows_in_range));
                }
                nfound += self.mark_logical_regex(
                    line,
                    re,
                    anchored,
                    (py, rows_in_range, max_start_cell),
                    visible,
                );
            }
            Some(re) => {
                for row_y in py..=search_end_y {
                    let mut px = 0;
                    while px < sx {
                        let Some((x, width)) = self.backing.search_lr_regex(re, row_y, px, sx)
                        else {
                            break;
                        };
                        nfound += 1;
                        let w = if visible {
                            self.mark_match(x, row_y, width, true)
                        } else {
                            width
                        };
                        if w == 0 {
                            break;
                        }
                        px = x + w;
                    }
                }
            }
            None if line.all_plain_text => {
                #[cfg(test)]
                if !visible {
                    tests::TEXT_COUNTED.with(|n| n.set(n.get() + rows_in_range));
                }
                nfound += self.mark_logical_plain(line, pat, py, max_start_cell, visible);
            }
            None => {
                let mut to_mark: Vec<(usize, usize)> = Vec::new();
                {
                    let rows: Vec<_> = (py..=end_y).map(|r| self.backing.peek(r)).collect();
                    for row_idx in 0..rows_in_range {
                        let row_y = py + row_idx;
                        let mut px = 0;
                        while px < sx {
                            let Some(x) =
                                (px..sx).find(|&ax| matches_at_rows(&rows, sx, pat, ax, row_idx))
                            else {
                                break;
                            };
                            nfound += 1;
                            let mut w = pat.cells.len();
                            if visible {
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
            }
        }
        nfound
    }

    fn mark_logical_plain(
        &mut self,
        line: &mut LogicalLine,
        pat: &Pattern,
        py: usize,
        max_start_cell: usize,
        visible: bool,
    ) -> usize {
        if pat.never_in_text(line.all_ascii) {
            return 0;
        }
        let Some(pat_bytes) = pat.bytes.as_deref() else {
            return 0;
        };
        let sx = self.backing.sx();
        let mut nfound = 0;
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
            let w = if visible {
                self.mark_match(start_cell % sx, py + start_row, pat.cells.len(), false)
            } else {
                pat.cells.len()
            };
            if w == 0 {
                break;
            }
            let next_row_cell = (start_row + 1) * sx;
            if start_cell + w > next_row_cell {
                pos_cell = next_row_cell;
                pos_byte = line.cell_to_byte(pos_cell);
            } else {
                pos_cell = start_cell + w;
                pos_byte = found_byte + pat_bytes.len();
            }
        }
        nfound
    }

    fn mark_logical_regex(
        &mut self,
        line: &mut LogicalLine,
        re: &Regex,
        anchored: bool,
        (py, rows_in_range, max_start_cell): (usize, usize, usize),
        visible: bool,
    ) -> usize {
        let sx = self.backing.sx();
        let mut nfound = 0;
        if anchored {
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
                    let w = if visible {
                        self.mark_match(start_cell - row_base, py + row_idx, width, true)
                    } else {
                        width
                    };
                    if w == 0 || start_cell + w >= row_limit {
                        break;
                    }
                    pos_cell = end_cell;
                    pos_byte += range.end;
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
                let w = if visible {
                    self.mark_match(start_cell % sx, py + start_row, width, true)
                } else {
                    width
                };
                if w == 0 {
                    break;
                }
                let next_row_cell = (start_row + 1) * sx;
                if start_cell + w > next_row_cell {
                    pos_cell = next_row_cell;
                    pos_byte = line.cell_to_byte(pos_cell);
                } else {
                    pos_cell = end_cell;
                    pos_byte += range.end;
                }
            }
        }
        nfound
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
}
