//! The status-line prompt's editor (prompt.c): the line being typed, the
//! cursor in it, emacs and vi (`status-keys`) editing, history recall, and
//! the `-1`, `-N`, `-k` and `-e` kinds of prompt.
//!
//! The editor does not run anything. A key gives a [`KeyOutcome`]; the
//! prompt's owner (command-prompt, confirm-before) decides what a finished
//! line does and whether the prompt stays open for another one
//! (`prompt_fire_callback`).
//!
//! An incremental (`-i`) prompt tells its owner about every edit
//! ([`KeyOutcome::Changed`]), and arrow keys end it ([`KeyOutcome::Move`]).
//! Where the prompt is drawn (status line or pane) is not the editor's
//! business.
//!
//! Tab completes commands and aliases in a command prompt, and option and
//! layout names after the first word (`prompt_complete`).
//!
//! A click on the prompt's line ([`Prompt::mouse`], `prompt_mouse`) picks
//! a listed match or moves the cursor; where the prompt is drawn gives its
//! [`Layout`]. A mode's own prompt (mode-tree.c:1520-1545) takes no
//! clicks yet.

use vtmux_core::cmd::TMUX_COMMANDS;
use vtmux_core::keys::Key;
use vtmux_core::layout::NamedLayout;
use vtmux_core::options;
use vtmux_core::width::char_width;

use crate::prompt_history::{History, Position, PromptType};
use crate::target::Found;

/// An open prompt, on a client's status line (`c->prompt`) or over a pane
/// (`wp->prompt`): the editor and the target its formats are expanded for
/// (`pr->state`).
#[derive(Debug)]
pub struct OpenPrompt {
    pub editor: Prompt,
    pub state: Found,
}

/// How a prompt behaves (`PROMPT_*` flags); `-1`, `-N`, `-i`, `-k` and
/// `-e` exclude each other (cmd-command-prompt.c:164-173).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Line,
    /// `-1` (`PROMPT_SINGLE`): one key, as a character.
    Single,
    /// `-N` (`PROMPT_NUMERIC`): digits; any other key accepts the prompt
    /// and goes on to the key tables.
    Numeric,
    /// `-i` (`PROMPT_INCREMENTAL`): the owner hears every edit; the line
    /// starts empty, with the input kept for `C-r` / `C-s`.
    Incremental,
    /// `-k` (`PROMPT_KEY`): one key, as its name.
    Key,
    /// `-e` (`PROMPT_BSPACE_EXIT`): Backspace on an empty line cancels.
    BackspaceExit,
}

/// What a key did to the prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// Edited, moved, or ignored; the key is used up.
    Handled,
    /// The line is finished (`None`: cancelled); the owner says whether the
    /// prompt closes (`prompt_done`).
    Done(Option<String>),
    /// `-k` or `-N`: the owner gets the line, then the prompt closes
    /// whatever it says. With `pass_on` the key goes on to the key tables
    /// (`PROMPT_KEY_NOT_HANDLED`, prompt.c:1242-1249).
    DoneClose { value: String, pass_on: bool },
    /// `-1` with more than one character: closed without the owner seeing
    /// a line (prompt.c:1525-1528).
    Close,
    /// An incremental prompt's line changed: the owner gets it after a
    /// direction prefix (`=`, `+` forward, `-` backward) and the prompt
    /// stays open (`PROMPT_KEY_HANDLED`, prompt.c:1532-1537).
    Changed(String),
    /// An arrow or page key in an incremental prompt
    /// (`prompt_check_move`, `PROMPT_KEY_MOVE`): the owner says whether
    /// the prompt stays.
    Move,
}

/// What an edit did (the switch in `prompt_key`: `break` or `goto changed`).
enum Edit {
    /// Moved or nothing: no incremental callback.
    Moved,
    /// The line changed (`goto changed`), with the incremental prefix.
    Changed(char),
    Out(KeyOutcome),
}

/// What a key needs from outside the prompt.
pub struct KeyEnv<'a> {
    pub history: &'a mut History,
    /// `prompt-history-limit`.
    pub history_limit: usize,
    /// The top automatic paste buffer (`paste_get_top(NULL)`).
    pub paste: Option<&'a [u8]>,
    /// The `command-alias` items, `name=text`, which Tab completes along
    /// with the command names (`prompt_complete_commands`).
    pub aliases: &'a [String],
}

/// An editing command, from an emacs key or a translated vi one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Left,
    Right,
    Home,
    End,
    Complete,
    Backspace,
    Delete,
    KillLine,
    KillToEnd,
    DeleteWord,
    ForwardWord,
    /// vi `e` (`true`: word-separators count) and `E`.
    EndWord(bool),
    /// vi `w` and `W`.
    ForwardWordVi(bool),
    /// `M-b` / vi `b`, and vi `B`.
    BackwardWord(bool),
    HistoryUp,
    HistoryDown,
    Paste,
    Transpose,
    Enter,
    Cancel,
    /// `C-r` (`true`) / `C-s`: only incremental prompts use them.
    Search(bool),
    QuoteNext,
}

/// What a vi key becomes (`prompt_translate_key`'s 0, 1, 2).
enum Vi {
    Drop,
    Act(Action),
    Append(Key),
}

/// The prompt's line and its state (`struct prompt`).
#[expect(clippy::struct_excessive_bools, reason = "independent PROMPT_* flags")]
#[derive(Debug)]
pub struct Prompt {
    /// The prompt text, a format (`pr->string`).
    pub label: String,
    buffer: Vec<char>,
    index: usize,
    pub kind: Kind,
    pub ty: PromptType,
    /// `PROMPT_NOFREEZE` (`-C`).
    pub no_freeze: bool,
    /// `status-keys vi`.
    vi: bool,
    /// `PROMPT_COMMANDMODE`: vi command mode.
    command_mode: bool,
    /// `PROMPT_QUOTENEXT`: the next key goes in as it is (`C-v`).
    quote_next: bool,
    word_separators: String,
    /// `pr->hindex`.
    history_at: Position,
    /// What `C-w` cut, which `C-y` pastes before any buffer.
    copied: Option<Vec<char>>,
    /// `pr->last`: an incremental prompt's input, which `C-r` / `C-s` on
    /// an empty line bring back.
    last: String,
    /// `PROMPT_ISPANE`: drawn over a pane (`prompt_flags`).
    pub is_pane: bool,
    /// `PROMPT_ISMODE`: drawn on a mode's screen.
    pub is_mode: bool,
    /// `PROMPT_NOFORMAT`: the input is not a format (`prompt_create`,
    /// `prompt_update`); the label still is (`prompt_expand1`).
    pub no_format: bool,
    /// `PROMPT_EDITARROWS`: Left and Right edit an incremental prompt's
    /// line instead of moving (switch-mode's search).
    pub edit_arrows: bool,
    /// `pr->complete_list`: the matches Tab found and could not narrow
    /// down, shown after the line until the next key.
    complete_list: Vec<String>,
    /// `pr->complete_display`: the matches, a space before each.
    complete_display: Option<String>,
}

/// `struct prompt_layout` (prompt.c:464-556): where a prompt drawn in an
/// area falls, in columns of the row it is drawn on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// The first column of the label and input (`content_x`).
    pub content_x: usize,
    /// The label, input and listed matches' width (`content_width`).
    pub content_width: usize,
    /// Where the input starts (`input_x`).
    pub input_x: usize,
    /// The input's first column shown (`input_offset`).
    pub input_offset: usize,
    /// The input's width shown (`input_width`).
    pub input_width: usize,
    /// The cursor's column (`cursor_x`).
    pub cursor_x: usize,
}

impl Prompt {
    /// `prompt_create` with `input` already expanded.
    #[must_use]
    pub fn new(label: String, input: &str, kind: Kind, ty: PromptType) -> Self {
        // prompt.c:185-191: an incremental prompt starts empty.
        let (buffer, last) = if kind == Kind::Incremental {
            (Vec::new(), input.to_owned())
        } else {
            (input.chars().collect(), String::new())
        };
        Self {
            label,
            index: buffer.len(),
            buffer,
            kind,
            ty,
            no_freeze: false,
            vi: false,
            command_mode: false,
            quote_next: false,
            word_separators: String::new(),
            history_at: Position::default(),
            copied: None,
            last,
            is_pane: false,
            is_mode: false,
            no_format: false,
            edit_arrows: false,
            complete_list: Vec::new(),
            complete_display: None,
        }
    }

    /// `prompt_incremental_start`: what an incremental prompt tells its
    /// owner when it opens.
    #[must_use]
    pub fn incremental_start(&self) -> Option<String> {
        (self.kind == Kind::Incremental).then(|| format!("={}", self.input()))
    }

    /// `status-keys` and `word-separators` from the session
    /// (`prompt_set_options`).
    #[must_use]
    pub fn with_options(mut self, vi: bool, word_separators: String) -> Self {
        self.vi = vi;
        self.word_separators = word_separators;
        self
    }

    /// `prompt_update`: the next prompt of a multi-prompt command, its
    /// input already expanded.
    pub fn update(&mut self, label: String, input: &str) {
        self.label = label;
        self.buffer = input.chars().collect();
        self.index = self.buffer.len();
        self.history_at = Position::default();
        self.clear_complete();
    }

    /// `prompt_clear_complete`.
    fn clear_complete(&mut self) {
        self.complete_list.clear();
        self.complete_display = None;
    }

    /// The matches to draw after the line (`prompt_draw_complete`): only
    /// with the cursor at the end of it.
    #[must_use]
    pub fn complete_display(&self) -> Option<&str> {
        self.complete_display
            .as_deref()
            .filter(|_| self.index == self.buffer.len())
    }

    /// The line typed so far.
    #[must_use]
    pub fn input(&self) -> String {
        self.buffer.iter().collect()
    }

    /// `PROMPT_COMMANDMODE`.
    #[must_use]
    pub fn command_mode(&self) -> bool {
        self.command_mode
    }

    /// `prompt_flags_to_string`, the flags this prompt can have, in
    /// tmux's order (prompt.c:92-126).
    #[must_use]
    pub fn flags_string(&self) -> String {
        let mut flags = Vec::new();
        match self.kind {
            Kind::Single => flags.push("SINGLE"),
            Kind::Numeric => flags.push("NUMERIC"),
            Kind::Incremental => flags.push("INCREMENTAL"),
            Kind::Key | Kind::Line | Kind::BackspaceExit => {}
        }
        if self.no_format {
            flags.push("NOFORMAT");
        }
        if self.kind == Kind::Key {
            flags.push("KEY");
        }
        if self.quote_next {
            flags.push("QUOTENEXT");
        }
        if self.kind == Kind::BackspaceExit {
            flags.push("BSPACE_EXIT");
        }
        if self.no_freeze {
            flags.push("NOFREEZE");
        }
        if self.command_mode {
            flags.push("COMMANDMODE");
        }
        if self.is_pane {
            flags.push("ISPANE");
        }
        if self.is_mode {
            flags.push("ISMODE");
        }
        if self.edit_arrows {
            flags.push("EDITARROWS");
        }
        flags.join(",")
    }

    /// The variables of the prompt's own format tree
    /// (`prompt_format_tree`).
    #[must_use]
    pub fn format_vars(&self) -> Vec<(&'static str, String)> {
        vec![
            ("prompt_input", self.input()),
            ("prompt_flags", self.flags_string()),
            ("prompt_type", self.ty.name().to_owned()),
            ("command_prompt", u8::from(self.command_mode).to_string()),
        ]
    }

    /// The characters to draw and their columns: control characters show
    /// as `^X` in two columns (`prompt_redraw_character`), and a pending
    /// `C-v` is a `^` at the cursor (`prompt_redraw_quote`).
    #[must_use]
    pub fn cells(&self) -> Vec<(String, u8)> {
        let mut cells: Vec<(String, u8)> = self.buffer.iter().map(|&c| display(c)).collect();
        if self.quote_next {
            cells.insert(self.index, ("^".to_owned(), 1));
        }
        cells
    }

    /// Columns before the cursor (`utf8_strwidth(pr->buffer, pr->index)`).
    #[must_use]
    pub fn cursor_width(&self) -> usize {
        self.buffer[..self.index]
            .iter()
            .map(|&c| usize::from(display(c).1))
            .sum()
    }

    /// `prompt_key`.
    pub fn key(&mut self, key: Key, env: &mut KeyEnv<'_>) -> KeyOutcome {
        // prompt.c:1229: Tab rebuilds the matches if they still apply.
        self.clear_complete();
        if self.kind == Kind::Key {
            return KeyOutcome::DoneClose {
                value: key.to_string(),
                pass_on: false,
            };
        }
        let key = keypad_key(key.without_flags());
        if self.kind == Kind::Numeric {
            if key.as_char().is_some_and(|c| c.is_ascii_digit()) && key.modifiers() == 0 {
                self.insert(key);
                return KeyOutcome::Handled;
            }
            return KeyOutcome::DoneClose {
                value: self.input(),
                pass_on: true,
            };
        }
        if self.kind == Kind::Single || self.quote_next {
            // A key with no character leaves C-v pending (prompt.c:1256).
            let Some(c) = literal(key) else {
                return KeyOutcome::Handled;
            };
            self.quote_next = false;
            return self.append(Key::from_char(c));
        }
        let was_command_mode = self.command_mode;
        // prompt_check_move (prompt.c:1185-1210) on an emacs key; a vi key
        // is checked once translated, below.
        let moves = [
            Key::UP,
            Key::DOWN,
            Key::LEFT,
            Key::RIGHT,
            Key::PPAGE,
            Key::NPAGE,
        ];
        let edit_arrows = self.edit_arrows;
        let side = |k: Key| edit_arrows && (k == Key::LEFT || k == Key::RIGHT);
        if self.kind == Kind::Incremental && !self.vi && moves.contains(&key) && !side(key) {
            return KeyOutcome::Move;
        }
        let action = if self.vi {
            match self.translate_vi(key) {
                Vi::Drop => return KeyOutcome::Handled,
                Vi::Append(k) => return self.append(k),
                Vi::Act(a) => a,
            }
        } else {
            match emacs(key) {
                Some(a) => a,
                None => return self.append(key),
            }
        };
        // In vi command mode h, j, k, l (and BSpace, a) are the arrow keys
        // by now; insert mode passes the arrows on as they are.
        let arrow = if was_command_mode {
            matches!(action, Action::HistoryUp | Action::HistoryDown)
                || (!self.edit_arrows && matches!(action, Action::Left | Action::Right))
        } else {
            moves[..4].contains(&key) && !side(key)
        };
        if self.kind == Kind::Incremental && self.vi && arrow {
            return KeyOutcome::Move;
        }
        match self.act(action, env) {
            Edit::Moved => KeyOutcome::Handled,
            Edit::Changed(prefix) => self.changed(prefix),
            Edit::Out(o) => o,
        }
    }

    /// `changed:` in `prompt_key`: an incremental prompt tells its owner.
    fn changed(&self, prefix: char) -> KeyOutcome {
        if self.kind == Kind::Incremental {
            KeyOutcome::Changed(format!("{prefix}{}", self.input()))
        } else {
            KeyOutcome::Handled
        }
    }

    /// The switch in `prompt_key` (prompt.c:1281-1497).
    fn act(&mut self, action: Action, env: &mut KeyEnv<'_>) -> Edit {
        let size = self.buffer.len();
        if let Some(index) = self.motion(action) {
            self.index = index;
            return Edit::Moved;
        }
        let changed = match action {
            Action::Left | Action::Right | Action::Home | Action::End => false,
            Action::Complete => self.replace_complete(None, env.aliases),
            Action::Backspace if self.kind == Kind::BackspaceExit && size == 0 => {
                return Edit::Out(KeyOutcome::Done(None));
            }
            Action::Backspace => {
                self.index != 0 && {
                    self.index -= 1;
                    self.buffer.remove(self.index);
                    true
                }
            }
            Action::Delete => {
                self.index != size && {
                    self.buffer.remove(self.index);
                    true
                }
            }
            Action::KillLine => {
                self.buffer.clear();
                self.index = 0;
                true
            }
            Action::KillToEnd => {
                self.index < size && {
                    self.buffer.truncate(self.index);
                    true
                }
            }
            Action::DeleteWord => {
                let start = self.word_start(&self.word_separators.clone());
                self.copied = Some(self.buffer.drain(start..self.index).collect());
                self.index = start;
                true
            }
            Action::ForwardWord
            | Action::ForwardWordVi(_)
            | Action::EndWord(_)
            | Action::BackwardWord(_) => {
                self.word_motion(action);
                true
            }
            Action::HistoryUp => match env.history.up(&mut self.history_at, self.ty) {
                Some(line) => {
                    self.set_line(line);
                    true
                }
                None => false,
            },
            Action::HistoryDown => {
                let line = env.history.down(&mut self.history_at, self.ty).to_owned();
                self.set_line(&line);
                true
            }
            Action::Paste => self.paste(env.paste),
            Action::Transpose => {
                let idx = (self.index + 1).min(size);
                idx >= 2 && {
                    self.buffer.swap(idx - 2, idx - 1);
                    self.index = idx;
                    true
                }
            }
            Action::Enter => {
                let line = self.input();
                if !line.is_empty() {
                    env.history.add(&line, self.ty, env.history_limit);
                }
                return Edit::Out(KeyOutcome::Done(Some(line)));
            }
            Action::Cancel => return Edit::Out(KeyOutcome::Done(None)),
            Action::Search(up) => return self.search_key(up),
            Action::QuoteNext => {
                self.quote_next = true;
                false
            }
        };
        if changed {
            Edit::Changed('=')
        } else {
            Edit::Moved
        }
    }

    /// Where a cursor movement that is no edit puts the cursor (the
    /// `break` cases of `prompt_key`'s arrows, Home and End).
    fn motion(&self, action: Action) -> Option<usize> {
        match action {
            Action::Left => Some(self.index.saturating_sub(1)),
            Action::Right => Some((self.index + 1).min(self.buffer.len())),
            Action::Home => Some(0),
            Action::End => Some(self.buffer.len()),
            _ => None,
        }
    }

    /// The word movements, which count as edits (`goto changed`).
    fn word_motion(&mut self, action: Action) {
        match action {
            Action::ForwardWord => self.forward_word(false, true),
            Action::ForwardWordVi(seps) => self.forward_word(true, seps),
            Action::EndWord(seps) => self.end_word(seps),
            Action::BackwardWord(seps) => {
                let seps = if seps {
                    self.word_separators.clone()
                } else {
                    String::new()
                };
                self.index = self.word_start(&seps);
            }
            _ => {}
        }
    }

    /// `C-r` / `C-s` (prompt.c:1469-1490): only in an incremental prompt;
    /// on an empty line the input comes back and searches in the prompt's
    /// own direction (`=`).
    fn search_key(&mut self, up: bool) -> Edit {
        if self.kind != Kind::Incremental {
            return Edit::Moved;
        }
        if self.buffer.is_empty() {
            let last = self.last.clone();
            self.set_line(&last);
            return Edit::Changed('=');
        }
        Edit::Changed(if up { '-' } else { '+' })
    }

    /// `append_key`: the key as a character at the cursor; a key that is
    /// no character is dropped. A `-1` prompt is done with it.
    fn append(&mut self, key: Key) -> KeyOutcome {
        if !self.insert(key) {
            return KeyOutcome::Handled;
        }
        if self.kind == Kind::Single {
            if self.buffer.len() != 1 {
                return KeyOutcome::Close;
            }
            return KeyOutcome::Done(Some(self.input()));
        }
        self.changed('=')
    }

    /// Insert `key`'s character: ASCII (with control characters) or an
    /// unmodified Unicode key.
    fn insert(&mut self, key: Key) -> bool {
        let c = if key.code() <= 0x7f {
            key.as_char()
        } else if key.modifiers() == 0 {
            key.as_char().filter(|c| !c.is_ascii())
        } else {
            None
        };
        let Some(c) = c else { return false };
        self.buffer.insert(self.index, c);
        self.index += 1;
        true
    }

    /// The line becomes `line`, a history line: a byte that is not UTF-8
    /// is U+FFFD here (tmux keeps it as a one-byte character).
    fn set_line(&mut self, line: &str) {
        self.buffer = vtmux_core::rawstr::to_lossy(line).chars().collect();
        self.index = self.buffer.len();
    }

    /// `prompt_replace_complete` (prompt.c:996-1060): replace the word at
    /// the cursor with `with`, or for Tab (`None`) with its completion.
    /// `true` when the line changed.
    fn replace_complete(&mut self, with: Option<&str>, aliases: &[String]) -> bool {
        let size = self.buffer.len();
        // The word the cursor is in; `buffer[size]` is the terminator.
        let idx = self.index.saturating_sub(1);
        let mut first = idx;
        while first > 0 && !self.space(first) {
            first -= 1;
        }
        while first < size && self.space(first) {
            first += 1;
        }
        let mut last = idx;
        while last < size && !self.space(last) {
            last += 1;
        }
        while last > 0 && self.space(last) {
            last -= 1;
        }
        if last < size {
            last += 1;
        }
        if last < first {
            return false;
        }
        let insert = if let Some(with) = with {
            with.to_owned()
        } else {
            let word: String = self.buffer[first..last].iter().collect();
            // `char word[64]`: a longer word is left alone.
            if word.len() >= 64 {
                return false;
            }
            let Some(insert) = self.complete(&word, first, aliases) else {
                return false;
            };
            insert
        };
        self.buffer.splice(first..last, insert.chars());
        self.index = first + insert.chars().count();
        true
    }

    /// `prompt_complete` (prompt.c, tmux 3.8a commit b752d5b2 / #5731): what
    /// to insert for `word` at `offset`; with several matches and nothing
    /// longer to insert, the matches are kept for display instead. Commands
    /// and aliases complete at any offset; option names (`options_table`) and
    /// the 7 built-in layout names also complete when `offset > 0`.
    fn complete(&mut self, word: &str, offset: usize, aliases: &[String]) -> Option<String> {
        if self.ty != PromptType::Command || word.is_empty() {
            return None;
        }
        let mut list: Vec<&str> = TMUX_COMMANDS
            .iter()
            .map(|c| c.name)
            .filter(|n| n.starts_with(word))
            .collect();
        for alias in aliases {
            // `prompt_complete_commands`: an alias is `name=text`, and the
            // word must not be longer than its name.
            if let Some((name, _)) = alias.split_once('=')
                && word.len() <= name.len()
                && name.starts_with(word)
            {
                list.push(name);
            }
        }
        if offset > 0 {
            list.extend(
                options::table()
                    .iter()
                    .map(|o| o.name)
                    .filter(|n| n.starts_with(word)),
            );
            list.extend(
                NamedLayout::ALL
                    .iter()
                    .map(|l| l.name())
                    .filter(|n| n.starts_with(word)),
            );
        }
        list.sort_unstable();
        list.dedup();
        let out = match list.as_slice() {
            [] => return None,
            [one] => format!("{one} "),
            [first, rest @ ..] => {
                let mut len = first.len();
                for other in rest {
                    len = len.min(
                        first
                            .bytes()
                            .zip(other.bytes())
                            .take_while(|(a, b)| a == b)
                            .count(),
                    );
                }
                // Every name here is ASCII (aliases are the user's: stay
                // on a character boundary).
                while !first.is_char_boundary(len) {
                    len -= 1;
                }
                first[..len].to_owned()
            }
        };
        if out != word {
            return Some(out);
        }
        if list.len() > 1 {
            // prompt_store_complete.
            self.complete_display = Some(list.iter().flat_map(|n| [" ", n]).collect());
            self.complete_list = list.into_iter().map(str::to_owned).collect();
        }
        None
    }

    /// `prompt_mouse` (prompt.c:660-711): a button-1 press at column `x`
    /// of the prompt's line, the prompt drawn in the area `ax`, `aw` as
    /// `layout` says. `None` when the click is not the prompt's; else
    /// whether the line or cursor changed.
    pub fn mouse(&mut self, x: usize, ax: usize, aw: usize, layout: &Layout) -> Option<bool> {
        if x < ax || x >= ax + aw {
            return None;
        }
        if layout.input_width == 0 {
            return Some(false);
        }
        if let Some(changed) = self.mouse_complete(x, layout) {
            return Some(changed);
        }
        let pwidth = self.cells().iter().map(|c| usize::from(c.1)).sum::<usize>();
        let target = if x <= layout.input_x {
            layout.input_offset
        } else {
            layout.input_offset + x - layout.input_x
        }
        .min(pwidth);
        let mut width = 0;
        let mut idx = 0;
        for &c in &self.buffer {
            if width >= target {
                break;
            }
            width += usize::from(display(c).1);
            idx += 1;
        }
        if idx == self.index {
            return Some(false);
        }
        self.index = idx;
        self.clear_complete();
        Some(true)
    }

    /// `prompt_mouse_complete` (prompt.c:557-597): a click on a listed
    /// match replaces the word with it and a space. `None` when the click
    /// is not on the list.
    fn mouse_complete(&mut self, x: usize, layout: &Layout) -> Option<bool> {
        let (cx, ax, aw) = (layout.cursor_x, layout.content_x, layout.content_width);
        let display = self.complete_display()?;
        if self.complete_list.is_empty() || cx < ax || cx - ax >= aw || x < cx {
            return None;
        }
        let clicked = x - cx;
        let width = str_width(display).min(aw - (cx - ax));
        if clicked >= width {
            return None;
        }
        let mut end = 0;
        let hit = self.complete_list.iter().find(|m| {
            let start = end + 1;
            end = start + str_width(m);
            (start..end).contains(&clicked)
        });
        // A click on a space between matches is used up too.
        let Some(hit) = hit.map(|m| format!("{m} ")) else {
            return Some(false);
        };
        if self.replace_complete(Some(&hit), &[]) {
            self.clear_complete();
            return Some(true);
        }
        Some(false)
    }

    /// `prompt_paste`: what `C-w` cut, else the top buffer up to its first
    /// control character or invalid byte.
    fn paste(&mut self, top: Option<&[u8]>) -> bool {
        let chars: Vec<char> = if let Some(copied) = &self.copied {
            copied.clone()
        } else if let Some(data) = top {
            let valid = match std::str::from_utf8(data) {
                Ok(s) => s,
                Err(e) => std::str::from_utf8(&data[..e.valid_up_to()]).unwrap_or_default(),
            };
            valid.chars().take_while(|c| !c.is_control()).collect()
        } else {
            return false;
        };
        let n = chars.len();
        self.buffer.splice(self.index..self.index, chars);
        self.index += n;
        true
    }

    fn space(&self, i: usize) -> bool {
        self.buffer.get(i) == Some(&' ')
    }

    /// `prompt_in_list`: a one-column ASCII character in `seps`.
    fn in_list(&self, seps: &str, i: usize) -> bool {
        self.buffer
            .get(i)
            .is_some_and(|&c| c.is_ascii() && !c.is_ascii_control() && seps.contains(c))
    }

    /// The start of the word before the cursor (`prompt_backward_word`, and
    /// the same walk in `C-w`).
    fn word_start(&self, seps: &str) -> usize {
        let mut idx = self.index;
        while idx != 0 {
            idx -= 1;
            if !self.space(idx) {
                break;
            }
        }
        let separators = self.in_list(seps, idx);
        while idx != 0 {
            idx -= 1;
            if self.space(idx) || separators != self.in_list(seps, idx) {
                idx += 1;
                break;
            }
        }
        idx
    }

    /// `prompt_forward_word`: `vi` stops at the next word's start, emacs
    /// at the end of this one. `seps` false treats only spaces as breaks.
    fn forward_word(&mut self, vi: bool, seps: bool) {
        let seps = if seps {
            self.word_separators.clone()
        } else {
            String::new()
        };
        let size = self.buffer.len();
        let mut idx = self.index;
        if !vi {
            while idx != size && self.space(idx) {
                idx += 1;
            }
        }
        if idx == size {
            self.index = idx;
            return;
        }
        let separators = self.in_list(&seps, idx) && !self.space(idx);
        loop {
            idx += 1;
            if self.space(idx) {
                if vi {
                    while idx != size && self.space(idx) {
                        idx += 1;
                    }
                }
                break;
            }
            if idx == size || separators != self.in_list(&seps, idx) {
                break;
            }
        }
        self.index = idx;
    }

    /// `prompt_end_word`.
    fn end_word(&mut self, seps: bool) {
        let seps = if seps {
            self.word_separators.clone()
        } else {
            String::new()
        };
        let size = self.buffer.len();
        let mut idx = self.index;
        if idx == size {
            return;
        }
        loop {
            idx += 1;
            if idx == size {
                self.index = idx;
                return;
            }
            if !self.space(idx) {
                break;
            }
        }
        let separators = self.in_list(&seps, idx);
        loop {
            idx += 1;
            if idx == size || self.space(idx) || separators != self.in_list(&seps, idx) {
                break;
            }
        }
        self.index = idx - 1;
    }

    /// `prompt_translate_key`: vi insert mode passes editing keys on and
    /// types the rest; command mode maps vi keys to editing commands.
    fn translate_vi(&mut self, key: Key) -> Vi {
        let ch = |c: u8| Key::ascii(c);
        let ctrl = |c: u8| Key::ascii(c).ctrl();
        if !self.command_mode {
            if key == ch(0x1b) || key == ctrl(b'[') {
                self.command_mode = true;
                self.index = self.index.saturating_sub(1);
                return Vi::Drop;
            }
            let passes = [
                ctrl(b'a'),
                ctrl(b'c'),
                ctrl(b'e'),
                ctrl(b'g'),
                ctrl(b'h'),
                ch(b'\t'),
                ctrl(b'k'),
                ctrl(b'n'),
                ctrl(b'p'),
                ctrl(b't'),
                ctrl(b'u'),
                ctrl(b'v'),
                ctrl(b'w'),
                ctrl(b'y'),
                ch(b'\n'),
                ch(b'\r'),
                Key::LEFT.ctrl(),
                Key::RIGHT.ctrl(),
                Key::BSPACE,
                Key::DC,
                Key::DOWN,
                Key::END,
                Key::HOME,
                Key::LEFT,
                Key::RIGHT,
                Key::UP,
            ];
            if passes.contains(&key) {
                return emacs(key).map_or(Vi::Drop, Vi::Act);
            }
            return Vi::Append(key);
        }
        if key == Key::BSPACE {
            return Vi::Act(Action::Left);
        }
        let c = if key.modifiers() == 0 && key.code() <= 0x7f {
            key.as_char()
        } else {
            None
        };
        match c {
            Some('A' | 'I' | 'C' | 's' | 'a') => self.command_mode = false,
            Some('S') => {
                self.command_mode = false;
                return Vi::Act(Action::KillLine);
            }
            Some('i') => {
                self.command_mode = false;
                return Vi::Drop;
            }
            Some('\x1b') => return Vi::Drop,
            _ if key == ctrl(b'[') => return Vi::Drop,
            _ => {}
        }
        let action = match c {
            Some('A' | '$') => Action::End,
            Some('I' | '0' | '^') => Action::Home,
            Some('C' | 'D') => Action::KillToEnd,
            Some('X') => Action::Backspace,
            Some('b') => Action::BackwardWord(true),
            Some('B') => Action::BackwardWord(false),
            Some('d') => Action::KillLine,
            Some('e') => Action::EndWord(true),
            Some('E') => Action::EndWord(false),
            Some('w') => Action::ForwardWordVi(true),
            Some('W') => Action::ForwardWordVi(false),
            Some('p') => Action::Paste,
            Some('q') => Action::Cancel,
            Some('s' | 'x') => Action::Delete,
            Some('j') => Action::HistoryDown,
            Some('h') => Action::Left,
            Some('a' | 'l') => Action::Right,
            Some('k') => Action::HistoryUp,
            Some('\n' | '\r') => Action::Enter,
            _ if key == Key::DC => Action::Delete,
            _ if key == Key::DOWN => Action::HistoryDown,
            _ if key == Key::LEFT => Action::Left,
            _ if key == Key::RIGHT => Action::Right,
            _ if key == Key::UP => Action::HistoryUp,
            _ if key == ctrl(b'h') => Action::Backspace,
            _ if key == ctrl(b'c') => Action::Cancel,
            _ => return Vi::Drop,
        };
        Vi::Act(action)
    }
}

/// The emacs keys (prompt.c:1260-1497); `None` types the key.
fn emacs(key: Key) -> Option<Action> {
    let ch = Key::ascii;
    let ctrl = |c: u8| Key::ascii(c).ctrl();
    let meta = |c: u8| Key::ascii(c).meta();
    let table = [
        (Key::LEFT, Action::Left),
        (ctrl(b'b'), Action::Left),
        (Key::RIGHT, Action::Right),
        (ctrl(b'f'), Action::Right),
        (Key::HOME, Action::Home),
        (ctrl(b'a'), Action::Home),
        (Key::END, Action::End),
        (ctrl(b'e'), Action::End),
        (ch(b'\t'), Action::Complete),
        (Key::BSPACE, Action::Backspace),
        (ctrl(b'h'), Action::Backspace),
        (Key::DC, Action::Delete),
        (ctrl(b'd'), Action::Delete),
        (ctrl(b'u'), Action::KillLine),
        (ctrl(b'k'), Action::KillToEnd),
        (ctrl(b'w'), Action::DeleteWord),
        (Key::RIGHT.ctrl(), Action::ForwardWord),
        (meta(b'f'), Action::ForwardWord),
        (Key::LEFT.ctrl(), Action::BackwardWord(true)),
        (meta(b'b'), Action::BackwardWord(true)),
        (Key::UP, Action::HistoryUp),
        (ctrl(b'p'), Action::HistoryUp),
        (Key::DOWN, Action::HistoryDown),
        (ctrl(b'n'), Action::HistoryDown),
        (ctrl(b'y'), Action::Paste),
        (ctrl(b't'), Action::Transpose),
        (ch(b'\r'), Action::Enter),
        (ch(b'\n'), Action::Enter),
        (ch(0x1b), Action::Cancel),
        (ctrl(b'['), Action::Cancel),
        (ctrl(b'c'), Action::Cancel),
        (ctrl(b'g'), Action::Cancel),
        (ctrl(b'r'), Action::Search(true)),
        (ctrl(b's'), Action::Search(false)),
        (ctrl(b'v'), Action::QuoteNext),
    ];
    table.iter().find(|(k, _)| *k == key).map(|(_, a)| *a)
}

/// A key as `-1` and `C-v` take it (prompt.c:1252-1262): Backspace is
/// DEL, a Ctrl key its control character, Unicode as it is; other keys
/// are dropped.
/// `prompt_keypad_key` (prompt.c:735-775): an unmodified keypad key is
/// its character, `KPEnter` is Enter.
fn keypad_key(key: Key) -> Key {
    const CHARS: &[u8; 16] = b"/*-789+456123\r0.";
    match key.keypad_index() {
        Some(n) if key.modifiers() == 0 => Key::ascii(CHARS[usize::from(n)]),
        _ => key,
    }
}

fn literal(key: Key) -> Option<char> {
    let base = key.base();
    if base == Key::BSPACE {
        return Some('\x7f');
    }
    let c = base.as_char()?;
    if !c.is_ascii() {
        return Some(c);
    }
    if key.has_ctrl() {
        return char::from_u32(u32::from(c) & 0x1f);
    }
    Some(c)
}

/// A character as the prompt draws it, with its columns.
/// `utf8_cstrwidth`.
fn str_width(s: &str) -> usize {
    s.chars().map(|c| usize::from(char_width(c))).sum()
}

fn display(c: char) -> (String, u8) {
    if c <= '\x1f' || c == '\x7f' {
        let shown = if c == '\x7f' {
            '?'
        } else {
            char::from_u32(u32::from(c) | 0x40).unwrap_or('?')
        };
        return (format!("^{shown}"), 2);
    }
    (c.to_string(), char_width(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(h: &mut History) -> KeyEnv<'_> {
        KeyEnv {
            history: h,
            history_limit: 100,
            paste: Some(b"pa\nste"),
            aliases: &[],
        }
    }

    fn typed(p: &mut Prompt, h: &mut History, keys: &[Key]) -> Vec<KeyOutcome> {
        keys.iter().map(|&k| p.key(k, &mut env(h))).collect()
    }

    fn chars(s: &str) -> Vec<Key> {
        s.chars().map(Key::from_char).collect()
    }

    #[test]
    fn emacs_editing() {
        let mut h = History::default();
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command)
            .with_options(false, " -_@".into());
        typed(&mut p, &mut h, &chars("abc def"));
        typed(&mut p, &mut h, &[Key::ascii(b'w').ctrl()]);
        assert_eq!((p.input(), p.index), ("abc ".into(), 4));
        typed(
            &mut p,
            &mut h,
            &[Key::ascii(b'y').ctrl(), Key::ascii(b'y').ctrl()],
        );
        assert_eq!(p.input(), "abc defdef");
        typed(
            &mut p,
            &mut h,
            &[Key::ascii(b'a').ctrl(), Key::DC, Key::RIGHT],
        );
        assert_eq!((p.input(), p.index), ("bc defdef".into(), 1));
        typed(&mut p, &mut h, &[Key::ascii(b't').ctrl()]);
        assert_eq!((p.input(), p.index), ("cb defdef".into(), 2));
        typed(&mut p, &mut h, &[Key::ascii(b'f').meta()]);
        assert_eq!(p.index, 9);
        typed(
            &mut p,
            &mut h,
            &[Key::ascii(b'b').meta(), Key::ascii(b'k').ctrl()],
        );
        assert_eq!(p.input(), "cb ");
        // A Ctrl key that is no command types nothing; C-v types it.
        typed(&mut p, &mut h, &[Key::ascii(b'x').ctrl()]);
        assert_eq!(p.input(), "cb ");
        typed(&mut p, &mut h, &[Key::ascii(b'v').ctrl()]);
        assert_eq!(p.cells().last().unwrap().0, "^");
        typed(&mut p, &mut h, &[Key::ascii(b'x').ctrl()]);
        assert_eq!(p.input(), "cb \x18");
        assert_eq!(p.cursor_width(), 5);
        let out = typed(&mut p, &mut h, &[Key::ascii(b'\r')]);
        assert_eq!(out, [KeyOutcome::Done(Some("cb \x18".into()))]);
        assert_eq!(h.lines(PromptType::Command), ["cb \x18"]);
    }

    #[test]
    fn history_recall_and_cancel() {
        let mut h = History::default();
        h.add("one", PromptType::Command, 100);
        h.add("two", PromptType::Command, 100);
        let mut p = Prompt::new(":".into(), "x", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &[Key::UP, Key::UP]);
        assert_eq!(p.input(), "one");
        typed(&mut p, &mut h, &[Key::DOWN, Key::DOWN]);
        assert_eq!(p.input(), "");
        let out = typed(&mut p, &mut h, &[Key::ascii(b'g').ctrl()]);
        assert_eq!(out, [KeyOutcome::Done(None)]);
    }

    #[test]
    fn vi_modes() {
        let mut h = History::default();
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command)
            .with_options(true, " ".into());
        typed(&mut p, &mut h, &chars("foo bar"));
        typed(&mut p, &mut h, &[Key::ascii(0x1b)]);
        assert!(p.command_mode());
        assert_eq!(p.index, 6);
        assert_eq!(p.flags_string(), "COMMANDMODE");
        typed(&mut p, &mut h, &chars("0w"));
        assert_eq!(p.index, 4);
        typed(&mut p, &mut h, &chars("x"));
        assert_eq!(p.input(), "foo ar");
        typed(&mut p, &mut h, &chars("iZ"));
        assert_eq!(p.input(), "foo Zar");
        typed(&mut p, &mut h, &[Key::ascii(0x1b)]);
        typed(&mut p, &mut h, &chars("$"));
        assert_eq!(p.index, 7);
        typed(&mut p, &mut h, &chars("bD"));
        assert_eq!(p.input(), "foo ");
        // q in command mode cancels.
        assert_eq!(typed(&mut p, &mut h, &chars("q")), [KeyOutcome::Done(None)]);
    }

    #[test]
    fn single_numeric_key_and_backspace_exit() {
        let mut h = History::default();
        let mut p = Prompt::new("? ".into(), "", Kind::Single, PromptType::Command);
        assert_eq!(
            typed(&mut p, &mut h, &[Key::ascii(b'c').ctrl()]),
            [KeyOutcome::Done(Some("\x03".into()))]
        );
        let mut p = Prompt::new("? ".into(), "a", Kind::Single, PromptType::Command);
        assert_eq!(typed(&mut p, &mut h, &chars("y")), [KeyOutcome::Close]);

        let mut p = Prompt::new("n ".into(), "1", Kind::Numeric, PromptType::Command);
        assert_eq!(
            typed(&mut p, &mut h, &chars("2j")),
            [
                KeyOutcome::Handled,
                KeyOutcome::DoneClose {
                    value: "12".into(),
                    pass_on: true
                }
            ]
        );
        let mut p = Prompt::new("k ".into(), "", Kind::Key, PromptType::Command);
        assert_eq!(
            typed(&mut p, &mut h, &[Key::ascii(b' ').ctrl()]),
            [KeyOutcome::DoneClose {
                value: "C-Space".into(),
                pass_on: false
            }]
        );
        let mut p = Prompt::new("e ".into(), "a", Kind::BackspaceExit, PromptType::Search);
        assert_eq!(
            typed(&mut p, &mut h, &[Key::BSPACE, Key::BSPACE]),
            [KeyOutcome::Handled, KeyOutcome::Done(None)]
        );
    }

    #[test]
    fn incremental_reports_edits_searches_and_moves() {
        let mut h = History::default();
        let mut p = Prompt::new("(s) ".into(), "old", Kind::Incremental, PromptType::Search);
        assert_eq!(p.input(), "");
        assert_eq!(p.incremental_start().as_deref(), Some("="));
        let ctrl = |c: u8| Key::ascii(c).ctrl();
        assert_eq!(
            typed(&mut p, &mut h, &chars("ab")),
            [
                KeyOutcome::Changed("=a".into()),
                KeyOutcome::Changed("=ab".into())
            ]
        );
        // Movement within the line is not an edit.
        assert_eq!(
            typed(&mut p, &mut h, &[ctrl(b'b'), ctrl(b'f')]),
            [KeyOutcome::Handled, KeyOutcome::Handled]
        );
        assert_eq!(
            typed(&mut p, &mut h, &[ctrl(b'r'), ctrl(b's')]),
            [
                KeyOutcome::Changed("-ab".into()),
                KeyOutcome::Changed("+ab".into())
            ]
        );
        assert_eq!(
            typed(&mut p, &mut h, &[Key::BSPACE, Key::BSPACE, Key::BSPACE]),
            [
                KeyOutcome::Changed("=a".into()),
                KeyOutcome::Changed("=".into()),
                KeyOutcome::Handled
            ]
        );
        // On an empty line C-s brings the input back.
        assert_eq!(
            typed(&mut p, &mut h, &[ctrl(b's')]),
            [KeyOutcome::Changed("=old".into())]
        );
        assert_eq!(
            typed(&mut p, &mut h, &[Key::DOWN, Key::NPAGE]),
            [KeyOutcome::Move, KeyOutcome::Move]
        );
        assert_eq!(p.flags_string(), "INCREMENTAL");
        p.is_pane = true;
        assert_eq!(p.flags_string(), "INCREMENTAL,ISPANE");

        // vi command mode: j and k are the arrow keys, and move.
        let mut p = Prompt::new("(s) ".into(), "", Kind::Incremental, PromptType::Search)
            .with_options(true, String::new());
        typed(&mut p, &mut h, &chars("x"));
        typed(&mut p, &mut h, &[Key::ascii(0x1b)]);
        assert_eq!(typed(&mut p, &mut h, &chars("j")), [KeyOutcome::Move]);
    }

    #[test]
    fn complete_commands_at_offset_zero() {
        let mut h = History::default();
        let aliases = vec!["zzz=display-message".to_owned()];
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);

        // Unique command match adds a trailing space.
        typed(&mut p, &mut h, &chars("new-w\t"));
        assert_eq!(p.input(), "new-window ");
        assert_eq!(p.complete_display(), None);

        // Common prefix extends first, second Tab lists matches.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("new\t"));
        assert_eq!(p.input(), "new-");
        assert_eq!(p.complete_display(), None);
        typed(&mut p, &mut h, &[Key::ascii(b'\t')]);
        assert_eq!(p.input(), "new-");
        assert_eq!(
            p.complete_display(),
            Some(" new-pane new-session new-window")
        );

        // Aliases complete at offset 0.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        for k in chars("zz\t") {
            let mut e = KeyEnv {
                history: &mut h,
                history_limit: 100,
                paste: None,
                aliases: &aliases,
            };
            p.key(k, &mut e);
        }
        assert_eq!(p.input(), "zzz ");

        // Options and layouts do not complete at offset 0.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("status-pos\t"));
        assert_eq!(p.input(), "status-pos");
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("even-h\t"));
        assert_eq!(p.input(), "even-h");

        // Non-command prompts do not complete.
        let mut p = Prompt::new("s ".into(), "", Kind::Line, PromptType::Search);
        typed(&mut p, &mut h, &chars("new-w\t"));
        assert_eq!(p.input(), "new-w");
    }

    #[test]
    fn complete_options_at_nonzero_offset() {
        let mut h = History::default();

        // Ambiguous option prefix extends to common prefix, then lists matches.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("set -g stat\t"));
        assert_eq!(p.input(), "set -g status");
        assert_eq!(p.complete_display(), None);
        typed(&mut p, &mut h, &[Key::ascii(b'\t')]);
        assert_eq!(p.input(), "set -g status");
        let display = p.complete_display().expect("expected completion list");
        assert!(display.contains(" status "));
        assert!(display.contains(" status-position"));

        // Unique option match adds a trailing space.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("set -g status-pos\t"));
        assert_eq!(p.input(), "set -g status-position ");

        // Commands still complete at offset > 0 (e.g. bind-key).
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("bind-key x new-w\t"));
        assert_eq!(p.input(), "bind-key x new-window ");
    }

    #[test]
    fn complete_layouts_at_nonzero_offset() {
        let mut h = History::default();

        // Multiple layout matches with no longer prefix are listed.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("select-layout even-\t"));
        assert_eq!(p.input(), "select-layout even-");
        assert_eq!(p.complete_display(), Some(" even-horizontal even-vertical"));

        // Unique layout match adds a trailing space.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("select-layout even-h\t"));
        assert_eq!(p.input(), "select-layout even-horizontal ");

        // Mirrored layout names complete.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("select-layout main-vertical-m\t"));
        assert_eq!(p.input(), "select-layout main-vertical-mirrored ");

        // `tiled` shares a prefix with `tiled-layout-max-columns`.
        let mut p = Prompt::new(":".into(), "", Kind::Line, PromptType::Command);
        typed(&mut p, &mut h, &chars("select-layout ti\t"));
        assert_eq!(p.input(), "select-layout tiled");
        typed(&mut p, &mut h, &[Key::ascii(b'\t')]);
        assert_eq!(
            p.complete_display(),
            Some(" tiled tiled-layout-max-columns")
        );
    }
}
