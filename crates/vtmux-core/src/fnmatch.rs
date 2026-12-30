//! glibc fnmatch with the flags tmux uses: no pathname/period restrictions,
//! backslash escapes on, optionally `FNM_CASEFOLD`. Match the entire string.
//! glibc tries wide characters first, then bytes even when the wide match merely
//! fails (posix/fnmatch.c:279); `??` therefore matches a two-byte `é`.
use crate::regex::{Class, lower};

#[derive(Clone)]
enum Token {
    Literal(char),
    Any,
    Star,
    Bracket { negated: bool, items: Vec<Item> },
    Fail,
}
#[derive(Clone)]
enum Item {
    Char(char),
    Range(char, char),
    Class(Class),
    /// A range that ends in a character or equivalence class
    /// (`[a-[:digit:]]`): glibc's bracket loop gives up on reaching it, so
    /// the bracket fails unless an earlier item already matched.
    Fail,
}

/// Match an entire string, with glibc's UTF-8 then byte fallback semantics.
#[must_use]
pub fn matches(pattern: &str, text: &str, ignore_case: bool) -> bool {
    use crate::rawstr::{c_str, is_utf8, to_bytes};
    let (pattern, text) = (c_str(pattern), c_str(text));
    // A string that is not UTF-8 has no wide form (`mbsrtowcs` fails): only
    // the byte pass runs.
    (is_utf8(pattern)
        && is_utf8(text)
        && run(
            &pattern.chars().collect::<Vec<_>>(),
            &text.chars().collect::<Vec<_>>(),
            ignore_case,
            true,
        ))
        || run(
            &to_bytes(pattern)
                .iter()
                .copied()
                .map(char::from)
                .collect::<Vec<_>>(),
            &to_bytes(text)
                .iter()
                .copied()
                .map(char::from)
                .collect::<Vec<_>>(),
            ignore_case,
            false,
        )
}

fn fold(c: char, icase: bool, wide: bool) -> char {
    if !icase {
        c
    } else if wide {
        lower(c)
    } else {
        c.to_ascii_lowercase()
    }
}

fn run(pattern: &[char], text: &[char], icase: bool, wide: bool) -> bool {
    // Rolling dynamic programming bounds stack and memory independently of pattern.
    let mut previous = vec![false; text.len() + 1];
    previous[0] = true;
    for token in tokenize(pattern) {
        let mut next = vec![false; text.len() + 1];
        if matches!(token, Token::Star) {
            next[0] = previous[0];
            for i in 1..=text.len() {
                next[i] = previous[i] || next[i - 1];
            }
        } else {
            for (i, &c) in text.iter().enumerate() {
                next[i + 1] = previous[i]
                    && match &token {
                        Token::Literal(a) => fold(*a, icase, wide) == fold(c, icase, wide),
                        Token::Any => true,
                        Token::Bracket { negated, items } => {
                            // Items in order: the first that matches decides,
                            // a `Fail` reached before it fails the bracket.
                            let hit = items.iter().find_map(|item| match item {
                                Item::Fail => Some(false),
                                item => item_matches(item, c, icase, wide).then_some(true),
                            });
                            match hit {
                                Some(true) => !*negated,
                                Some(false) => false,
                                None => *negated,
                            }
                        }
                        Token::Fail | Token::Star => false,
                    };
            }
        }
        previous = next;
    }
    previous[text.len()]
}

/// Whether one bracket item matches `c`.
fn item_matches(item: &Item, c: char, icase: bool, wide: bool) -> bool {
    match item {
        Item::Char(a) => fold(*a, icase, wide) == fold(c, icase, wide),
        Item::Class(class) => {
            if wide || c.is_ascii() {
                class.contains(c)
            } else {
                false
            }
        }
        Item::Range(a, b) => {
            let (a, b, c) = (
                fold(*a, icase, wide),
                fold(*b, icase, wide),
                fold(c, icase, wide),
            );
            // Builtin C LC_COLLATE has wide sequence values only
            // through Latin-1. An unknown high endpoint retains
            // the ASCII interval, or the exact known low endpoint.
            if wide && b > '\u{ff}' {
                c <= '\u{ff}' && a <= c && (c <= '\u{7f}' || c == a)
            } else {
                (!wide || c <= '\u{ff}') && a <= c && c <= b
            }
        }
        Item::Fail => false,
    }
}

/// A compiled pattern: [`matches`] over many texts.
pub struct Glob {
    /// `*literal*`, matched by a substring search.
    literal: Option<String>,
    wide: Option<Vec<Token>>,
    bytes: Vec<Token>,
    ascii: bool,
    icase: bool,
}

impl Glob {
    #[must_use]
    pub fn new(pattern: &str, icase: bool) -> Self {
        use crate::rawstr::{c_str, is_utf8, to_bytes};
        let pattern = c_str(pattern);
        let utf8 = is_utf8(pattern);
        let literal = pattern
            .strip_prefix('*')
            .and_then(|p| p.strip_suffix('*'))
            .filter(|p| !icase && utf8 && !p.contains(['*', '?', '[', '\\', '\0']))
            .map(str::to_owned);
        Self {
            literal,
            wide: utf8.then(|| tokenize(&pattern.chars().collect::<Vec<_>>())),
            bytes: tokenize(
                &to_bytes(pattern)
                    .iter()
                    .copied()
                    .map(char::from)
                    .collect::<Vec<_>>(),
            ),
            ascii: pattern.is_ascii() && utf8,
            icase,
        }
    }

    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        use crate::rawstr::{c_str, is_utf8, to_bytes};
        let text = c_str(text);
        if let Some(l) = &self.literal
            && !text.contains('\0')
        {
            return text.contains(l.as_str());
        }
        let utf8 = is_utf8(text);
        if let Some(wide) = &self.wide
            && utf8
        {
            if greedy(wide, text.chars(), self.icase, true) {
                return true;
            }
            // The byte pass reads ASCII as the wide one does.
            if self.ascii && text.is_ascii() {
                return false;
            }
        }
        greedy(
            &self.bytes,
            to_bytes(text).iter().copied().map(char::from),
            self.icase,
            false,
        )
    }
}

/// Every token but a star takes exactly one character, so going back to the
/// last star alone is exact.
fn greedy(
    tokens: &[Token],
    mut text: impl Iterator<Item = char> + Clone,
    icase: bool,
    wide: bool,
) -> bool {
    let mut at = 0;
    let mut back: Option<(usize, _)> = None;
    loop {
        if matches!(tokens.get(at), Some(Token::Star)) {
            at += 1;
            if at == tokens.len() {
                return true;
            }
            back = Some((at, text.clone()));
            continue;
        }
        let Some(c) = text.next() else {
            return at == tokens.len();
        };
        if tokens
            .get(at)
            .is_some_and(|t| token_matches(t, c, icase, wide))
        {
            at += 1;
            continue;
        }
        let Some((star, from)) = &mut back else {
            return false;
        };
        from.next();
        at = *star;
        text = from.clone();
    }
}

fn token_matches(token: &Token, c: char, icase: bool, wide: bool) -> bool {
    match token {
        Token::Literal(a) => *a == c || (icase && fold(*a, icase, wide) == fold(c, icase, wide)),
        Token::Any => true,
        Token::Bracket { negated, items } => {
            let hit = items.iter().find_map(|item| match item {
                Item::Fail => Some(false),
                item => item_matches(item, c, icase, wide).then_some(true),
            });
            match hit {
                Some(true) => !*negated,
                Some(false) => false,
                None => *negated,
            }
        }
        Token::Fail | Token::Star => false,
    }
}

fn tokenize(pattern: &[char]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while let Some(&c) = pattern.get(at) {
        at += 1;
        tokens.push(match c {
            '*' => Token::Star,
            '?' => Token::Any,
            '\\' => match pattern.get(at) {
                Some(&c) => {
                    at += 1;
                    Token::Literal(c)
                }
                None => Token::Fail,
            },
            '[' => match bracket(pattern, at) {
                Some((token, end)) => {
                    at = end;
                    token
                }
                None => Token::Literal('['),
            },
            c => Token::Literal(c),
        });
    }
    tokens
}

fn bracket(pattern: &[char], mut at: usize) -> Option<(Token, usize)> {
    let negated = pattern.get(at).is_some_and(|c| matches!(c, '!' | '^'));
    if negated {
        at += 1;
    }
    let mut items = Vec::new();
    while let Some(&c) = pattern.get(at) {
        if c == ']' && !items.is_empty() {
            return Some((Token::Bracket { negated, items }, at + 1));
        }
        // `[=a=]` starts no range (`[[=a=]-z]` is `a`, `-` and `z`); `[.a.]`
        // does.
        let equivalence = class_opener(pattern, at) == Some('=');
        let (item, end) = bracket_item(pattern, at)?;
        at = end;
        if let Item::Char(a) = item
            && !equivalence
            && pattern.get(at) == Some(&'-')
            && pattern.get(at + 1) != Some(&']')
        {
            let ends_in_class = matches!(class_opener(pattern, at + 1), Some(':' | '='));
            let (b, end) = bracket_item(pattern, at + 1)?;
            items.push(match b {
                Item::Char(b) if !ends_in_class => Item::Range(a, b),
                _ => Item::Fail,
            });
            at = end;
        } else {
            items.push(item);
        }
    }
    None
}

/// The `:`, `.` or `=` of a `[:`, `[.` or `[=` at `at`.
fn class_opener(pattern: &[char], at: usize) -> Option<char> {
    (pattern.get(at) == Some(&'['))
        .then(|| pattern.get(at + 1).copied())
        .flatten()
        .filter(|c| matches!(c, ':' | '.' | '='))
}

fn bracket_item(pattern: &[char], at: usize) -> Option<(Item, usize)> {
    let c = *pattern.get(at)?;
    if c == '\\' {
        return Some((Item::Char(*pattern.get(at + 1)?), at + 2));
    }
    if c == '['
        && pattern
            .get(at + 1)
            .is_some_and(|c| matches!(c, ':' | '.' | '='))
    {
        let delimiter = pattern[at + 1];
        let end = (at + 2..pattern.len().saturating_sub(1))
            .find(|&i| pattern[i] == delimiter && pattern[i + 1] == ']')?;
        let name: String = pattern[at + 2..end].iter().collect();
        let item = if delimiter == ':' {
            Class::parse(&name).map(Item::Class)?
        } else {
            let mut chars = name.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            Item::Char(c)
        };
        return Some((item, end + 2));
    }
    Some((Item::Char(c), at + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("regex/fnmatch_golden.in");
    #[test]
    fn fnmatch_glibc_goldens() {
        for (pattern, text, icase, expected) in rows() {
            assert_eq!(
                matches(pattern, text, icase),
                expected,
                "{pattern:?}, {text:?}, i={icase}"
            );
            assert_eq!(
                Glob::new(pattern, icase).matches(text),
                expected,
                "glob {pattern:?}, {text:?}, i={icase}"
            );
        }
    }

    #[test]
    fn glob_utf8_and_case_edges() {
        // `??` must still match two-byte UTF-8 `é` via the byte fallback pass.
        for icase in [false, true] {
            let g = Glob::new("??", icase);
            assert!(g.matches("\u{e9}"));
            assert_eq!(g.matches("\u{e9}"), matches("??", "\u{e9}", icase));

            let g = Glob::new("*??*", icase);
            assert!(g.matches("x\u{e9}y"));
            assert_eq!(g.matches("x\u{e9}y"), matches("*??*", "x\u{e9}y", icase));
        }

        // Case-sensitive literal shortcut vs case-insensitive folding.
        assert!(Glob::new("*foo*", false).matches("barfoobaz"));
        assert!(!Glob::new("*foo*", false).matches("barFOObaz"));
        assert!(Glob::new("*foo*", true).matches("barFOObaz"));
        assert!(Glob::new("*\u{e9}*", true).matches("x\u{c9}y"));
        assert!(!Glob::new("*\u{e9}*", false).matches("x\u{c9}y"));
    }

    #[test]
    fn glob_matches_random_patterns() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % n as u64).unwrap()
        };
        let pat_parts = [
            "*",
            "?",
            "a",
            "b",
            "A",
            "\u{e9}",
            "\u{c9}",
            "[ab]",
            "[!a]",
            "[a-",
            "]",
            "[[:upper:]]",
            "\\",
            "\u{4f60}",
            "[\u{e9}-\u{ff}]",
            "\0\u{10ffc3}",
            "\0\u{10ffa9}",
        ];
        let txt_parts = [
            "a",
            "b",
            "A",
            "B",
            "\u{e9}",
            "\u{c9}",
            "\u{4f60}",
            "]",
            "-",
            "[",
            "\0\u{10ffc3}",
            "\0\u{10ffa9}",
            " ",
        ];
        for i in 0..50_000 {
            let mut pat: String = (0..next(6))
                .map(|_| pat_parts[next(pat_parts.len())])
                .collect();
            if i % 2 == 0 {
                pat = format!("*{pat}*");
            }
            let text: String = (0..next(9))
                .map(|_| txt_parts[next(txt_parts.len())])
                .collect();
            for icase in [false, true] {
                let want = matches(&pat, &text, icase);
                assert_eq!(
                    Glob::new(&pat, icase).matches(&text),
                    want,
                    "{pat:?} {text:?} i={icase}"
                );
            }
        }
    }
}
