//! The patterns of `grep`, read as Git reads them.
//!
//! Git knows four kinds. In basic ones, which are the default, `+ ? | ( ) {` are plain characters unless a backslash precedes
//! them. In extended ones it is the other way round. Both are translated here into the syntax that `fancy-regex` reads. Perl's
//! is nearly that.
//!
//! What `\w`, `[[:alpha:]]` or `.` find in text that isn't English depends on the system with Git. Here, it is always Unicode.

use std::cmp::Reverse;
use std::iter::Peekable;
use std::ops::Range;
use std::str::Chars;

use anyhow::{Context, Result, anyhow, bail};
use fancy_regex::{CompileError, Error, Regex, RegexBuilder};

use crate::Repo;

/// How to read a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    Basic,
    Extended,
    /// Plain text.
    Fixed,
    Perl,
}

/// What `grep` looks for in a line.
#[derive(Debug)]
pub struct Pattern {
    /// One for each line of the pattern: any of them will do.
    alternatives: Vec<Regex>,
    /// The same, but only as whole words.
    words: Option<Vec<Regex>>,
}

impl Repo {
    /// How `grep` reads patterns if no option says it: `grep.patternType`, then `grep.extendedRegexp`.
    pub fn pattern_syntax(&self) -> Result<Option<Syntax>> {
        Ok(match self.config_get("grep.patternType").as_deref() {
            Some("basic") => Some(Syntax::Basic),
            Some("extended") => Some(Syntax::Extended),
            Some("fixed") => Some(Syntax::Fixed),
            Some("perl") => Some(Syntax::Perl),
            None | Some("default") => self
                .config_bool("grep.extendedRegexp")
                .map(|is_extended| if is_extended { Syntax::Extended } else { Syntax::Basic }),
            Some(other) => bail!(
                "grep.patternType is '{other}', but only basic, extended, fixed, perl and default mean something there"
            ),
        })
    }
}

impl Pattern {
    /// Read `text`. Each of its lines is a pattern of its own.
    pub fn new(text: &str, syntax: Syntax, ignore_case: bool, whole_words: bool) -> Result<Self> {
        let build = |line: &str, whole_words: bool| -> Result<Option<Regex>> {
            let translated = match syntax {
                Syntax::Fixed => regex::escape(line),
                Syntax::Perl => translate_perl(line)?,
                Syntax::Basic => Posix::new(line, false).translate()?,
                Syntax::Extended => Posix::new(line, true).translate()?,
            };
            let mut builder = match whole_words {
                true => RegexBuilder::new(&format!(r"(?<!\w)(?:{translated})(?!\w)")),
                false => RegexBuilder::new(&translated),
            };
            match builder.case_insensitive(ignore_case).find_not_empty(whole_words).build() {
                Ok(regex) => Ok(Some(regex)),
                // (Nothing at all isn't a word.)
                Err(Error::CompileError(why)) if matches!(*why, CompileError::PatternCanNeverMatch) => Ok(None),
                Err(why) => Err(why.into()),
            }
        };
        let all = |whole_words: bool| -> Result<Vec<Regex>> {
            let lines = text.split('\n').filter_map(|line| build(line, whole_words).transpose());
            lines.collect::<Result<_>>().map_err(|why| {
                anyhow!("'{text}' isn't a valid pattern: {why}\n  hint: `veyra grep -F` looks for the text as it is")
            })
        };
        Ok(Self { alternatives: all(false)?, words: whole_words.then(|| all(true)).transpose()? })
    }

    /// Is it in this line? It is an error if finding that out takes too long.
    pub fn is_match(&self, line: &str) -> Result<bool> {
        let any = |patterns: &[Regex]| -> Result<bool> {
            for pattern in patterns {
                if pattern
                    .is_match(line)
                    .context("this pattern has too many ways to match, so the search was given up")?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        // (Looking for words takes longer.)
        Ok(any(&self.alternatives)? && self.words.as_deref().map_or(Ok(true), any)?)
    }
}

/// The first place in `line`, from `from` on, where one of `patterns` is. Of several that start there, it's the longest.
pub fn first_match(patterns: &[Pattern], line: &str, from: usize) -> Result<Option<Range<usize>>> {
    let mut found: Option<Range<usize>> = None;
    for pattern in patterns.iter().flat_map(|pattern| &pattern.alternatives) {
        let next = pattern
            .find_from_pos(line, from)
            .context("this pattern has too many ways to match, so the search was given up")?;
        let Some(next) = next.map(|next| next.range()) else { continue };
        let place = |range: &Range<usize>| (range.start, Reverse(range.end));
        if found.as_ref().is_none_or(|found| place(&next) < place(found)) {
            found = Some(next);
        }
    }
    Ok(found)
}

/// `c` as a character that means nothing else, also between brackets.
fn literal(c: char) -> String {
    match c {
        c if c.is_ascii_alphanumeric() || !c.is_ascii() => c.to_string(),
        c => format!(r"\x{:02X}", c as u32),
    }
}

/// Reads a basic or extended pattern.
struct Posix<'t> {
    rest: Peekable<Chars<'t>>,
    is_extended: bool,
    /// How many groups have begun, and which of them have ended.
    groups: usize,
    ended: Vec<usize>,
}

/// What comes before a part of a basic pattern, in its group or alternative.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    Nothing,
    /// Only `^`, as the start of the line.
    LineStart,
    Something,
}

/// A part of a basic or extended pattern.
enum Token {
    /// Something that can be repeated, already translated.
    Item(String),
    /// Something between characters, such as the start of a word.
    Between(&'static str),
    Repeat(String),
    Open,
    Close,
    Or,
}

impl<'t> Posix<'t> {
    fn new(text: &'t str, is_extended: bool) -> Self {
        Self { rest: text.chars().peekable(), is_extended, groups: 0, ended: Vec::new() }
    }

    fn translate(mut self) -> Result<String> {
        self.alternatives(0)
    }

    /// Everything up to the end of the group, `depth` groups down.
    fn alternatives(&mut self, depth: usize) -> Result<String> {
        let mut out = String::new();
        // The last item, which may be repeated.
        let mut last: Option<String> = None;
        let mut before = Before::Nothing;
        while let Some(token) = self.token(before, depth)? {
            before = match token {
                Token::Or => Before::Nothing,
                Token::Between("^") if before == Before::Nothing => Before::LineStart,
                _ => Before::Something,
            };
            match token {
                Token::Repeat(times) => {
                    // (In brackets, because `a+?` would mean something else.)
                    let item = last.take().context("there is nothing before a sign that repeats something")?;
                    last = Some(format!("(?:{item}{times})"));
                }
                Token::Close => {
                    out.extend(last);
                    return Ok(out);
                }
                Token::Item(item) => out.extend(last.replace(item)),
                Token::Between(place) => {
                    out.extend(last.take());
                    out.push_str(place);
                }
                Token::Open => {
                    self.groups += 1;
                    let number = self.groups;
                    let inner = self.alternatives(depth + 1)?;
                    self.ended.push(number);
                    out.extend(last.replace(format!("({inner})")));
                }
                Token::Or => {
                    out.extend(last.take());
                    out.push('|');
                }
            }
        }
        if depth > 0 {
            bail!("a group isn't closed");
        }
        out.extend(last);
        Ok(out)
    }

    fn token(&mut self, before: Before, depth: usize) -> Result<Option<Token>> {
        let Some(c) = self.rest.next() else { return Ok(None) };
        let is_escaped = c == '\\';
        let c = if is_escaped { self.rest.next().context("it ends with a backslash")? } else { c };
        // What needs a backslash in one kind must not have one in the other.
        let is_sign = is_escaped != self.is_extended;
        let can_repeat = self.is_extended || before == Before::Something;
        Ok(Some(match c {
            '(' if is_sign => Token::Open,
            ')' if is_sign && depth > 0 => Token::Close,
            ')' if is_sign && !self.is_extended => bail!("a group ends that hasn't begun"),
            '|' if is_sign => Token::Or,
            // (At the start of a basic pattern, these are plain characters, but `\{` isn't.)
            '+' | '?' if is_sign && can_repeat => Token::Repeat(c.to_string()),
            '{' if is_sign => Token::Repeat(self.times()?),
            '1'..='9' if is_escaped => {
                let number = c as usize - '0' as usize;
                if !self.ended.contains(&number) {
                    bail!(r"\{number} means a group that isn't there");
                }
                Token::Item(format!(r"(?:\{number})"))
            }
            'w' | 'W' | 's' | 'S' if is_escaped => Token::Item(format!(r"\{c}")),
            'b' if is_escaped => Token::Between(r"\b"),
            'B' if is_escaped => Token::Between(r"\B"),
            '<' if is_escaped => Token::Between(r"\b(?=\w)"),
            '>' if is_escaped => Token::Between(r"\b(?<=\w)"),
            '`' | '\'' if is_escaped => bail!(r"\{c} isn't supported; `^` is the start of a line, and `$` its end"),
            _ if is_escaped => Token::Item(literal(c)),
            '*' if can_repeat => Token::Repeat("*".to_owned()),
            '.' => Token::Item(".".to_owned()),
            '[' => Token::Item(bracket(&mut self.rest, false)?),
            '^' if self.is_extended || before == Before::Nothing => Token::Between("^"),
            '$' if self.is_extended || self.is_at_end() => Token::Between("$"),
            c => Token::Item(literal(c)),
        }))
    }

    /// Is this the end of the pattern, or of a group or alternative in a basic one?
    fn is_at_end(&self) -> bool {
        let mut ahead = self.rest.clone();
        match ahead.next() {
            None => true,
            Some('\\') => matches!(ahead.next(), Some(')' | '|')),
            Some(_) => false,
        }
    }

    /// How often something is repeated, after the brace.
    fn times(&mut self) -> Result<String> {
        let mut text = String::new();
        loop {
            match self.rest.next() {
                Some('\\') if !self.is_extended && self.rest.peek() == Some(&'}') => {}
                Some('}') => break,
                Some(c) => text.push(c),
                None => bail!("a brace isn't closed"),
            }
        }
        let number = |digits: &str, default: Option<u16>| match digits {
            "" => Ok(default),
            digits => digits.parse().map(Some),
        };
        let (least, most) = text.split_once(',').unwrap_or((&text, &text));
        // (`{}` says nothing, but `{,}` is the same as `*`.)
        let times = number(least, text.contains(',').then_some(0)).and_then(|least| Ok((least, number(most, None)?)));
        match times {
            Ok((Some(least), None)) => Ok(format!("{{{least},}}")),
            Ok((Some(least), Some(most))) if least <= most => Ok(format!("{{{least},{most}}}")),
            _ => bail!("'{text}' between braces isn't a number of times"),
        }
    }
}

/// The characters that `rest` lists between brackets, after the first one. In the patterns of Perl, a backslash has a meaning
/// there.
fn bracket(rest: &mut Peekable<Chars>, is_perl: bool) -> Result<String> {
    let mut out = String::from(if rest.next_if_eq(&'^').is_some() { "[^" } else { "[" });
    let mut is_first = true;
    loop {
        // A single character, or else a set of them.
        let (from, set) = match rest.next().context("a bracket isn't closed")? {
            ']' if !is_first => break,
            '[' if matches!(rest.peek(), Some(':' | '.' | '=')) => named(rest)?,
            '\\' if is_perl => escaped(rest)?,
            c => (literal(c), None),
        };
        is_first = false;
        let mut ahead = rest.clone();
        let is_range = ahead.next() == Some('-') && ahead.next().is_some_and(|c| c != ']');
        match set {
            Some(set) => out.push_str(&set),
            None if !is_range => out.push_str(&from),
            None => {
                rest.next();
                let (to, set) = match rest.next().context("a bracket isn't closed")? {
                    '[' if matches!(rest.peek(), Some(':' | '.' | '=')) => named(rest)?,
                    '\\' if is_perl => escaped(rest)?,
                    c => (literal(c), None),
                };
                if set.is_some() {
                    bail!("a range of characters ends with a set of them");
                }
                out.push_str(&format!("{from}-{to}"));
                // `a-c-e` could mean several things.
                let mut ahead = rest.clone();
                if !is_perl && ahead.next() == Some('-') && ahead.next().is_some_and(|c| c != ']') {
                    bail!("a range of characters has three ends");
                }
            }
        }
    }
    out.push(']');
    Ok(out)
}

/// What has a name between brackets, after the first one of its own: `[:alpha:]`, `[.a.]` or `[=a=]`. The first text is a
/// character, the second one a set.
fn named(rest: &mut Peekable<Chars>) -> Result<(String, Option<String>)> {
    let kind = rest.next().context("a bracket isn't closed")?;
    let mut name = String::new();
    loop {
        match rest.next().context("a bracket isn't closed")? {
            c if c == kind && rest.next_if_eq(&']').is_some() => break,
            c => name.push(c),
        }
    }
    if kind != ':' {
        let mut chars = name.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) => Ok((literal(c), None)),
            _ => bail!("'{name}' isn't a character"),
        };
    }
    let (is_not, name) = name.strip_prefix('^').map_or((false, name.as_str()), |name| (true, name));
    let set = match name {
        "alpha" => r"\p{Alphabetic}",
        "digit" => "0-9",
        "alnum" => r"\p{Alphabetic}0-9",
        "upper" => r"\p{Uppercase}",
        "lower" => r"\p{Lowercase}",
        "space" => r"\s",
        "blank" => r"\t\p{Zs}",
        "punct" => r"\p{P}\p{S}",
        "print" => r"\P{C}",
        "graph" => r"[^\p{C}\p{Z}]",
        "cntrl" => r"\p{Cc}",
        "xdigit" => "0-9A-Fa-f",
        "word" => r"\w",
        _ => bail!("'{name}' isn't the name of a set of characters"),
    };
    Ok((String::new(), Some(if is_not { format!("[^{set}]") } else { set.to_owned() })))
}

/// What a backslash means between brackets in Perl's patterns: a character, or a set of them.
fn escaped(rest: &mut Peekable<Chars>) -> Result<(String, Option<String>)> {
    let c = rest.next().context("it ends with a backslash")?;
    Ok(match c {
        'd' => (String::new(), Some("0-9".to_owned())),
        'D' => (String::new(), Some("[^0-9]".to_owned())),
        'h' => (String::new(), Some(BLANK.to_owned())),
        'H' => (String::new(), Some(format!("[^{BLANK}]"))),
        'w' | 'W' | 's' | 'S' => (String::new(), Some(format!(r"\{c}"))),
        'p' | 'P' => {
            let mut name = format!(r"\{c}");
            let first = rest.next().context("a property has no name")?;
            name.push(first);
            while first == '{' && !name.ends_with('}') {
                name.push(rest.next().context("the name of a property isn't closed")?);
            }
            (String::new(), Some(name))
        }
        'b' => (literal('\x08'), None),
        'e' => (literal('\x1B'), None),
        'f' => (literal('\x0C'), None),
        'n' => (literal('\n'), None),
        'r' => (literal('\r'), None),
        't' => (literal('\t'), None),
        'x' => {
            let mut digits = String::new();
            if rest.next_if_eq(&'{').is_some() {
                while let Some(c) = rest.next_if(|c| *c != '}') {
                    digits.push(c);
                }
                rest.next();
            } else {
                while let Some(c) = rest.next_if(|c| digits.len() < 2 && c.is_ascii_hexdigit()) {
                    digits.push(c);
                }
            }
            let c = u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32);
            (literal(c.with_context(|| format!(r"\x{digits} isn't a character"))?), None)
        }
        c if c.is_ascii_alphanumeric() => bail!(r"\{c} isn't supported between brackets"),
        c => (literal(c), None),
    })
}

/// Spaces that aren't the end of a line, for use between brackets.
const BLANK: &str = r"\t\p{Zs}";

/// `text` with those parts of Perl's syntax written in another way that `fancy-regex` reads differently.
fn translate_perl(text: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            '[' => out.push_str(&bracket(&mut rest, true)?),
            '\\' => match rest.next().context("it ends with a backslash")? {
                // Everything up to `\E` is plain text.
                'Q' => {
                    let left: String = rest.clone().collect();
                    let plain = left.split(r"\E").next().unwrap_or_default();
                    out.extend(plain.chars().map(literal));
                    rest.nth(plain.chars().count() + 1);
                }
                'E' => {}
                'd' => out.push_str("[0-9]"),
                'D' => out.push_str("[^0-9]"),
                'h' => out.push_str(&format!("[{BLANK}]")),
                'H' => out.push_str(&format!("[^{BLANK}]")),
                // (`\<` is only the start of a word in the other kinds.)
                c if !c.is_alphanumeric() => out.push_str(&literal(c)),
                c => out.extend(['\\', c]),
            },
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finds(text: &str, syntax: Syntax, line: &str) -> bool {
        Pattern::new(text, syntax, false, false).unwrap().is_match(line).unwrap()
    }

    /// The table says which lines Git finds with a basic pattern and with an extended one, or `!` where it refuses the pattern.
    #[test]
    fn patterns_find_what_git_finds() {
        // (On Windows, Git may check the file out with other line ends.)
        let data = include_str!("testdata/patterns.txt").replace("\r\n", "\n");
        let (lines, table) = data.split_once("===\n").unwrap();
        let lines: Vec<&str> = lines.lines().collect();
        // Whether something can be repeated twice depends on the system with Git.
        let is_twice = |pattern: &str| ["a**", r"a\{1\}\{2\}", r"a\+*", r"a\{1\}*"].contains(&pattern);
        let mut wrong = Vec::new();
        for row in table.lines() {
            let mut parts = row.splitn(3, ' ');
            let [basic, extended, pattern] = [(); 3].map(|()| parts.next().unwrap());
            for (syntax, expected) in [(Syntax::Basic, basic), (Syntax::Extended, extended)] {
                let found = match Pattern::new(pattern, syntax, false, false) {
                    Ok(pattern) => {
                        let is_found = |line: &str| pattern.is_match(line).unwrap();
                        let expected = |number: usize| {
                            expected
                                .split(',')
                                .filter_map(|run| {
                                    let (from, to) = run.split_once('-').unwrap_or((run, run));
                                    Some(from.parse::<usize>().ok()?..=to.parse().ok()?)
                                })
                                .any(|run| run.contains(&number))
                        };
                        let differ =
                            |(i, line): (usize, &&str)| (is_found(line) != expected(i + 1)).then(|| line.to_string());
                        lines.iter().enumerate().filter_map(differ).collect()
                    }
                    Err(_) if expected == "!" => continue,
                    Err(why) => vec![why.to_string()],
                };
                if expected == "!" && !is_twice(pattern) || !found.is_empty() && expected != "!" {
                    wrong.push(format!("{syntax:?} {pattern}: Git finds {expected}, not the same for {found:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn text_in_any_language() {
        for (pattern, line) in [
            ("^.$", "é"),
            (r"^\w$", "é"),
            ("^[[:alpha:]]$", "é"),
            ("^[[:upper:]]$", "É"),
            ("[à-ü]", "é"),
            (r"\<été\>", "un été!"),
        ] {
            assert!(finds(pattern, Syntax::Basic, line), "{pattern}");
        }
        assert!(!finds("[^é]", Syntax::Basic, "é"));
        let ignoring_case =
            |pattern, line| Pattern::new(pattern, Syntax::Basic, true, false).unwrap().is_match(line).unwrap();
        assert!(
            ignoring_case("É", "é") && ignoring_case(r"^\(foo\)\1$", "fooFOO") && ignoring_case("[[:upper:]]", "a")
        );
        assert!(!ignoring_case("[^f]", "F"));
    }

    #[test]
    fn whole_words() {
        let is_word =
            |pattern, syntax, line| Pattern::new(pattern, syntax, false, true).unwrap().is_match(line).unwrap();
        for (pattern, line, expected) in [
            ("foo", "a foo b", true),
            ("foo", "foobar foo_ xfoo", false),
            ("foo", "foobar foo", true),
            ("+b", "a+b", false),
            ("+b", "a +b", true),
            ("^foo", "foo-bar", true),
            ("foo$", "foo_ foo", true),
            ("", "", false),
            ("", "a", false),
            ("^$", "", false),
            ("x*", "+", false),
            ("x*", "a{x}", true),
            ("é", "éa", false),
            ("one\ntwo", "a two", true),
        ] {
            assert_eq!(is_word(pattern, Syntax::Basic, line), expected, "{pattern} in {line}");
        }
        assert!(is_word("foo|foobar", Syntax::Extended, "foobar") && is_word("+b", Syntax::Fixed, "+b"));
        assert!(is_word(r"fo+", Syntax::Perl, "foo") && !is_word(r"fo+", Syntax::Perl, "food"));
    }

    #[test]
    fn plain_text_and_the_patterns_of_perl() {
        assert!(finds("a.b", Syntax::Fixed, "a.b") && !finds("a.b", Syntax::Fixed, "aab"));
        assert!(finds("one\n(two", Syntax::Fixed, "a (two") && finds("", Syntax::Fixed, ""));
        for (pattern, line, expected) in [
            ("fo(?=o-)", "foo-bar", true),
            ("fo(?=o-)", "foobar", false),
            ("(?<=x)a", "xa", true),
            (r"(foo)\1", "foofoo", true),
            (r"^\d$", "7", true),
            (r"^\d$", "٣", false),
            (r"^\h\H$", "\ta", true),
            (r"^[\d\h-]+$", "1 -\t2", true),
            (r"^\Qa+(b\E+$", "a+(bb", true),
            (r"\Qa+b", "a+b", true),
            ("a++b", "aab", true),
            ("^a{,3}$", "aa", true),
            ("a{", "a{", true),
            ("[[]", "[", true),
            ("^[^[]$", "a", true),
            ("^[]a]$", "]", true),
            ("^[a&&b]$", "&", true),
            (r"^[\]\x61-c\x{e9}]+$", "]béc", true),
            (r"^[^\W\d_]$", "é", true),
            (r"^\x61b$", "ab", true),
            (r"^\p{Lu}[\p{Ll}]$", "Aé", true),
            (r"foo\K b", "foo b", true),
            (r"\<foo\>", "foo", false),
            (r"\<foo\>", "<foo>", true),
            ("^[[:^digit:]]$", "a", true),
        ] {
            assert_eq!(finds(pattern, Syntax::Perl, line), expected, "{pattern} in {line}");
        }
        for pattern in ["(a", "[a", r"a\", r"[\q]", "*a"] {
            let why = Pattern::new(pattern, Syntax::Perl, false, false).unwrap_err().to_string();
            assert!(why.contains(pattern) && why.contains("-F"), "{why}");
        }
    }

    /// A search that takes forever is given up. "Nothing found" would be a lie.
    #[test]
    fn too_many_ways_to_match() {
        let pattern = Pattern::new(r"^(a|a)*\1$", Syntax::Extended, false, false).unwrap();
        assert!(pattern.is_match("aaaa").unwrap());
        assert!(pattern.is_match(&format!("{}b", "a".repeat(60))).is_err());
    }
}
