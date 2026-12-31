//! The key code: tmux's `key_code` (tmux.h:145-430), a 64-bit number.
//!
//! The layout is part of tmux's behaviour. Bindings are stored and listed in
//! numeric order (key-bindings.c `key_bindings_cmp`), so the order of
//! `list-keys` is the order of these numbers: bits 0-39 are the key (a
//! character, or a function key, or a mouse event), bits 32-39 within that
//! its type, bits 40-47 the modifiers, bits 48-55 flags that are not part of
//! a binding's identity.

use std::fmt;

const SHIFT_TYPE: u64 = 32;

pub(super) const META: u64 = 0x0000_1000_0000_0000;
pub(super) const CTRL: u64 = 0x0000_2000_0000_0000;
pub(super) const SHIFT: u64 = 0x0000_4000_0000_0000;

pub(super) const LITERAL: u64 = 0x0001_0000_0000_0000;
pub(super) const KEYPAD: u64 = 0x0002_0000_0000_0000;
pub(super) const CURSOR: u64 = 0x0004_0000_0000_0000;
pub(super) const IMPLIED_META: u64 = 0x0008_0000_0000_0000;
pub(super) const BUILD_MODIFIERS: u64 = 0x0010_0000_0000_0000;
pub(super) const SENT: u64 = 0x0040_0000_0000_0000;

pub(super) const MASK_MODIFIERS: u64 = 0x0000_ff00_0000_0000;
pub(super) const MASK_FLAGS: u64 = 0x00ff_0000_0000_0000;
pub(super) const MASK_KEY: u64 = 0x0000_00ff_ffff_ffff;

/// `enum key_code_type`.
pub(super) mod ty {
    pub const UNICODE: u64 = 0;
    pub const USER: u64 = 1;
    pub const FUNCTION: u64 = 2;
    pub const MOUSEMOVE: u64 = 3;
    pub const MOUSEDOWN: u64 = 4;
    pub const MOUSEUP: u64 = 5;
    pub const MOUSEDRAG: u64 = 6;
    pub const MOUSEDRAGEND: u64 = 7;
    pub const WHEELDOWN: u64 = 8;
    pub const WHEELUP: u64 = 9;
    pub const SECONDCLICK: u64 = 10;
    pub const DOUBLECLICK: u64 = 11;
    pub const TRIPLECLICK: u64 = 12;
}

/// `enum key_mouse_location` (tmux.h:184-205), in order; the number is the
/// location part of a mouse key.
pub(super) const LOCATIONS: [&str; 20] = [
    "Pane",
    "Status",
    "StatusLeft",
    "StatusRight",
    "StatusDefault",
    "Border",
    "ScrollbarUp",
    "ScrollbarSlider",
    "ScrollbarDown",
    "Empty",
    "Control0",
    "Control1",
    "Control2",
    "Control3",
    "Control4",
    "Control5",
    "Control6",
    "Control7",
    "Control8",
    "Control9",
];

/// `KEYC_NUSER`: how many `UserN` keys there are.
pub(super) const NUSER: u64 = 1000;

/// A key as tmux numbers it. Two keys are the same key when their codes are
/// equal, and the derived order is tmux's binding order.
///
/// The flag bits (`KEYC_KEYPAD`, `KEYC_CURSOR`, ...) say how a key arrived,
/// not which key it is; a binding never keeps them ([`Key::without_flags`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(pub(super) u64);

const fn function(n: u64) -> Key {
    Key(ty::FUNCTION << SHIFT_TYPE | n)
}

impl Key {
    /// `KEYC_NONE`: no key. Not bindable.
    pub const NONE: Self = function(0);
    /// `KEYC_UNKNOWN`: what a string that is not a key looks up as.
    pub const UNKNOWN: Self = function(1);
    pub const FOCUS_IN: Self = function(2);
    pub const FOCUS_OUT: Self = function(3);
    /// `KEYC_ANY`: matches any key not otherwise bound in a table.
    pub const ANY: Self = function(4);
    pub const PASTE_START: Self = function(5);
    pub const PASTE_END: Self = function(6);
    pub const BSPACE: Self = function(7);
    pub const F1: Self = function(8);
    pub const IC: Self = function(20);
    pub const DC: Self = function(21);
    pub const HOME: Self = function(22);
    pub const END: Self = function(23);
    pub const NPAGE: Self = function(24);
    pub const PPAGE: Self = function(25);
    pub const BTAB: Self = function(26);
    pub const UP: Self = function(27);
    pub const DOWN: Self = function(28);
    pub const LEFT: Self = function(29);
    pub const RIGHT: Self = function(30);
    pub const KP_SLASH: Self = function(31);
    pub const REPORT_DARK_THEME: Self = function(47);
    pub const REPORT_LIGHT_THEME: Self = function(48);
    /// `KEYC_MOUSE`: an unclassified mouse event.
    pub const MOUSE: Self = function(49);
    /// `KEYC_DRAGGING`: a drag is in progress.
    pub const DRAGGING: Self = function(50);

    /// The code as tmux numbers it.
    #[must_use]
    pub const fn code(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn from_code(code: u64) -> Self {
        Self(code)
    }

    /// An ASCII or control character key (`'a'`, `0x1b`).
    #[must_use]
    pub const fn ascii(byte: u8) -> Self {
        Self(byte as u64)
    }

    /// With `modifiers` set (`KEYC_CTRL`, ...): `Key::ascii(b'a').ctrl()`.
    #[must_use]
    pub const fn ctrl(self) -> Self {
        Self(self.0 | CTRL)
    }

    #[must_use]
    pub const fn meta(self) -> Self {
        Self(self.0 | META)
    }

    #[must_use]
    pub const fn shift(self) -> Self {
        Self(self.0 | SHIFT)
    }

    /// `KEYC_LITERAL|key`: a byte a program gets as it is.
    #[must_use]
    pub const fn literal(self) -> Self {
        Self(self.0 | LITERAL)
    }

    #[must_use]
    pub const fn is_literal(self) -> bool {
        self.0 & LITERAL != 0
    }

    /// `key & ~KEYC_MASK_FLAGS`: how bindings store a key.
    #[must_use]
    pub const fn without_flags(self) -> Self {
        Self(self.0 & !MASK_FLAGS)
    }

    /// `key & (KEYC_MASK_KEY|KEYC_MASK_MODIFIERS)`: what `list-keys KEY`
    /// compares (cmd-list-keys.c:121).
    #[must_use]
    pub const fn key_and_modifiers(self) -> Self {
        Self(self.0 & (MASK_KEY | MASK_MODIFIERS))
    }

    /// The key without modifiers or flags (`key & KEYC_MASK_KEY`).
    #[must_use]
    pub const fn base(self) -> Self {
        Self(self.0 & MASK_KEY)
    }

    #[must_use]
    pub const fn has_ctrl(self) -> bool {
        self.0 & CTRL != 0
    }

    #[must_use]
    pub const fn has_meta(self) -> bool {
        self.0 & META != 0
    }

    #[must_use]
    pub const fn has_shift(self) -> bool {
        self.0 & SHIFT != 0
    }

    /// The `n`th function key, `F1` being 1 (`KEYC_F1 + n - 1`).
    #[must_use]
    pub const fn function_key(n: u8) -> Self {
        Self(Self::F1.0 + n as u64 - 1)
    }

    /// The `n`th numeric keypad key in tmux's order (`KP/` 0 to `KP.` 15,
    /// tmux.h:392-407), with `KEYC_KEYPAD` as tty-keys.c gives it.
    #[must_use]
    pub const fn keypad(n: u8) -> Self {
        Self((Self::KP_SLASH.0 + n as u64) | KEYPAD)
    }

    /// Which keypad key this is, modifiers and flags ignored.
    #[must_use]
    pub fn keypad_index(self) -> Option<u8> {
        let n = (self.0 & MASK_KEY).checked_sub(Self::KP_SLASH.0)?;
        u8::try_from(n).ok().filter(|n| *n < 16)
    }

    /// `KEYC_IS_USER` (tmux.h:214): a `UserN` key.
    #[must_use]
    pub const fn is_user(self) -> bool {
        (self.0 >> SHIFT_TYPE) & 0xff == ty::USER
    }

    /// `KEYC_IS_MOUSE` (tmux.h:222): a mouse key of any kind.
    #[must_use]
    pub const fn is_mouse(self) -> bool {
        let ty = (self.0 >> SHIFT_TYPE) & 0xff;
        self.0 & MASK_KEY == Self::MOUSE.0 || (ty >= ty::MOUSEMOVE && ty <= ty::TRIPLECLICK)
    }

    /// The modifier bits alone (`sort_key_binding_cmp`, `-O modifier`).
    #[must_use]
    pub const fn modifiers(self) -> u64 {
        self.0 & MASK_MODIFIERS
    }

    /// `KEYC_MAKE_MOUSE_KEY(type, button, location)` (tmux.h:273): the key
    /// a located mouse event is bound as. `button` is tmux's key button
    /// number (1-3, 6-11, 0 for wheel and motion).
    #[must_use]
    pub const fn mouse(kind: MouseKind, button: u8, location: MouseLocation) -> Self {
        Self((kind as u64) << SHIFT_TYPE | (button as u64) << 8 | location as u64)
    }

    /// The type of a located mouse key.
    #[must_use]
    pub const fn mouse_kind(self) -> Option<MouseKind> {
        Some(match (self.0 & MASK_KEY) >> SHIFT_TYPE {
            ty::MOUSEMOVE => MouseKind::Move,
            ty::MOUSEDOWN => MouseKind::Down,
            ty::MOUSEUP => MouseKind::Up,
            ty::MOUSEDRAG => MouseKind::Drag,
            ty::MOUSEDRAGEND => MouseKind::DragEnd,
            ty::WHEELDOWN => MouseKind::WheelDown,
            ty::WHEELUP => MouseKind::WheelUp,
            ty::SECONDCLICK => MouseKind::SecondClick,
            ty::DOUBLECLICK => MouseKind::DoubleClick,
            ty::TRIPLECLICK => MouseKind::TripleClick,
            _ => return None,
        })
    }
}

/// `enum key_code_type`'s mouse types, numbered as tmux numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Move = 3,
    Down = 4,
    Up = 5,
    Drag = 6,
    DragEnd = 7,
    WheelDown = 8,
    WheelUp = 9,
    SecondClick = 10,
    DoubleClick = 11,
    TripleClick = 12,
}

/// `enum key_code_mouse_location` (tmux.h:184-205), numbered as tmux
/// numbers them; [`LOCATIONS`] names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseLocation {
    Pane = 0,
    Status = 1,
    StatusLeft = 2,
    StatusRight = 3,
    StatusDefault = 4,
    Border = 5,
    ScrollbarUp = 6,
    ScrollbarSlider = 7,
    ScrollbarDown = 8,
    Empty = 9,
    /// `Control0`; `Control0 + n` is [`MouseLocation::control`].
    Control0 = 10,
    Control1 = 11,
    Control2 = 12,
    Control3 = 13,
    Control4 = 14,
    Control5 = 15,
    Control6 = 16,
    Control7 = 17,
    Control8 = 18,
    Control9 = 19,
}

impl MouseLocation {
    /// `KEYC_MOUSE_LOCATION_CONTROL0 + n`, `n` below 10.
    #[must_use]
    pub const fn control(n: u8) -> Self {
        match n {
            0 => Self::Control0,
            1 => Self::Control1,
            2 => Self::Control2,
            3 => Self::Control3,
            4 => Self::Control4,
            5 => Self::Control5,
            6 => Self::Control6,
            7 => Self::Control7,
            8 => Self::Control8,
            _ => Self::Control9,
        }
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({:#x}, {})", self.0, self.name(true))
    }
}

/// `key_string_lookup_key(key, 0)`.
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name(false))
    }
}
