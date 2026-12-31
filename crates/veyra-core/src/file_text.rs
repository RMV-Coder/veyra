//! The text of files for checks that look for something in it, such as the secret scan.
//!
//! Git takes UTF-16 for binary, and so do `diff`, `merge` and the like. But it is what Windows PowerShell writes with `>`, so a
//! check that leaves it out would say that all is well without having looked.

use std::borrow::Cow;

use gix::bstr::ByteSlice;

use crate::diff::is_binary;

/// How much of a file to look at to tell what it is, as Git does.
pub const SAMPLE_BYTES: usize = 8000;

/// The text in `data`, or `None` if it is binary. What isn't valid in it is replaced.
pub fn for_checks(data: &[u8]) -> Option<Cow<'_, str>> {
    match data {
        [0xff, 0xfe, rest @ ..] => Some(utf16(rest, u16::from_le_bytes)),
        [0xfe, 0xff, rest @ ..] => Some(utf16(rest, u16::from_be_bytes)),
        _ if !is_binary(data) => Some(data.to_str_lossy()),
        _ if is_utf16(data, u16::from_le_bytes) => Some(utf16(data, u16::from_le_bytes)),
        _ if is_utf16(data, u16::from_be_bytes) => Some(utf16(data, u16::from_be_bytes)),
        _ => None,
    }
}

fn utf16(data: &[u8], read: fn([u8; 2]) -> u16) -> Cow<'static, str> {
    let units = data.as_chunks().0.iter().map(|unit| read(*unit));
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// Is this UTF-16 without a byte order mark? Then almost all characters are from Latin-1, so every second byte is 0, and none is a
/// control character that text doesn't have.
fn is_utf16(data: &[u8], read: fn([u8; 2]) -> u16) -> bool {
    let units = data[..data.len().min(SAMPLE_BYTES)].as_chunks().0;
    let is_control = |unit: u16| unit < 0x20 && !matches!(unit, 0x08..=0x0d | 0x1b);
    let mut latin = 0;
    for unit in units.iter().map(|unit| read(*unit)) {
        if is_control(unit) {
            return false;
        }
        latin += usize::from(unit < 0x100);
    }
    latin > 0 && latin * 10 >= units.len() * 9
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(text: &str, unit: fn(u16) -> [u8; 2]) -> Vec<u8> {
        text.encode_utf16().flat_map(unit).collect()
    }

    #[test]
    fn utf16_is_text() {
        let text = "k = \"\u{e9}\u{1f980}\"\r\n\tmore text, so that almost all of it is Latin\r\n";
        for unit in [u16::to_le_bytes, u16::to_be_bytes] {
            for (data, expected) in [
                (encoded(&format!("\u{feff}{text}"), unit), text),
                (encoded("\u{feff}\u{65e5}\u{672c}", unit), "\u{65e5}\u{672c}"),
                (encoded(text, unit), text),
                (encoded("a", unit), "a"),
            ] {
                assert_eq!(for_checks(&data).as_deref(), Some(expected), "{data:?}");
            }
            // (What isn't valid doesn't hide the rest.)
            let cut = [encoded("\u{feff}abc", unit), vec![0]].concat();
            assert_eq!(for_checks(&cut).as_deref(), Some("abc"));
        }
        assert_eq!(for_checks(b"\xff\xfe\0\xd8a\0").as_deref(), Some("\u{fffd}a"));
        assert_eq!(for_checks(b"a\xff").as_deref(), Some("a\u{fffd}"));
        assert_eq!(for_checks(b"").as_deref(), Some(""));
    }

    #[test]
    fn binary_files_are_not_text() {
        let numbers: Vec<u8> = (0..400u16).flat_map(u16::to_le_bytes).collect();
        let picture = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x01\0\0\0\x01\0\x08\x06\0\0\0";
        for data in [&numbers[..], picture, b"text\0more text", b"\0", b"\0\0\0\0", &[0x41, 0, 0, 0].repeat(9)] {
            assert_eq!(for_checks(data), None, "{data:?}");
        }
    }
}
