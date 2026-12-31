//! Text in the columns of a terminal: how wide it is, cut to a width, and wrapped.

use gix::bstr::{BStr, BString, ByteSlice, ByteVec};
use unicode_width::UnicodeWidthChar;

/// The parts of `text`, with the columns that each takes: characters, and escape sequences for colours, which take none.
fn parts(text: &BStr) -> impl Iterator<Item = (&[u8], usize)> {
    let mut rest: &[u8] = text;
    std::iter::from_fn(move || {
        let (part, columns) = match escape(rest) {
            Some(len) => (len, 0),
            None => {
                let (_, len, char) = rest.char_indices().next()?;
                (len, char.width().unwrap_or(0))
            }
        };
        let (part, others) = rest.split_at(part);
        rest = others;
        Some((part, columns))
    })
}

/// How long the escape sequence for a colour is with which `text` starts.
fn escape(text: &[u8]) -> Option<usize> {
    let rest = text.strip_prefix(b"\x1b[")?;
    let len = rest.iter().take_while(|c| c.is_ascii_digit() || **c == b';').count();
    (rest.get(len) == Some(&b'm')).then_some(len + 3)
}

/// How many columns `text` takes. If it isn't UTF-8, nobody knows, and like Git this counts its bytes.
pub fn width(text: &BStr) -> usize {
    if text.to_str().is_err() {
        return text.len();
    }
    parts(text).map(|(_, columns)| columns).sum()
}

/// `text` with `..` instead of the characters that start in the columns `cut`. Colours stay, and so does text that isn't UTF-8.
pub fn shortened(text: &BStr, cut: std::ops::Range<usize>) -> BString {
    if text.to_str().is_err() {
        return text.to_owned();
    }
    let (mut out, mut column, mut is_cut) = (BString::default(), 0, false);
    for (part, columns) in parts(text) {
        if columns == 0 || !cut.contains(&column) {
            out.push_str(part);
        } else if !is_cut {
            out.push_str("..");
            is_cut = true;
        }
        column += columns;
    }
    out
}

/// `text` in lines of `width` columns, or with its own lines if that is 0. The first one is indented by `first`, and the others
/// by `others`.
///
/// Like Git, it joins lines, except where the next one is empty or doesn't start with a letter or a digit.
pub fn wrapped(text: &BStr, width: usize, first: usize, others: usize) -> BString {
    let mut out = BString::default();
    let indented =
        |out: &mut BString, indent: &mut usize| out.extend(std::iter::repeat_n(b' ', std::mem::take(indent)));
    let mut indent = first;
    if width == 0 {
        for line in text.lines_with_terminator() {
            indented(&mut out, &mut indent);
            out.push_str(line);
            indent = others;
        }
        return out;
    }
    // What comes before `start` is written. The line can end at `space`.
    let (mut column, mut start, mut space, mut at) = (first, 0, None, 0);
    loop {
        let rest = &text[at..];
        if let Some(len) = escape(rest) {
            at += len;
            continue;
        }
        let next = rest.first().copied();
        if next.is_some_and(|c| !c.is_ascii_whitespace() || c == b'\r') {
            let (part, columns) = parts(rest.as_bstr()).next().unwrap_or((b" ", 0));
            at += part.len();
            column += columns;
            continue;
        }
        if let Some(space) = space.take_if(|_| column > width) {
            out.push(b'\n');
            (at, start, column, indent) = (space + 1, space + 1, others, others);
            continue;
        }
        if next.is_none() && start == at {
            return out;
        }
        indented(&mut out, &mut indent);
        out.push_str(&text[start..at]);
        let Some(next) = next else { return out };
        (start, space) = (at, Some(at));
        at += 1;
        match (next, text.get(at)) {
            (b'\n', Some(after)) if after.is_ascii_alphanumeric() => {
                out.push(b' ');
                start = at;
                column += 1;
            }
            (b'\n', after) => {
                out.push(b'\n');
                match after {
                    Some(b'\n') => {
                        out.push(b'\n');
                        at += 1;
                    }
                    Some(after) if after.is_ascii_whitespace() => at += 1,
                    _ => {}
                }
                (start, space, column, indent) = (at, None, others, others);
            }
            (b'\t', _) => column = (column | 7) + 1,
            _ => column += 1,
        }
    }
}

/// `text` as UTF-8, if a commit says that it has another `encoding`, and it's one that is known.
pub fn decoded(text: &[u8], encoding: &[u8]) -> Option<String> {
    let encoding = encoding_rs::Encoding::for_label(encoding).filter(|encoding| *encoding != encoding_rs::UTF_8)?;
    Some(encoding.decode_without_bom_handling(text).0.into_owned())
}

/// Is that a name of UTF-8?
pub fn is_utf_8(encoding: &str) -> bool {
    encoding_rs::Encoding::for_label(encoding.as_bytes()) == Some(encoding_rs::UTF_8)
}

/// `text` in `encoding`, if that is known and has all of its characters.
pub fn encoded(text: &str, encoding: &str) -> Option<Vec<u8>> {
    let known = encoding_rs::Encoding::for_label(encoding.as_bytes())?;
    // (For browsers, ISO-8859-1 and ASCII are other names of Windows-1252. That has more characters, such as the euro.)
    let name = encoding.trim().to_ascii_lowercase();
    if known == encoding_rs::WINDOWS_1252 && !name.contains("1252") {
        let last = if name.contains("ascii") || name == "ansi_x3.4-1968" { 0x7f } else { 0xff };
        return text.chars().map(|char| u8::try_from(u32::from(char)).ok().filter(|byte| *byte <= last)).collect();
    }
    let (encoded, _, has_errors) = known.encode(text);
    (!has_errors).then(|| encoded.into_owned())
}

/// What is between the tabs of `line`, with the number of spaces that stand for the tab before it. They reach to the next
/// multiple of `size` columns. After text that isn't UTF-8, the columns are unknown, and the rest of the line is one part.
pub fn between_tabs(line: &BStr, size: usize) -> Vec<(usize, &BStr)> {
    let (mut found, mut rest, mut spaces, mut column) = (Vec::new(), line, 0, 0);
    while let Some((part, after)) = rest.split_once_str("\t").filter(|(part, _)| part.to_str().is_ok()) {
        found.push((spaces, part.as_bstr()));
        column += spaces + width(part.as_bstr());
        spaces = size - column % size;
        rest = after.as_bstr();
    }
    found.push((spaces, rest));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_that_are_not_utf_8_are_counted_and_stay() {
        let text = BStr::new(b"\x1b[31m\tcaf\xe9");
        assert_eq!((width(text), shortened(text, 1..9)), (10, text.to_owned()));
    }

    #[test]
    fn colours_take_no_columns() {
        assert_eq!(width("aaa\x1b[31mb漢\x1b[1;32m\x1b[m".into()), 6);
        assert_eq!(width("\x1b[3".into()), 2);
        assert_eq!(width("e\u{301}🎉".into()), 3);
    }

    #[test]
    fn text_is_shortened_as_in_git() {
        let text = "side: ünïcode 漢字 and".into();
        assert_eq!(shortened(text, 14..99), "side: ünïcode ..");
        assert_eq!(shortened(text, 15..99), "side: ünïcode 漢..");
        assert_eq!(shortened(text, 0..15), "..字 and");
        assert_eq!(shortened("\x1b[31mabc\x1b[m".into(), 1..9), "\x1b[31ma..\x1b[m");
    }

    /// What Git makes of them with `%w(<width>,<first>,<others>)`.
    #[test]
    fn text_is_wrapped_as_in_git() {
        for (text, (width, first, others), expected) in [
            ("aaa\n- bbb\n* ccc", (10, 2, 3), "  aaa\n   - bbb\n   * ccc"),
            ("aaa\n(d) e\n1 f", (10, 0, 0), "aaa\n(d) e 1 f"),
            ("aaa\n(d) e\n1 f", (10, 2, 3), "  aaa\n   (d) e 1\n   f"),
            ("aaa\n(d) e\n1 f", (0, 2, 3), "  aaa\n   (d) e\n   1 f"),
            ("aaa\n\n\nbbb", (10, 0, 0), "aaa\n\n bbb"),
            ("aaa\n\n\nbbb", (10, 2, 3), "  aaa\n\n    bbb"),
            ("aaa\n\n\nbbb", (0, 2, 3), "  aaa\n   \n   \n   bbb"),
            ("aaa\n \nbbb", (10, 2, 3), "  aaa\n    bbb"),
            ("aaa \nbbb", (10, 2, 3), "  aaa  bbb"),
            ("aaa\n\n", (10, 2, 3), "  aaa\n\n"),
            ("aaa\n\n", (0, 2, 3), "  aaa\n   \n"),
            ("\n\naaa bbb", (10, 2, 3), "  \n\n   aaa bbb"),
            ("aaa\tbbb ccc", (10, 0, 0), "aaa\nbbb ccc"),
            ("aaa\tbbb ccc", (0, 2, 3), "  aaa\tbbb ccc"),
            ("aaaaaaaaaaaaaaa bbb", (10, 2, 3), "  aaaaaaaaaaaaaaa\n   bbb"),
            ("aaa  bbb  ccc", (10, 0, 0), "aaa  bbb \nccc"),
            ("aaa  bbb  ccc", (10, 2, 3), "  aaa  bbb\n    ccc"),
            ("aaa  bbb  ccc", (4, 1, 2), " aaa\n  \n  bbb\n  \n  ccc"),
            ("aaa  bbb  ccc", (10, 12, 3), "            aaa\n    bbb \n   ccc"),
            (" aaa bbb", (10, 2, 3), "   aaa bbb"),
            ("漢字 漢字 漢字", (10, 0, 0), "漢字 漢字\n漢字"),
            ("aaa\x1b[31mbbb\x1b[m ccc", (10, 2, 3), "  aaa\x1b[31mbbb\x1b[m\n   ccc"),
            ("aaa bbb ", (10, 2, 3), "  aaa bbb "),
            ("aaa\n_b\n.c\n<d\n\"e", (10, 0, 0), "aaa\n_b\n.c\n<d\n\"e"),
            ("aa bb cc dd ee ff", (10, 12, 3), "            aa\n   bb cc\n   dd ee\n   ff"),
            ("abcdefghij", (10, 2, 3), "  abcdefghij"),
            ("aaa\n  \n  bbb", (10, 2, 3), "  aaa\n    \n    bbb"),
            ("aaa\r\nbbb", (10, 2, 3), "  aaa\r bbb"),
            ("a\nü", (10, 0, 0), "a\nü"),
            ("a\n", (10, 2, 3), "  a\n"),
            ("", (10, 2, 3), ""),
        ] {
            assert_eq!(wrapped(text.into(), width, first, others), expected, "{text:?} in {width}");
        }
    }

    #[test]
    fn only_characters_of_an_encoding_are_written_in_it() {
        assert_eq!(encoded("caf\u{e9}", "ISO-8859-1").unwrap(), b"caf\xe9");
        assert_eq!((encoded("\u{20ac}", "latin1"), encoded("\u{20ac}", "ISO-8859-15")), (None, Some(vec![0xa4])));
        assert_eq!(encoded("\u{20ac}", "windows-1252"), Some(vec![0x80]));
        for ascii in ["US-ASCII", "ascii", "ANSI_X3.4-1968"] {
            assert_eq!((encoded("caf", ascii), encoded("caf\u{e9}", ascii)), (Some(b"caf".into()), None), "{ascii}");
        }
        assert_eq!(encoded("a", "nosuch"), None);
        assert!(is_utf_8("utf8") && is_utf_8("UTF-8") && !is_utf_8("latin1") && !is_utf_8("none"));
    }

    #[test]
    fn tabs_reach_to_the_next_stop() {
        let split = |line: &'static str, size| {
            let parts = between_tabs(line.into(), size).into_iter();
            parts.map(|(spaces, part)| (spaces, part.to_string())).collect::<Vec<_>>()
        };
        assert_eq!(split("\twith a\ttab", 8), [(0, "".into()), (8, "with a".into()), (2, "tab".into())]);
        assert_eq!(split("漢\tx", 4), [(0, "漢".into()), (2, "x".into())]);
        let line = BStr::new(b"a\tcaf\xe9\tb\tc");
        assert_eq!(between_tabs(line, 8), [(0, "a".into()), (7, BStr::new(b"caf\xe9\tb\tc"))]);
    }
}
