//! Colours as Git's settings and formats name them: `red`, `bold ul brightblue`, `#ff0000`, `12 #abc`.

use anyhow::{Result, bail};

const NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
const ATTRIBUTES: [(&str, u8, u8); 7] = [
    ("bold", 1, 22),
    ("dim", 2, 22),
    ("italic", 3, 23),
    ("ul", 4, 24),
    ("blink", 5, 25),
    ("reverse", 7, 27),
    ("strike", 9, 29),
];

/// What ends every colour.
pub const RESET: &str = "\x1b[m";

/// The escape sequence for `text`. It is empty if nothing is to change.
pub fn escape(text: &str) -> Result<String> {
    let (mut codes, mut colours) = (Vec::new(), Vec::new());
    for word in text.split_whitespace() {
        let word = word.to_ascii_lowercase();
        if word == "reset" {
            codes.push(String::new());
        } else if let Some(attribute) = attribute(&word) {
            codes.push(attribute.to_string());
        } else {
            match colour(&word, if colours.is_empty() { 30 } else { 40 }) {
                Some(colour) if colours.len() < 2 => colours.push(colour),
                _ => bail!("'{text}' is not a colour"),
            }
        }
    }
    // (Attributes come first, in the order of their numbers.)
    codes.sort_by_key(|code| code.parse::<u8>().unwrap_or(0));
    codes.extend(colours.into_iter().filter(|colour| !colour.is_empty()));
    Ok(if codes.is_empty() { String::new() } else { format!("\x1b[{}m", codes.join(";")) })
}

fn attribute(word: &str) -> Option<u8> {
    let (is_off, name) = match word.strip_prefix("no") {
        Some(name) => (true, name.strip_prefix('-').unwrap_or(name)),
        None => (false, word),
    };
    ATTRIBUTES.iter().find(|(known, ..)| *known == name).map(|(_, on, off)| if is_off { *off } else { *on })
}

/// The numbers of a colour, for the text (`base` 30) or what is behind it (40).
fn colour(word: &str, base: u8) -> Option<String> {
    if word == "normal" || word == "-1" {
        return Some(String::new());
    }
    if word == "default" {
        return Some((base + 9).to_string());
    }
    if let Some(digits) = word.strip_prefix('#') {
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        let part = |text: &str| u8::from_str_radix(text, 16).ok();
        let parts: Vec<u8> = match digits.len() {
            3 => (0..3).filter_map(|i| part(&digits[i..=i]).map(|n| n * 17)).collect(),
            6 => (0..3).filter_map(|i| part(&digits[2 * i..2 * i + 2])).collect(),
            _ => return None,
        };
        return Some(format!("{};2;{};{};{}", base + 8, parts[0], parts[1], parts[2]));
    }
    let (bright, name) = word.strip_prefix("bright").map_or((0, word), |name| (60, name));
    if let Some(n) = NAMES.iter().position(|known| *known == name) {
        return Some((base + bright + n as u8).to_string());
    }
    match word.parse::<u8>().ok().filter(|_| word.bytes().all(|b| b.is_ascii_digit()))? {
        n @ 0..=7 => Some((base + n).to_string()),
        n @ 8..=15 => Some((base + 60 + n - 8).to_string()),
        n => Some(format!("{};5;{n}", base + 8)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Git writes for them.
    #[test]
    fn colours_are_those_of_git() {
        for (text, codes) in [
            ("red", "31"),
            ("RED", "31"),
            ("bold", "1"),
            ("nobold", "22"),
            ("no-bold red", "22;31"),
            ("brightred", "91"),
            ("196", "38;5;196"),
            ("1 2", "31;42"),
            ("red blue reverse", "7;31;44"),
            ("default", "39"),
            ("normal red", "41"),
            ("#abc", "38;2;170;187;204"),
            ("#ff0000 ul", "4;38;2;255;0;0"),
            ("dim italic ul blink reverse strike", "2;3;4;5;7;9"),
            ("reset red", ";31"),
        ] {
            assert_eq!(escape(text).unwrap(), format!("\x1b[{codes}m"), "{text}");
        }
        for text in ["", "normal", "-1"] {
            assert_eq!(escape(text).unwrap(), "", "{text}");
        }
        for text in ["xyz", "red xyz", "300", "bright-red", "red red red", "#12", "#ggg", "#äb", "+5"] {
            assert!(escape(text).is_err(), "{text}");
        }
    }
}
